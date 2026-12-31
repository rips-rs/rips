//! Content-addressed immutable replay store, zero-recalculation disk
//! integrity verifier, and isolated replay workspace materializer
//! (`spec/reproducible-replay/`, `#646` REP-01..03, `#314` `replay-trace`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use actuarial_math::common::{
    ArtifactRole, BuildInfo, DependencyAnomaly, DependencyAnomalyKind, ExecutionSettingsRecord,
    NestedScenarioDependencies, NumericalPolicy, OutputSummaryDigest, PinnedArtifactRecord,
    REPLAY_BUNDLE_FORMAT_VERSION, RandomStreamSpec, ReplayBundleManifest, ReplayCheckMode,
    ReplayOutcome, ReplayProvenance, ReplayVerificationReport, ReproducibilityClass, RetentionTier,
    evaluate_bundle_integrity, sha256_hex,
};
use uuid::Uuid;

/// Directory holding immutable content-addressed blobs (`<output_dir>/runs/blobs`).
pub fn replay_blobs_dir(output_dir: &Path) -> PathBuf {
    output_dir.join("runs").join("blobs")
}

/// Relative manifest path stored in [`ReplayProvenance::bundle_rel_path`].
pub fn replay_bundle_rel_path(run_id: &str) -> String {
    format!("runs/{run_id}.replay/bundle.json")
}

/// Absolute/joined bundle manifest path (`<output_dir>/runs/<run_id>.replay/bundle.json`).
pub fn replay_bundle_path(output_dir: &Path, run_id: &str) -> PathBuf {
    output_dir
        .join("runs")
        .join(format!("{run_id}.replay"))
        .join("bundle.json")
}

/// Validate a `run_id` before joining onto `runs/` paths (blocks path traversal).
pub fn validate_run_id(run_id: &str) -> Result<(), String> {
    if run_id.is_empty()
        || run_id == "."
        || run_id == ".."
        || run_id.contains('/')
        || run_id.contains('\\')
        || run_id.contains("..")
        || run_id.chars().any(char::is_control)
    {
        return Err(format!("invalid replay run_id '{run_id}'"));
    }
    Ok(())
}

/// Validate a relative `logical_path` before reading or materializing into an isolated dir.
pub fn validate_relative_path(path: &str) -> Result<PathBuf, String> {
    if path.is_empty() || path.starts_with('/') || path.starts_with('\\') || path.contains('\\') {
        return Err(format!(
            "invalid replay logical_path '{path}': must be a non-empty relative path using '/'"
        ));
    }
    let rel = Path::new(path);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "invalid replay logical_path '{path}': forbidden path component"
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!(
            "invalid replay logical_path '{path}': resolves to empty path"
        ));
    }
    Ok(clean)
}

/// Validate a 64-character lowercase SHA-256 hex digest.
pub fn validate_sha256_hex(s: &str) -> Result<(), String> {
    if s.len() != 64 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!("invalid SHA-256 digest '{s}'"));
    }
    Ok(())
}

/// Byte source for a single pinned replay artifact (`REP-01`).
#[derive(Debug, Clone)]
pub enum ReplayBlobSource {
    Bytes(Vec<u8>),
    /// Immutable shared buffer moved by `Arc` refcount with zero byte copying (`#856`).
    SharedBytes(std::sync::Arc<[u8]>),
    FilePath(PathBuf),
}

enum BlobBytes {
    Owned(Vec<u8>),
    Shared(std::sync::Arc<[u8]>),
}

impl BlobBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(b) => b.as_slice(),
            Self::Shared(b) => b.as_ref(),
        }
    }
}

impl ReplayBlobSource {
    /// Consume the source and return `(bytes, read_from_disk)`, keeping owned
    /// and shared in-memory buffers zero-copy (`#856`).
    fn into_blob_bytes(self, logical_path: &str) -> Result<(BlobBytes, bool), String> {
        match self {
            Self::Bytes(b) => Ok((BlobBytes::Owned(b), false)),
            Self::SharedBytes(b) => Ok((BlobBytes::Shared(b), false)),
            Self::FilePath(p) => fs::read(&p)
                .map(|b| (BlobBytes::Owned(b), true))
                .map_err(|e| {
                    format!(
                        "failed to read source file '{}' for replay artifact '{logical_path}': {e}",
                        p.display()
                    )
                }),
        }
    }
}

/// I/O counters reported by [`write_replay_bundle_with_metrics`] (`#856`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplayStoreWriteMetrics {
    pub recorded_inputs_count: usize,
    pub disk_inputs_read: usize,
    pub input_bytes_read: u64,
    pub blob_verify_reads: usize,
    pub blob_verify_bytes_read: u64,
    pub new_blobs_written: usize,
    pub new_blob_bytes_written: u64,
    pub bundle_bytes_written: u64,
    pub total_artifacts: usize,
}

enum BlobWriteOutcome {
    WrittenNew { bytes: u64 },
    VerifiedExisting { bytes_read: u64 },
    ReusedInBundle,
}

/// Input descriptor for writing one pinned artifact into the content-addressed blob store.
#[derive(Debug, Clone)]
pub struct ReplayBlobInput {
    pub artifact_id: String,
    pub role: ArtifactRole,
    pub logical_path: String,
    pub reproducibility_class: ReproducibilityClass,
    pub retention_tier: RetentionTier,
    pub access_note: String,
    pub required: bool,
    pub config_path: Vec<String>,
    pub source: ReplayBlobSource,
}

/// Complete input bundle handed to [`write_replay_bundle`].
#[derive(Debug, Clone)]
pub struct ReplayBundleInput {
    pub run_id: String,
    pub created_at_utc: String,
    pub engine_build: BuildInfo,
    pub raw_run_config_json: String,
    pub numerical_policy: NumericalPolicy,
    pub execution_settings: ExecutionSettingsRecord,
    pub nested_dependencies: NestedScenarioDependencies,
    pub random_streams: Vec<RandomStreamSpec>,
    pub output_summary: OutputSummaryDigest,
    pub inputs: Vec<ReplayBlobInput>,
}

pub(crate) fn write_bytes_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("missing parent directory for '{}'", target.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory '{}': {e}", parent.display()))?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid filename '{}'", target.display()))?;
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    {
        let mut f = File::create(&tmp_path)
            .map_err(|e| format!("failed to create temp file '{}': {e}", tmp_path.display()))?;
        f.write_all(bytes)
            .and_then(|()| f.flush())
            .and_then(|()| f.sync_all())
            .map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                format!("failed to write temp file '{}': {e}", tmp_path.display())
            })?;
    }
    fs::rename(&tmp_path, target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "failed to rename '{}' to '{}': {e}",
            tmp_path.display(),
            target.display()
        )
    })
}

/// Persist bytes under `<output_dir>/runs/blobs/<sha256>` via raw byte copy
/// (never hardlinking live files) and return `(byte_len, sha256, outcome)`.
/// Skips re-reading a blob already written or verified in the same bundle write (`#856`).
fn persist_blob_bytes(
    blobs_dir: &Path,
    bytes: &[u8],
    persisted_in_bundle: &mut std::collections::HashSet<String>,
) -> Result<(u64, String, BlobWriteOutcome), String> {
    let sha = sha256_hex(bytes);
    let len = bytes.len() as u64;
    if persisted_in_bundle.contains(&sha) {
        return Ok((len, sha, BlobWriteOutcome::ReusedInBundle));
    }
    let blob_path = blobs_dir.join(&sha);
    if blob_path.exists() {
        let existing = fs::read(&blob_path).map_err(|e| {
            format!(
                "failed to verify existing replay blob '{}': {e}",
                blob_path.display()
            )
        })?;
        let existing_sha = sha256_hex(&existing);
        if existing.len() as u64 != len || existing_sha != sha {
            return Err(format!(
                "corrupted existing content-addressed blob '{}': expected sha={sha} len={len}, observed sha={existing_sha} len={}",
                blob_path.display(),
                existing.len()
            ));
        }
        persisted_in_bundle.insert(sha.clone());
        return Ok((
            len,
            sha,
            BlobWriteOutcome::VerifiedExisting {
                bytes_read: existing.len() as u64,
            },
        ));
    }
    write_bytes_atomic(&blob_path, bytes)?;
    persisted_in_bundle.insert(sha.clone());
    Ok((len, sha, BlobWriteOutcome::WrittenNew { bytes: len }))
}

fn record_blob_outcome(metrics: &mut ReplayStoreWriteMetrics, outcome: BlobWriteOutcome) {
    match outcome {
        BlobWriteOutcome::WrittenNew { bytes } => {
            metrics.new_blobs_written += 1;
            metrics.new_blob_bytes_written += bytes;
        }
        BlobWriteOutcome::VerifiedExisting { bytes_read } => {
            metrics.blob_verify_reads += 1;
            metrics.blob_verify_bytes_read += bytes_read;
        }
        BlobWriteOutcome::ReusedInBundle => {}
    }
}

/// Persist all pinned blobs into `<output_dir>/runs/blobs/<sha256>` and write
/// `<output_dir>/runs/<run_id>.replay/bundle.json` (`REP-01..02`).
pub fn write_replay_bundle(
    output_dir: &Path,
    input: ReplayBundleInput,
) -> Result<(ReplayBundleManifest, ReplayProvenance), String> {
    let (bundle, provenance, _metrics) = write_replay_bundle_with_metrics(output_dir, input)?;
    Ok((bundle, provenance))
}

/// Persist a replay bundle while returning exact blob-store I/O counters (`#856`).
pub fn write_replay_bundle_with_metrics(
    output_dir: &Path,
    input: ReplayBundleInput,
) -> Result<
    (
        ReplayBundleManifest,
        ReplayProvenance,
        ReplayStoreWriteMetrics,
    ),
    String,
> {
    validate_run_id(&input.run_id)?;
    let blobs_dir = replay_blobs_dir(output_dir);
    fs::create_dir_all(&blobs_dir).map_err(|e| {
        format!(
            "failed to create blobs directory '{}': {e}",
            blobs_dir.display()
        )
    })?;

    let mut seen_paths: BTreeMap<(ArtifactRole, String), String> = BTreeMap::new();
    let mut seen_records: BTreeSet<(String, ArtifactRole, String)> = BTreeSet::new();
    let mut persisted_in_bundle: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(input.inputs.len() + 1);
    let mut artifacts = Vec::with_capacity(input.inputs.len() + 1);
    let mut metrics = ReplayStoreWriteMetrics::default();
    let mut has_raw_config = false;

    for item in input.inputs {
        let rel = validate_relative_path(&item.logical_path)?;
        let normalized_path = rel.to_string_lossy().replace('\\', "/");
        if item.role == ArtifactRole::RawRunConfig {
            has_raw_config = true;
        }
        let (raw_bytes, from_disk) = item.source.into_blob_bytes(&normalized_path)?;
        if from_disk {
            metrics.disk_inputs_read += 1;
            metrics.input_bytes_read += raw_bytes.as_slice().len() as u64;
        } else {
            metrics.recorded_inputs_count += 1;
        }
        let (byte_len, blob_sha256, outcome) =
            persist_blob_bytes(&blobs_dir, raw_bytes.as_slice(), &mut persisted_in_bundle)?;
        record_blob_outcome(&mut metrics, outcome);

        if let Some(prev_sha) = seen_paths.get(&(item.role, normalized_path.clone()))
            && prev_sha != &blob_sha256
        {
            return Err(format!(
                "conflicting replay artifact content for role={:?} path='{}': {prev_sha} vs {blob_sha256}",
                item.role, normalized_path
            ));
        }
        seen_paths.insert((item.role, normalized_path.clone()), blob_sha256.clone());

        if !seen_records.insert((item.artifact_id.clone(), item.role, normalized_path.clone())) {
            continue;
        }

        artifacts.push(PinnedArtifactRecord {
            artifact_id: item.artifact_id,
            role: item.role,
            logical_path: normalized_path,
            blob_sha256,
            byte_len,
            reproducibility_class: item.reproducibility_class,
            retention_tier: item.retention_tier,
            access_note: item.access_note,
            required: item.required,
            config_path: item.config_path,
        });
    }

    if !has_raw_config {
        let (byte_len, blob_sha256, outcome) = persist_blob_bytes(
            &blobs_dir,
            input.raw_run_config_json.as_bytes(),
            &mut persisted_in_bundle,
        )?;
        record_blob_outcome(&mut metrics, outcome);
        artifacts.push(PinnedArtifactRecord {
            artifact_id: "raw_run_config".into(),
            role: ArtifactRole::RawRunConfig,
            logical_path: "run_config.json".into(),
            blob_sha256,
            byte_len,
            reproducibility_class: ReproducibilityClass::MarketInput,
            retention_tier: RetentionTier::ImmutableContentAddressedBlob,
            access_note: "content-addressed copy of submitted RunConfig JSON".into(),
            required: true,
            config_path: Vec::new(),
        });
    }

    artifacts.sort_by(|a, b| {
        (a.role, a.logical_path.as_str(), a.artifact_id.as_str()).cmp(&(
            b.role,
            b.logical_path.as_str(),
            b.artifact_id.as_str(),
        ))
    });

    let bundle = ReplayBundleManifest {
        format_version: REPLAY_BUNDLE_FORMAT_VERSION.into(),
        run_id: input.run_id.clone(),
        created_at_utc: input.created_at_utc,
        engine_build: input.engine_build,
        raw_run_config_json: input.raw_run_config_json,
        numerical_policy: input.numerical_policy,
        execution_settings: input.execution_settings,
        nested_dependencies: input.nested_dependencies,
        random_streams: input.random_streams,
        artifacts,
        output_summary: input.output_summary,
        bundle_digest: String::new(),
    }
    .with_computed_digest()?;

    let bundle_path = replay_bundle_path(output_dir, &input.run_id);
    let json = serde_json::to_vec_pretty(&bundle)
        .map_err(|e| format!("failed to serialize replay bundle '{}': {e}", input.run_id))?;
    write_bytes_atomic(&bundle_path, &json)?;
    metrics.bundle_bytes_written = json.len() as u64;
    metrics.total_artifacts = bundle.artifacts.len();

    let provenance = bundle.to_provenance(replay_bundle_rel_path(&input.run_id));
    Ok((bundle, provenance, metrics))
}

fn bundle_anomaly(kind: DependencyAnomalyKind, run_id: &str, detail: String) -> DependencyAnomaly {
    DependencyAnomaly {
        kind,
        artifact_id: run_id.to_string(),
        role: ArtifactRole::OutputArtifact,
        logical_path: replay_bundle_rel_path(run_id),
        expected_sha256: None,
        observed_sha256: None,
        detail,
    }
}

/// Load a persisted [`ReplayBundleManifest`] from `<output_dir>/runs/<run_id>.replay/bundle.json`.
pub fn load_replay_bundle(
    output_dir: &Path,
    run_id: &str,
) -> Result<ReplayBundleManifest, Box<DependencyAnomaly>> {
    if let Err(e) = validate_run_id(run_id) {
        return Err(Box::new(bundle_anomaly(
            DependencyAnomalyKind::CorruptBundle,
            run_id,
            e,
        )));
    }
    let path = replay_bundle_path(output_dir, run_id);
    if !path.exists() {
        return Err(Box::new(bundle_anomaly(
            DependencyAnomalyKind::MissingBundle,
            run_id,
            format!("missing replay bundle at '{}'", path.display()),
        )));
    }
    let bytes = fs::read(&path).map_err(|e| {
        Box::new(bundle_anomaly(
            DependencyAnomalyKind::CorruptBundle,
            run_id,
            format!("failed to read replay bundle '{}': {e}", path.display()),
        ))
    })?;
    serde_json::from_slice(&bytes).map_err(|e| {
        Box::new(bundle_anomaly(
            DependencyAnomalyKind::CorruptBundle,
            run_id,
            format!("corrupt replay bundle JSON '{}': {e}", path.display()),
        ))
    })
}

/// Verify replay bundle integrity directly on disk without recalculating (`REP-03`).
pub fn verify_replay_bundle_on_disk(output_dir: &Path, run_id: &str) -> ReplayVerificationReport {
    let bundle = match load_replay_bundle(output_dir, run_id) {
        Ok(b) => b,
        Err(anomaly) => {
            return ReplayVerificationReport {
                target_run_id: run_id.to_string(),
                mode: ReplayCheckMode::IntegrityOnly,
                outcome: ReplayOutcome::UnavailablePrerequisites,
                bundle_digest: None,
                checked_artifacts: 0,
                verified_artifacts: 0,
                compared_metrics: 0,
                expected_device: None,
                observed_device: None,
                observed_execution_settings: None,
                simulation_overrides: Vec::new(),
                device_disclosure: None,
                anomalies: vec![(*anomaly).clone()],
                first_missing_or_changed: Some(*anomaly),
                divergences: Vec::new(),
                first_divergence: None,
                reconstructed_numerical_policy_hash: None,
                advisory_disclosures: Vec::new(),
                rep01_passed: false,
                rep02_passed: false,
                rep03_passed: false,
            };
        }
    };

    let blobs_dir = replay_blobs_dir(output_dir);
    let mut observed_blobs: BTreeMap<String, (u64, String)> = BTreeMap::new();
    let mut checked_shas: BTreeSet<&str> = BTreeSet::new();
    for artifact in &bundle.artifacts {
        if artifact.retention_tier != RetentionTier::ImmutableContentAddressedBlob
            && !artifact.required
        {
            continue;
        }
        if !checked_shas.insert(artifact.blob_sha256.as_str()) {
            continue;
        }
        if validate_sha256_hex(&artifact.blob_sha256).is_err() {
            continue;
        }
        let blob_path = blobs_dir.join(&artifact.blob_sha256);
        if blob_path.is_file()
            && let Ok(bytes) = fs::read(&blob_path)
        {
            observed_blobs.insert(
                artifact.blob_sha256.clone(),
                (bytes.len() as u64, sha256_hex(&bytes)),
            );
        }
    }

    let mut report = evaluate_bundle_integrity(&bundle, &observed_blobs);
    if report.outcome.is_verified()
        && let Err(anomaly) = rebind_isolated_run_config(
            &bundle.raw_run_config_json,
            &bundle.artifacts,
            run_id,
            bundle.execution_settings.reconciliation_mode.as_deref(),
        )
    {
        report.outcome = ReplayOutcome::UnavailablePrerequisites;
        report.rep01_passed = false;
        report.rep02_passed = false;
        report.rep03_passed = false;
        report.first_missing_or_changed = Some((*anomaly).clone());
        if report.anomalies.len() < actuarial_math::common::replay::MAX_STORED_REPLAY_ANOMALIES {
            report.anomalies.push(*anomaly);
        }
    }
    report
}

/// Isolated filesystem workspace materialized strictly from verified replay blobs.
#[derive(Debug)]
pub struct MaterializedReplayWorkspace {
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub raw_config_path: PathBuf,
    pub scenario_dir: Option<PathBuf>,
    pub recorded_outputs_dir: PathBuf,
    pub bundle: ReplayBundleManifest,
    pub verification: ReplayVerificationReport,
    cleanup_on_drop: bool,
}

impl Drop for MaterializedReplayWorkspace {
    fn drop(&mut self) {
        if self.cleanup_on_drop && self.root.exists() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn unavailable_report(
    run_id: &str,
    mode: ReplayCheckMode,
    anomaly: DependencyAnomaly,
) -> Box<ReplayVerificationReport> {
    Box::new(ReplayVerificationReport {
        target_run_id: run_id.to_string(),
        mode,
        outcome: ReplayOutcome::UnavailablePrerequisites,
        bundle_digest: None,
        checked_artifacts: 0,
        verified_artifacts: 0,
        compared_metrics: 0,
        expected_device: None,
        observed_device: None,
        observed_execution_settings: None,
        simulation_overrides: Vec::new(),
        device_disclosure: None,
        anomalies: vec![anomaly.clone()],
        first_missing_or_changed: Some(anomaly),
        divergences: Vec::new(),
        first_divergence: None,
        reconstructed_numerical_policy_hash: None,
        advisory_disclosures: Vec::new(),
        rep01_passed: false,
        rep02_passed: false,
        rep03_passed: false,
    })
}

fn path_overlaps_runs_dir(workspace: &Path, runs_dir: &Path) -> bool {
    let abs_runs = match fs::canonicalize(runs_dir) {
        Ok(c) => c,
        Err(_) => runs_dir.to_path_buf(),
    };
    let abs_ws = match fs::canonicalize(workspace) {
        Ok(c) => c,
        Err(_) => {
            let mut ancestor = workspace.to_path_buf();
            let mut tail = Vec::new();
            while !ancestor.exists() {
                match (ancestor.file_name(), ancestor.parent()) {
                    (Some(name), Some(parent)) => {
                        tail.push(name.to_os_string());
                        ancestor = parent.to_path_buf();
                    }
                    _ => break,
                }
            }
            let mut base = match fs::canonicalize(&ancestor) {
                Ok(c) => c,
                Err(_) => ancestor,
            };
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            base
        }
    };
    abs_ws.starts_with(&abs_runs) || abs_runs.starts_with(&abs_ws)
}

fn find_materialized_role_path(
    artifacts: &[PinnedArtifactRecord],
    role: ArtifactRole,
) -> Option<String> {
    artifacts
        .iter()
        .find(|a| a.role == role)
        .map(|a| a.logical_path.clone())
}

fn match_pinned_path(original: &str, candidates: &[&PinnedArtifactRecord]) -> Option<String> {
    let normalized = original.replace('\\', "/");
    if let Some(exact) = candidates.iter().find(|a| {
        a.logical_path == normalized || normalized.ends_with(&format!("/{}", a.logical_path))
    }) {
        return Some(exact.logical_path.clone());
    }
    let base = Path::new(&normalized)
        .file_name()
        .and_then(|s| s.to_str())?;
    let mut matches = candidates.iter().filter(|a| {
        Path::new(&a.logical_path)
            .file_name()
            .and_then(|s| s.to_str())
            == Some(base)
    });
    let first = matches.next()?;
    if matches.next().is_none() {
        Some(first.logical_path.clone())
    } else {
        None
    }
}

struct ConfiguredPathSpec<'a> {
    config_path: &'a [&'a str],
    artifact_id: &'a str,
    role: ArtifactRole,
}

const CONFIGURED_FILE_SPECS: &[ConfiguredPathSpec<'static>] = &[
    ConfiguredPathSpec {
        config_path: &["contract_file"],
        artifact_id: "contract_snapshot",
        role: ArtifactRole::ContractSnapshot,
    },
    ConfiguredPathSpec {
        config_path: &["product_mappings"],
        artifact_id: "product_mappings",
        role: ArtifactRole::AccountMapping,
    },
    ConfiguredPathSpec {
        config_path: &["reinsurance_config"],
        artifact_id: "reinsurance_config",
        role: ArtifactRole::ReinsuranceConfig,
    },
    ConfiguredPathSpec {
        config_path: &["holdings_file"],
        artifact_id: "holdings_file",
        role: ArtifactRole::MarketData,
    },
    ConfiguredPathSpec {
        config_path: &["buckets_file"],
        artifact_id: "buckets_file",
        role: ArtifactRole::MarketData,
    },
    ConfiguredPathSpec {
        config_path: &["withdrawals_file"],
        artifact_id: "withdrawals_file",
        role: ArtifactRole::MarketData,
    },
    ConfiguredPathSpec {
        config_path: &["credit_spread_file"],
        artifact_id: "credit_spread_file",
        role: ArtifactRole::MarketData,
    },
    ConfiguredPathSpec {
        config_path: &["credit_spread_ultimate_file"],
        artifact_id: "credit_spread_ultimate_file",
        role: ArtifactRole::MarketData,
    },
    ConfiguredPathSpec {
        config_path: &["blocks_file"],
        artifact_id: "blocks_file",
        role: ArtifactRole::MarketData,
    },
    ConfiguredPathSpec {
        config_path: &["numerical_policy_file"],
        artifact_id: "numerical_policy_file",
        role: ArtifactRole::NumericalPolicy,
    },
    ConfiguredPathSpec {
        config_path: &["projection_assumptions"],
        artifact_id: "projection_assumptions",
        role: ArtifactRole::AssumptionBundle,
    },
    ConfiguredPathSpec {
        config_path: &["inner_loop", "stochastic", "scenario_template_file"],
        artifact_id: "inner_loop_scenario_template",
        role: ArtifactRole::InnerLoopScenario,
    },
    ConfiguredPathSpec {
        config_path: &["inner_loop", "inner_loop_scenarios", "prescribed_vm20"],
        artifact_id: "inner_loop_prescribed_vm20",
        role: ArtifactRole::InnerLoopScenario,
    },
    ConfiguredPathSpec {
        config_path: &["model_risk", "baseline_scenarios_file"],
        artifact_id: "model_risk_baseline",
        role: ArtifactRole::ModelRiskBaseline,
    },
];

fn db_replay_contract_source(logical_path: &str) -> &'static str {
    if logical_path.ends_with(".json") {
        "snapshot"
    } else {
        "csv"
    }
}

fn get_json_string_at_path<'a>(root: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = root;
    for seg in path {
        cur = match cur {
            serde_json::Value::Object(map) => map.get(*seg)?,
            serde_json::Value::Array(arr) => arr.get(seg.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    cur.as_str()
}

fn set_json_string_at_path(root: &mut serde_json::Value, path: &[&str], val: String) -> bool {
    let Some((last, parents)) = path.split_last() else {
        return false;
    };
    let mut cur = root;
    for seg in parents {
        cur = match cur {
            serde_json::Value::Object(map) => match map.get_mut(*seg) {
                Some(next) => next,
                None => return false,
            },
            serde_json::Value::Array(arr) => match seg.parse::<usize>().ok() {
                Some(idx) => match arr.get_mut(idx) {
                    Some(next) => next,
                    None => return false,
                },
                None => return false,
            },
            _ => return false,
        };
    }
    match cur {
        serde_json::Value::Object(map) => {
            map.insert((*last).to_string(), serde_json::Value::String(val));
            true
        }
        serde_json::Value::Array(arr) => match last.parse::<usize>().ok() {
            Some(idx) if idx < arr.len() => {
                arr[idx] = serde_json::Value::String(val);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

fn missing_prereq_anomaly(
    artifact_id: &str,
    role: ArtifactRole,
    config_path: &str,
    orig: &str,
) -> Box<DependencyAnomaly> {
    Box::new(DependencyAnomaly {
        kind: DependencyAnomalyKind::MissingBlob,
        artifact_id: artifact_id.to_string(),
        role,
        logical_path: orig.to_string(),
        expected_sha256: None,
        observed_sha256: None,
        detail: format!(
            "configured replay prerequisite '{config_path}' ('{orig}') is not pinned in replay bundle (missing artifact_id '{artifact_id}')"
        ),
    })
}

fn rebind_isolated_run_config(
    raw_json: &str,
    artifacts: &[PinnedArtifactRecord],
    run_id: &str,
    recorded_reconciliation_mode: Option<&str>,
) -> Result<String, Box<DependencyAnomaly>> {
    let mut value: serde_json::Value = serde_json::from_str(raw_json).map_err(|e| {
        Box::new(bundle_anomaly(
            DependencyAnomalyKind::CorruptBundle,
            run_id,
            format!("invalid raw_run_config_json in replay bundle: {e}"),
        ))
    })?;
    if !value.is_object() {
        return Err(Box::new(bundle_anomaly(
            DependencyAnomalyKind::CorruptBundle,
            run_id,
            "raw_run_config_json must deserialize to a JSON object".to_string(),
        )));
    }

    let is_db_source = value
        .get("contract_source")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s == "database");

    let non_output: Vec<&PinnedArtifactRecord> = artifacts
        .iter()
        .filter(|a| {
            !matches!(
                a.role,
                ArtifactRole::OutputArtifact
                    | ArtifactRole::RawRunConfig
                    | ArtifactRole::ScenarioSource
            )
        })
        .collect();

    let mut by_id: BTreeMap<&str, &PinnedArtifactRecord> = BTreeMap::new();
    for a in &non_output {
        if let Some(prev) = by_id.insert(a.artifact_id.as_str(), *a)
            && (prev.logical_path != a.logical_path || prev.blob_sha256 != a.blob_sha256)
        {
            return Err(Box::new(bundle_anomaly(
                DependencyAnomalyKind::CorruptBundle,
                run_id,
                format!(
                    "conflicting duplicate artifact_id '{}' in replay bundle: '{}' ({}) vs '{}' ({})",
                    a.artifact_id,
                    prev.logical_path,
                    prev.blob_sha256,
                    a.logical_path,
                    a.blob_sha256
                ),
            )));
        }
    }

    let mut rebound_paths: BTreeSet<Vec<String>> = BTreeSet::new();

    // Pass 1: rebind every artifact carrying an explicit config_path strictly by its recorded entry.
    for a in &non_output {
        if a.config_path.is_empty() {
            continue;
        }
        let path_refs: Vec<&str> = a.config_path.iter().map(String::as_str).collect();
        if is_db_source && a.role == ArtifactRole::ContractSnapshot {
            if let Some(obj) = value.as_object_mut() {
                obj.insert(
                    "contract_source".to_string(),
                    serde_json::Value::String(
                        db_replay_contract_source(&a.logical_path).to_string(),
                    ),
                );
                obj.remove("contract_snapshot");
                obj.insert(
                    "contract_file".to_string(),
                    serde_json::Value::String(a.logical_path.clone()),
                );
            }
            rebound_paths.insert(vec!["contract_file".to_string()]);
            continue;
        }
        if path_refs.as_slice() == ["product_mappings"]
            && value.get("product_mappings").is_none_or(|v| v.is_null())
        {
            if let Some(obj) = value.as_object_mut() {
                obj.insert(
                    "product_mappings".to_string(),
                    serde_json::Value::String(a.logical_path.clone()),
                );
            }
            rebound_paths.insert(a.config_path.clone());
            continue;
        }
        if get_json_string_at_path(&value, &path_refs).is_some()
            && set_json_string_at_path(&mut value, &path_refs, a.logical_path.clone())
        {
            rebound_paths.insert(a.config_path.clone());
        }
    }

    // Pass 2: verify every configured file path is rebound (using artifact_id first, then legacy fallback).
    if is_db_source && !rebound_paths.contains(&vec!["contract_file".to_string()]) {
        let contract_rel = by_id
            .get("db_contract_snapshot")
            .map(|a| a.logical_path.clone())
            .or_else(|| find_materialized_role_path(artifacts, ArtifactRole::ContractSnapshot));
        let Some(contract_rel) = contract_rel else {
            let snap = value
                .get("contract_snapshot")
                .and_then(|v| v.as_str())
                .unwrap_or("<database>");
            return Err(missing_prereq_anomaly(
                "db_contract_snapshot",
                ArtifactRole::ContractSnapshot,
                "contract_source=database",
                snap,
            ));
        };
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "contract_source".to_string(),
                serde_json::Value::String(db_replay_contract_source(&contract_rel).to_string()),
            );
            obj.remove("contract_snapshot");
            obj.insert(
                "contract_file".to_string(),
                serde_json::Value::String(contract_rel),
            );
        }
        rebound_paths.insert(vec!["contract_file".to_string()]);
    }

    for spec in CONFIGURED_FILE_SPECS {
        if is_db_source && spec.config_path == ["contract_file"] {
            continue;
        }
        let owned_path: Vec<String> = spec.config_path.iter().map(|s| (*s).to_string()).collect();
        if rebound_paths.contains(&owned_path) {
            continue;
        }
        let Some(orig) = get_json_string_at_path(&value, spec.config_path).map(str::to_string)
        else {
            if spec.config_path == ["product_mappings"]
                && value.get("product_mappings").is_none_or(|v| v.is_null())
            {
                let pinned_pm = by_id.get("product_mappings").copied().or_else(|| {
                    non_output
                        .iter()
                        .copied()
                        .find(|a| a.role == ArtifactRole::AccountMapping)
                });
                if let Some(pm) = pinned_pm
                    && let Some(obj) = value.as_object_mut()
                {
                    obj.insert(
                        "product_mappings".to_string(),
                        serde_json::Value::String(pm.logical_path.clone()),
                    );
                }
            }
            continue;
        };

        let rebound = by_id
            .get(spec.artifact_id)
            .map(|a| a.logical_path.clone())
            .or_else(|| {
                let role_candidates: Vec<&PinnedArtifactRecord> = non_output
                    .iter()
                    .copied()
                    .filter(|a| a.role == spec.role)
                    .collect();
                match_pinned_path(&orig, &role_candidates).or_else(|| {
                    (spec.role == ArtifactRole::ContractSnapshot)
                        .then(|| find_materialized_role_path(artifacts, spec.role))
                        .flatten()
                })
            });
        match rebound {
            Some(target) => {
                set_json_string_at_path(&mut value, spec.config_path, target);
                rebound_paths.insert(owned_path);
            }
            None => {
                return Err(missing_prereq_anomaly(
                    spec.artifact_id,
                    spec.role,
                    &spec.config_path.join("."),
                    &orig,
                ));
            }
        }
    }

    // Named inner-loop scenario sets (CIR config file / AIRG directory).
    let set_count = value
        .pointer("/inner_loop/inner_loop_scenarios/sets")
        .and_then(|v| v.as_array())
        .map_or(0, Vec::len);
    for idx in 0..set_count {
        let idx_str = idx.to_string();
        let name = value
            .pointer(&format!("/inner_loop/inner_loop_scenarios/sets/{idx}/name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let kind = value
            .pointer(&format!(
                "/inner_loop/inner_loop_scenarios/sets/{idx}/source/kind"
            ))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        match kind.as_str() {
            "cir" => {
                let path = [
                    "inner_loop",
                    "inner_loop_scenarios",
                    "sets",
                    idx_str.as_str(),
                    "source",
                    "config",
                ];
                let owned: Vec<String> = path.iter().map(|s| (*s).to_string()).collect();
                if rebound_paths.contains(&owned) {
                    continue;
                }
                let Some(orig) = get_json_string_at_path(&value, &path).map(str::to_string) else {
                    continue;
                };
                let art_id = format!("inner_loop_set:{name}:cir");
                let rebound = by_id
                    .get(art_id.as_str())
                    .map(|a| a.logical_path.clone())
                    .or_else(|| {
                        let cands: Vec<&PinnedArtifactRecord> = non_output
                            .iter()
                            .copied()
                            .filter(|a| a.role == ArtifactRole::InnerLoopScenario)
                            .collect();
                        match_pinned_path(&orig, &cands)
                    });
                match rebound {
                    Some(target) => {
                        set_json_string_at_path(&mut value, &path, target);
                    }
                    None => {
                        return Err(missing_prereq_anomaly(
                            &art_id,
                            ArtifactRole::InnerLoopScenario,
                            &format!("inner_loop.inner_loop_scenarios.sets[{idx}].source.config"),
                            &orig,
                        ));
                    }
                }
            }
            "airg" => {
                let path = [
                    "inner_loop",
                    "inner_loop_scenarios",
                    "sets",
                    idx_str.as_str(),
                    "source",
                    "dir",
                ];
                let Some(orig) = get_json_string_at_path(&value, &path).map(str::to_string) else {
                    continue;
                };
                let prefix = format!("inner_loop_sets/{name}/");
                let has_dir_blobs = non_output.iter().any(|a| {
                    a.role == ArtifactRole::InnerLoopScenario && a.logical_path.starts_with(&prefix)
                });
                if has_dir_blobs {
                    set_json_string_at_path(&mut value, &path, format!("inner_loop_sets/{name}"));
                } else {
                    let art_id = format!("inner_loop_set:{name}:airg");
                    return Err(missing_prereq_anomaly(
                        &art_id,
                        ArtifactRole::InnerLoopScenario,
                        &format!("inner_loop.inner_loop_scenarios.sets[{idx}].source.dir"),
                        &orig,
                    ));
                }
            }
            _ => {}
        }
    }

    if let Some(raw_mode) = recorded_reconciliation_mode {
        let mode = raw_mode
            .parse::<actuarial_math::common::ReconciliationMode>()
            .map_err(|e| {
                Box::new(bundle_anomaly(
                    DependencyAnomalyKind::CorruptBundle,
                    run_id,
                    format!("invalid recorded reconciliation_mode in replay bundle: {e}"),
                ))
            })?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "reconciliation_mode".to_string(),
                serde_json::Value::String(mode.as_str().to_string()),
            );
        }
    }

    serde_json::to_string_pretty(&value).map_err(|e| {
        Box::new(bundle_anomaly(
            DependencyAnomalyKind::CorruptBundle,
            run_id,
            format!("failed to serialize isolated RunConfig JSON: {e}"),
        ))
    })
}

/// Verify all pinned blobs and materialize an isolated temporary workspace for
/// `replay-run` or `replay-trace` (`#646` REP-03, `#314`).
pub fn materialize_replay_workspace(
    output_dir: &Path,
    run_id: &str,
    explicit_workspace_dir: Option<&Path>,
) -> Result<MaterializedReplayWorkspace, Box<ReplayVerificationReport>> {
    let verification = verify_replay_bundle_on_disk(output_dir, run_id);
    if !verification.outcome.is_verified() {
        return Err(Box::new(verification));
    }

    let bundle = match load_replay_bundle(output_dir, run_id) {
        Ok(b) => b,
        Err(anomaly) => {
            return Err(unavailable_report(
                run_id,
                ReplayCheckMode::IsolatedRunReplay,
                *anomaly,
            ));
        }
    };

    let runs_dir = output_dir.join("runs");
    if let Some(explicit) = explicit_workspace_dir
        && path_overlaps_runs_dir(explicit, &runs_dir)
    {
        return Err(unavailable_report(
            run_id,
            ReplayCheckMode::IsolatedRunReplay,
            bundle_anomaly(
                DependencyAnomalyKind::CorruptBundle,
                run_id,
                format!(
                    "isolated workspace '{}' must not overlap original runs directory '{}'",
                    explicit.display(),
                    runs_dir.display()
                ),
            ),
        ));
    }

    let (root, cleanup_on_drop) = match explicit_workspace_dir {
        Some(dir) => (dir.to_path_buf(), false),
        None => (
            std::env::temp_dir().join(format!("rips-replay-{run_id}-{}", Uuid::new_v4())),
            true,
        ),
    };
    let cleanup_on_err = |root: &Path| {
        if cleanup_on_drop && root.exists() {
            let _ = fs::remove_dir_all(root);
        }
    };

    let data_dir = root.join("data");
    let recorded_outputs_dir = root.join("recorded_outputs");
    let raw_config_path = root.join("raw_run_config.json");
    let config_path = root.join("run_config.json");
    let blobs_dir = replay_blobs_dir(output_dir);
    let mut scenario_dir: Option<PathBuf> = None;
    let mut written_targets: BTreeMap<PathBuf, String> = BTreeMap::new();

    for artifact in &bundle.artifacts {
        if artifact.retention_tier != RetentionTier::ImmutableContentAddressedBlob
            && !artifact.required
        {
            continue;
        }
        if let Err(e) = validate_sha256_hex(&artifact.blob_sha256) {
            cleanup_on_err(&root);
            return Err(unavailable_report(
                run_id,
                ReplayCheckMode::IsolatedRunReplay,
                DependencyAnomaly {
                    kind: DependencyAnomalyKind::HashMismatch,
                    artifact_id: artifact.artifact_id.clone(),
                    role: artifact.role,
                    logical_path: artifact.logical_path.clone(),
                    expected_sha256: Some(artifact.blob_sha256.clone()),
                    observed_sha256: None,
                    detail: e,
                },
            ));
        }
        let rel = match validate_relative_path(&artifact.logical_path) {
            Ok(r) => r,
            Err(e) => {
                cleanup_on_err(&root);
                return Err(unavailable_report(
                    run_id,
                    ReplayCheckMode::IsolatedRunReplay,
                    DependencyAnomaly {
                        kind: DependencyAnomalyKind::CorruptBundle,
                        artifact_id: artifact.artifact_id.clone(),
                        role: artifact.role,
                        logical_path: artifact.logical_path.clone(),
                        expected_sha256: Some(artifact.blob_sha256.clone()),
                        observed_sha256: None,
                        detail: e,
                    },
                ));
            }
        };

        let blob_path = blobs_dir.join(&artifact.blob_sha256);
        let bytes = match fs::read(&blob_path) {
            Ok(b) => b,
            Err(e) => {
                cleanup_on_err(&root);
                return Err(unavailable_report(
                    run_id,
                    ReplayCheckMode::IsolatedRunReplay,
                    DependencyAnomaly {
                        kind: DependencyAnomalyKind::MissingBlob,
                        artifact_id: artifact.artifact_id.clone(),
                        role: artifact.role,
                        logical_path: artifact.logical_path.clone(),
                        expected_sha256: Some(artifact.blob_sha256.clone()),
                        observed_sha256: None,
                        detail: format!("failed to read blob '{}': {e}", blob_path.display()),
                    },
                ));
            }
        };
        let obs_sha = sha256_hex(&bytes);
        if bytes.len() as u64 != artifact.byte_len || obs_sha != artifact.blob_sha256 {
            cleanup_on_err(&root);
            return Err(unavailable_report(
                run_id,
                ReplayCheckMode::IsolatedRunReplay,
                DependencyAnomaly {
                    kind: DependencyAnomalyKind::HashMismatch,
                    artifact_id: artifact.artifact_id.clone(),
                    role: artifact.role,
                    logical_path: artifact.logical_path.clone(),
                    expected_sha256: Some(artifact.blob_sha256.clone()),
                    observed_sha256: Some(obs_sha),
                    detail: format!(
                        "blob integrity failed during materialization of '{}'",
                        artifact.logical_path
                    ),
                },
            ));
        }

        let target = match artifact.role {
            ArtifactRole::OutputArtifact => recorded_outputs_dir.join(&rel),
            ArtifactRole::RawRunConfig => raw_config_path.clone(),
            ArtifactRole::ScenarioSource => {
                let sdir = root.join("scenarios");
                scenario_dir = Some(sdir.clone());
                sdir.join(&rel)
            }
            _ => data_dir.join(&rel),
        };
        if let Some(prev_sha) = written_targets.get(&target)
            && prev_sha == &artifact.blob_sha256
        {
            continue;
        }
        if let Err(e) = write_bytes_atomic(&target, &bytes) {
            cleanup_on_err(&root);
            return Err(unavailable_report(
                run_id,
                ReplayCheckMode::IsolatedRunReplay,
                bundle_anomaly(DependencyAnomalyKind::CorruptBundle, run_id, e),
            ));
        }
        written_targets.insert(target, artifact.blob_sha256.clone());
    }

    for sub in ["tables", "valuation-methods"] {
        if let Err(e) = fs::create_dir_all(data_dir.join(sub)) {
            cleanup_on_err(&root);
            return Err(unavailable_report(
                run_id,
                ReplayCheckMode::IsolatedRunReplay,
                bundle_anomaly(
                    DependencyAnomalyKind::CorruptBundle,
                    run_id,
                    format!("failed to create isolated data_dir/{sub}: {e}"),
                ),
            ));
        }
    }

    let rebound_json = match rebind_isolated_run_config(
        &bundle.raw_run_config_json,
        &bundle.artifacts,
        run_id,
        bundle.execution_settings.reconciliation_mode.as_deref(),
    ) {
        Ok(j) => j,
        Err(anomaly) => {
            cleanup_on_err(&root);
            return Err(unavailable_report(
                run_id,
                ReplayCheckMode::IsolatedRunReplay,
                *anomaly,
            ));
        }
    };
    if let Err(e) = write_bytes_atomic(&config_path, rebound_json.as_bytes()) {
        cleanup_on_err(&root);
        return Err(unavailable_report(
            run_id,
            ReplayCheckMode::IsolatedRunReplay,
            bundle_anomaly(DependencyAnomalyKind::CorruptBundle, run_id, e),
        ));
    }

    Ok(MaterializedReplayWorkspace {
        root,
        data_dir,
        config_path,
        raw_config_path,
        scenario_dir,
        recorded_outputs_dir,
        bundle,
        verification,
        cleanup_on_drop,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebind_isolated_run_config_preserves_recorded_reconciliation_mode() {
        let base_full = r#"{"projection_date":"2026-01-01","reconciliation_mode":"full_audit"}"#;
        let parse_mode = |raw: &str, recorded: Option<&str>| {
            let out = rebind_isolated_run_config(raw, &[], "run-test", recorded).unwrap();
            let v: serde_json::Value = serde_json::from_str(&out).unwrap();
            v.get("reconciliation_mode")
                .and_then(|m| m.as_str())
                .map(str::to_string)
        };
        // Config full_audit overridden by CLI inline_invariants -> replay uses inline_invariants.
        assert_eq!(
            parse_mode(base_full, Some("inline_invariants")).as_deref(),
            Some("inline_invariants")
        );
        // Config omitting field overridden by CLI full_audit -> replay uses full_audit.
        assert_eq!(
            parse_mode(r#"{"projection_date":"2026-01-01"}"#, Some("full_audit")).as_deref(),
            Some("full_audit")
        );
        // Legacy bundle without recorded mode leaves original JSON untouched.
        assert_eq!(parse_mode(base_full, None).as_deref(), Some("full_audit"));
        // Corrupt recorded mode fails closed.
        let err =
            rebind_isolated_run_config(base_full, &[], "run-test", Some("bogus")).unwrap_err();
        assert_eq!(err.kind, DependencyAnomalyKind::CorruptBundle);
    }

    #[test]
    fn rebind_isolated_run_config_pins_model_risk_baseline_and_fails_when_missing() {
        let raw = r#"{
            "projection_date": "2026-01-01",
            "model_risk": {
                "cte_level": 0.7,
                "baseline_scenarios_file": "/abs/live/base_scenarios.json"
            }
        }"#;
        let art = PinnedArtifactRecord {
            artifact_id: "model_risk_baseline".into(),
            role: ArtifactRole::ModelRiskBaseline,
            logical_path: "model_risk/base_scenarios.json".into(),
            blob_sha256: "a".repeat(64),
            byte_len: 10,
            reproducibility_class: ReproducibilityClass::MarketInput,
            retention_tier: RetentionTier::ImmutableContentAddressedBlob,
            access_note: "baseline".into(),
            required: true,
            config_path: vec!["model_risk".into(), "baseline_scenarios_file".into()],
        };
        let rebound = rebind_isolated_run_config(raw, &[art], "run-mr", None).unwrap();
        let v: serde_json::Value = serde_json::from_str(&rebound).unwrap();
        assert_eq!(
            v["model_risk"]["baseline_scenarios_file"],
            "model_risk/base_scenarios.json"
        );

        let missing = rebind_isolated_run_config(raw, &[], "run-mr", None).unwrap_err();
        assert_eq!(missing.kind, DependencyAnomalyKind::MissingBlob);
        assert_eq!(missing.artifact_id, "model_risk_baseline");
        assert_eq!(missing.role, ArtifactRole::ModelRiskBaseline);
        assert!(
            missing
                .detail
                .contains("model_risk.baseline_scenarios_file"),
            "detail = {}",
            missing.detail
        );
    }

    #[test]
    fn rebind_rejects_unpinned_holdings_projection_assumptions_and_stochastic_template() {
        for (raw, want_id, want_path) in [
            (
                r#"{"projection_date":"2026-01-01","holdings_file":"inforce/h.csv"}"#,
                "holdings_file",
                "holdings_file",
            ),
            (
                r#"{"projection_date":"2026-01-01","projection_assumptions":"projection-assumptions/a.toml"}"#,
                "projection_assumptions",
                "projection_assumptions",
            ),
            (
                r#"{"projection_date":"2026-01-01","inner_loop":{"frequency":"annual","stochastic":{"num_scenarios":2,"cte_level":0.7,"scenario_template_file":"scenarios/t.toml"}}}"#,
                "inner_loop_scenario_template",
                "inner_loop.stochastic.scenario_template_file",
            ),
        ] {
            let err = rebind_isolated_run_config(raw, &[], "run-unpinned", None).unwrap_err();
            assert_eq!(err.kind, DependencyAnomalyKind::MissingBlob);
            assert_eq!(err.artifact_id, want_id);
            assert!(err.detail.contains(want_path), "detail = {}", err.detail);
        }
    }

    #[test]
    fn distinct_artifact_ids_sharing_same_file_path_both_persist() {
        let out_dir = tempfile::tempdir().unwrap();
        let bytes = b"tenor,spread\n1,0.01\n".to_vec();
        let raw = r#"{
            "projection_date": "2026-01-01",
            "credit_spread_file": "spreads/shared.csv",
            "credit_spread_ultimate_file": "spreads/shared.csv"
        }"#;
        let mk_input = |id: &str, cfg_key: &str| ReplayBlobInput {
            artifact_id: id.into(),
            role: ArtifactRole::MarketData,
            logical_path: "spreads/shared.csv".into(),
            reproducibility_class: ReproducibilityClass::MarketInput,
            retention_tier: RetentionTier::ImmutableContentAddressedBlob,
            access_note: id.into(),
            required: true,
            config_path: vec![cfg_key.into()],
            source: ReplayBlobSource::Bytes(bytes.clone()),
        };
        let policy = actuarial_math::common::NumericalPolicy::default_policy();
        let (bundle, prov) = write_replay_bundle(
            out_dir.path(),
            ReplayBundleInput {
                run_id: "run-shared-spread".into(),
                created_at_utc: "2026-12-29T00:00:00Z".into(),
                engine_build: BuildInfo {
                    version: "0.1.0".into(),
                    git_sha: "abc".into(),
                    git_short: "abc".into(),
                    git_dirty: false,
                    build_timestamp: "2026-12-29T00:00:00Z".into(),
                    rustc_version: "rustc".into(),
                    rustc_target: "target".into(),
                    features: vec![],
                },
                raw_run_config_json: raw.into(),
                numerical_policy: policy,
                execution_settings: ExecutionSettingsRecord::default(),
                nested_dependencies: NestedScenarioDependencies::default(),
                random_streams: vec![],
                output_summary: OutputSummaryDigest {
                    total_policies: 0,
                    successful_policies: 0,
                    failed_policies: 0,
                    total_transactions: 0,
                    blocks_processed: 0,
                    aggregate_checksum: String::new(),
                    metrics: vec![],
                }
                .with_computed_checksum(),
                inputs: vec![
                    mk_input("credit_spread_file", "credit_spread_file"),
                    mk_input("credit_spread_ultimate_file", "credit_spread_ultimate_file"),
                ],
            },
        )
        .unwrap();
        assert_eq!(prov.blob_count, 2); // shared spread + raw_run_config
        assert_eq!(
            bundle
                .artifacts
                .iter()
                .filter(|a| a.logical_path == "spreads/shared.csv")
                .count(),
            2
        );
        let rebound =
            rebind_isolated_run_config(raw, &bundle.artifacts, "run-shared-spread", None).unwrap();
        let v: serde_json::Value = serde_json::from_str(&rebound).unwrap();
        assert_eq!(v["credit_spread_file"], "spreads/shared.csv");
        assert_eq!(v["credit_spread_ultimate_file"], "spreads/shared.csv");
    }

    #[test]
    fn rebind_db_snapshot_json_uses_snapshot_source_and_preserves_legacy_csv() {
        let raw = r#"{"projection_date":"2026-01-01","contract_source":"database","contract_snapshot":"2026-Q4"}"#;
        let mk_art = |lp: &str| PinnedArtifactRecord {
            artifact_id: "db_contract_snapshot".into(),
            role: ArtifactRole::ContractSnapshot,
            logical_path: lp.into(),
            blob_sha256: "a".repeat(64),
            byte_len: 10,
            reproducibility_class: ReproducibilityClass::MarketInput,
            retention_tier: RetentionTier::ImmutableContentAddressedBlob,
            access_note: "test".into(),
            required: true,
            config_path: vec!["contract_file".into()],
        };

        let snap_json =
            rebind_isolated_run_config(raw, &[mk_art("snapshots/contracts.v1.json")], "r1", None)
                .expect("rebind json snapshot");
        let sv: serde_json::Value = serde_json::from_str(&snap_json).unwrap();
        assert_eq!(sv["contract_source"], "snapshot");
        assert_eq!(sv["contract_file"], "snapshots/contracts.v1.json");
        assert!(sv.get("contract_snapshot").is_none());

        let legacy_json =
            rebind_isolated_run_config(raw, &[mk_art("snapshots/contracts.csv")], "r2", None)
                .expect("rebind legacy csv");
        let lv: serde_json::Value = serde_json::from_str(&legacy_json).unwrap();
        assert_eq!(lv["contract_source"], "csv");
        assert_eq!(lv["contract_file"], "snapshots/contracts.csv");
        assert!(lv.get("contract_snapshot").is_none());
    }

    #[test]
    fn write_replay_bundle_with_metrics_distinguishes_cold_writes_from_warm_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let disk_file = dir.path().join("disk_input.csv");
        let disk_bytes = b"policy_id,val\n1,42\n";
        fs::write(&disk_file, disk_bytes).unwrap();
        let mem_bytes = b"in-memory-payload".to_vec();
        let out_dir = dir.path().join("out");
        let raw = r#"{"projection_date":"2026-01-01"}"#;
        let mk = |run_id: &str| ReplayBundleInput {
            run_id: run_id.into(),
            created_at_utc: "2026-12-30T00:00:00Z".into(),
            engine_build: BuildInfo {
                version: "0.1.0".into(),
                git_sha: "abc".into(),
                git_short: "abc".into(),
                git_dirty: false,
                build_timestamp: "2026-12-30T00:00:00Z".into(),
                rustc_version: "rustc".into(),
                rustc_target: "target".into(),
                features: vec![],
            },
            raw_run_config_json: raw.into(),
            numerical_policy: actuarial_math::common::NumericalPolicy::default_policy(),
            execution_settings: ExecutionSettingsRecord::default(),
            nested_dependencies: NestedScenarioDependencies::default(),
            random_streams: vec![],
            output_summary: OutputSummaryDigest {
                total_policies: 0,
                successful_policies: 0,
                failed_policies: 0,
                total_transactions: 0,
                blocks_processed: 0,
                aggregate_checksum: String::new(),
                metrics: vec![],
            }
            .with_computed_checksum(),
            inputs: vec![
                ReplayBlobInput {
                    artifact_id: "mem_a".into(),
                    role: ArtifactRole::MarketData,
                    logical_path: "mem/a.dat".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "mem".into(),
                    required: true,
                    config_path: vec![],
                    source: ReplayBlobSource::Bytes(mem_bytes.clone()),
                },
                ReplayBlobInput {
                    artifact_id: "shared_dup".into(),
                    role: ArtifactRole::MarketData,
                    logical_path: "mem/dup.dat".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "shared dup".into(),
                    required: true,
                    config_path: vec![],
                    source: ReplayBlobSource::SharedBytes(std::sync::Arc::from(
                        mem_bytes.as_slice(),
                    )),
                },
                ReplayBlobInput {
                    artifact_id: "disk_b".into(),
                    role: ArtifactRole::MarketData,
                    logical_path: "disk/b.csv".into(),
                    reproducibility_class: ReproducibilityClass::MarketInput,
                    retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                    access_note: "disk".into(),
                    required: true,
                    config_path: vec![],
                    source: ReplayBlobSource::FilePath(disk_file.clone()),
                },
            ],
        };

        let (b1, _p1, m1) = write_replay_bundle_with_metrics(&out_dir, mk("run-1")).unwrap();
        assert_eq!(m1.recorded_inputs_count, 2);
        assert_eq!(m1.disk_inputs_read, 1);
        assert_eq!(m1.input_bytes_read, disk_bytes.len() as u64);
        assert_eq!(m1.blob_verify_reads, 0);
        assert_eq!(m1.blob_verify_bytes_read, 0);
        assert_eq!(m1.new_blobs_written, 3); // mem/shared_dup dedup + disk + raw_run_config
        assert_eq!(
            m1.new_blob_bytes_written,
            (mem_bytes.len() + disk_bytes.len() + raw.len()) as u64
        );
        assert!(m1.bundle_bytes_written > 0);
        assert_eq!(m1.total_artifacts, 4);

        let (b2, _p2, m2) = write_replay_bundle_with_metrics(&out_dir, mk("run-2")).unwrap();
        assert_eq!(m2.recorded_inputs_count, 2);
        assert_eq!(m2.disk_inputs_read, 1);
        assert_eq!(m2.input_bytes_read, disk_bytes.len() as u64);
        assert_eq!(m2.new_blobs_written, 0);
        assert_eq!(m2.new_blob_bytes_written, 0);
        assert_eq!(m2.blob_verify_reads, 3); // unique blobs verified once per bundle
        assert_eq!(m2.blob_verify_bytes_read, m1.new_blob_bytes_written);
        assert_eq!(m2.total_artifacts, 4);
        assert_eq!(b1.artifacts, b2.artifacts);

        // Tampering an existing blob on disk must still fail loudly on the next run.
        let mem_sha = sha256_hex(&mem_bytes);
        fs::write(replay_blobs_dir(&out_dir).join(&mem_sha), b"corrupted").unwrap();
        let err = write_replay_bundle_with_metrics(&out_dir, mk("run-3")).unwrap_err();
        assert!(
            err.contains("corrupted existing content-addressed blob"),
            "{err}"
        );
    }
}
