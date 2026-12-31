//! Pure reproducible replay provenance, bundle integrity verification, and
//! isolated replay comparison (`spec/reproducible-replay/`, `#646` REP-01..03,
//! coordinated with `#314` `replay-trace`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::build_info::BuildInfo;
use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::manifest::sha256_hex;
use super::numerical::{
    DeterministicPointOutcome, ExactComparisonOutcome, NumericalPolicy, compare_bit_identical_f64,
    compare_deterministic_value,
};

/// Required evidence key for `REP-01` and `REP-02` (`CTL-02`).
pub const REPLAY_BUNDLE_EVIDENCE_KEY: &str = "replay_bundle_provenance";

/// Required evidence key for `REP-03` (`CTL-02`).
pub const REPLAY_VERIFICATION_EVIDENCE_KEY: &str = "replay_verification";

/// Version tag of the canonical `ReplayBundleManifest` schema.
pub const REPLAY_BUNDLE_FORMAT_VERSION: &str = "v1";

/// Version tag of the canonical [`ExecutionSettingsRecord`] schema (`#850`).
pub const EXECUTION_SETTINGS_VERSION: &str = "v2";

/// Sentinel stored in [`ExecutionSettingsRecord::control_evidence_digest`] when
/// canonical pre-replay control evidence cannot be serialized (`#851`).
pub const CONTROL_EVIDENCE_DIGEST_UNAVAILABLE: &str = "unavailable";

/// Maximum dependency anomalies stored directly in [`ReplayVerificationReport`].
pub const MAX_STORED_REPLAY_ANOMALIES: usize = 64;

/// Maximum numerical divergences stored directly in [`ReplayVerificationReport`].
pub const MAX_STORED_REPLAY_DIVERGENCES: usize = 64;

/// Classification of each pinned artifact retained in a replay bundle (`REP-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactRole {
    EngineBuild,
    RawRunConfig,
    ProductDefinition,
    ValuationMethod,
    ContractSnapshot,
    AssumptionBundle,
    AssumptionComponent,
    RateTable,
    AccountMapping,
    ReinsuranceConfig,
    MarketData,
    ScenarioSource,
    InnerLoopScenario,
    ModelRiskBaseline,
    NumericalPolicy,
    OutputArtifact,
}

/// Distinguishes external observed inputs from engine-computed artifacts (`REP-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReproducibilityClass {
    MarketInput,
    ComputationalArtifact,
}

/// Retention and restoration contract documented for each bundle entry (`REP-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionTier {
    ImmutableContentAddressedBlob,
    ManifestMetadata,
    RebuildableFromInputs,
    ExternalReference,
}

/// Verification and isolated replay outcome taxonomy (`REP-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayOutcome {
    ExactReproduction,
    ApprovedEquivalence,
    Mismatch,
    UnavailablePrerequisites,
}

impl ReplayOutcome {
    /// Whether verification succeeded (either bit-exact or approved equivalence).
    #[inline]
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::ExactReproduction | Self::ApprovedEquivalence)
    }
}

/// Mode under which replay verification was executed (`REP-03`, `#314`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayCheckMode {
    IntegrityOnly,
    IsolatedRunReplay,
    SinglePolicyTraceReplay,
}

/// Kind of missing or altered prerequisite preventing verified replay (`REP-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyAnomalyKind {
    MissingBundle,
    CorruptBundle,
    MissingBlob,
    HashMismatch,
    ByteLengthMismatch,
    MissingNumericalPolicy,
    MissingExecutionSetting,
    UnsupportedDeviceChange,
}

/// Metadata for a single pinned input or output artifact inside a replay bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedArtifactRecord {
    pub artifact_id: String,
    pub role: ArtifactRole,
    pub logical_path: String,
    pub blob_sha256: String,
    pub byte_len: u64,
    pub reproducibility_class: ReproducibilityClass,
    pub retention_tier: RetentionTier,
    pub access_note: String,
    pub required: bool,
    /// Optional JSON key path inside `raw_run_config_json` referencing this
    /// artifact (e.g. `["model_risk", "baseline_scenarios_file"]`), used to
    /// rebind isolated replay workspaces strictly by `artifact_id` (`#849`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_path: Vec<String>,
}

/// Random stream specification retained for deterministic Monte Carlo replay (`REP-01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RandomStreamSpec {
    pub stream_id: String,
    pub algorithm: String,
    pub seed: u64,
    pub common_random_numbers: bool,
    pub derivation_rule: String,
}

/// Material execution configuration, hardware/kernel provenance, fallbacks,
/// and governance versions recorded for replay (`REP-02`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSettingsRecord {
    /// Schema version for execution settings (`None` on legacy pre-`#850` bundles).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_version: Option<String>,
    pub run_mode: String,
    pub parallel: bool,
    pub asset_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner_loop_frequency: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inner_loop_bases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_until: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_gpu_requested: Option<bool>,
    pub gpu_attached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_mechanics_horizon_months: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_workers: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cte_aggregation_grouping: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decrement_mode: Option<crate::policy_month::DecrementMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub krd_method: Option<String>,
    /// Effective annual credit spread passed to `AirgReader` for `run_mode == "scenarios"` (`#850`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_credit_spread: Option<f64>,
    /// Observed per-(basis, family) GPU valuation routing and refusal counts (`#851`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_routing: Option<super::manifest::GpuRoutingReport>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fallback_counts: BTreeMap<String, usize>,
    pub control_catalog_version: String,
    pub control_catalog_hash: String,
    pub numerical_policy_version: String,
    pub numerical_policy_hash: String,
    pub control_evidence_digest: String,
}

impl ExecutionSettingsRecord {
    fn setting_anomaly(
        kind: DependencyAnomalyKind,
        field: &str,
        detail: String,
    ) -> Box<DependencyAnomaly> {
        let path = format!("execution_settings.{field}");
        Box::new(DependencyAnomaly {
            kind,
            artifact_id: path.clone(),
            role: ArtifactRole::RawRunConfig,
            logical_path: path,
            expected_sha256: None,
            observed_sha256: None,
            detail,
        })
    }

    fn non_finite_spread(&self, run_id: &str, s: f64) -> Box<DependencyAnomaly> {
        Self::setting_anomaly(
            DependencyAnomalyKind::CorruptBundle,
            "scenario_credit_spread",
            format!("replay bundle '{run_id}' has non-finite scenario_credit_spread ({s})"),
        )
    }

    /// Validate recorded execution settings required for reproducible replay (`#850`).
    pub fn validate_for_replay(&self, run_id: &str) -> Result<(), Box<DependencyAnomaly>> {
        if let Some(ref v) = self.settings_version
            && v != "v1"
            && v != EXECUTION_SETTINGS_VERSION
        {
            return Err(Self::setting_anomaly(
                DependencyAnomalyKind::CorruptBundle,
                "settings_version",
                format!(
                    "replay bundle '{run_id}' has unsupported settings_version '{v}' (expected 'v1' or '{EXECUTION_SETTINGS_VERSION}')"
                ),
            ));
        }
        if self.run_mode == "scenarios" {
            let _ = self.required_scenario_credit_spread(run_id)?;
        } else if let Some(s) = self.scenario_credit_spread
            && !s.is_finite()
        {
            return Err(self.non_finite_spread(run_id, s));
        }
        Ok(())
    }

    /// Return the persisted effective annual credit spread for `scenarios` replay,
    /// failing explicitly instead of inferring from today's CLI default (`#850`).
    pub fn required_scenario_credit_spread(
        &self,
        run_id: &str,
    ) -> Result<f64, Box<DependencyAnomaly>> {
        match self.scenario_credit_spread {
            Some(s) if s.is_finite() => Ok(s),
            Some(s) => Err(self.non_finite_spread(run_id, s)),
            None => Err(Self::setting_anomaly(
                DependencyAnomalyKind::MissingExecutionSetting,
                "scenario_credit_spread",
                format!(
                    "replay bundle '{run_id}' (run_mode='scenarios', settings_version={}) omits scenario_credit_spread; cannot infer from CLI default",
                    self.settings_version.as_deref().unwrap_or("legacy")
                ),
            )),
        }
    }

    /// Sum `(dispatched, cpu_mirror, refused)` counts across all bases and families (`#851`).
    pub fn gpu_routing_totals(&self) -> Option<(u64, u64, u64)> {
        let routing = self.gpu_routing.as_ref()?;
        let (mut dispatched, mut cpu_mirror, mut refused) = (0u64, 0u64, 0u64);
        for fam_map in routing.bases.values() {
            for entry in fam_map.values() {
                dispatched += entry.dispatched.values().copied().sum::<u64>();
                cpu_mirror += entry.cpu_mirror;
                refused += entry.refused.values().copied().sum::<u64>();
            }
        }
        Some((dispatched, cpu_mirror, refused))
    }

    /// True when GPU was attached or explicitly requested and any CPU fallback/refusal occurred (`#851`).
    pub fn has_gpu_cpu_fallback(&self) -> bool {
        if self.use_gpu_requested == Some(true) && !self.gpu_attached {
            return true;
        }
        (self.gpu_attached || self.use_gpu_requested == Some(true))
            && self
                .gpu_routing_totals()
                .is_some_and(|(_, cm, rf)| cm > 0 || rf > 0)
    }

    /// Idempotently mirror observed GPU routing CPU-mirror/refusal counts into `fallback_counts` (`#851`).
    pub fn merge_gpu_routing_fallbacks(&mut self) {
        if !self.gpu_attached && self.use_gpu_requested != Some(true) {
            return;
        }
        if self.use_gpu_requested == Some(true) && !self.gpu_attached {
            self.fallback_counts
                .insert("gpu_requested_unavailable".into(), 1);
        }
        let Some(ref routing) = self.gpu_routing else {
            return;
        };
        let mut cpu_mirror = 0u64;
        let mut refused: BTreeMap<String, u64> = BTreeMap::new();
        for fam_map in routing.bases.values() {
            for entry in fam_map.values() {
                cpu_mirror += entry.cpu_mirror;
                for (reason, &count) in &entry.refused {
                    *refused.entry(reason.clone()).or_insert(0) += count;
                }
            }
        }
        if cpu_mirror > 0 {
            self.fallback_counts
                .insert("gpu_routing:cpu_mirror".into(), cpu_mirror as usize);
        }
        for (reason, count) in refused {
            if count > 0 {
                self.fallback_counts
                    .insert(format!("gpu_routing:refused:{reason}"), count as usize);
            }
        }
    }

    /// Canonical execution device label identifying both backend and hardware device (`#851`).
    ///
    /// Returns `"cpu_f64"` when no GPU was attached or when `gpu_routing` proves zero GPU
    /// dispatches actually executed.
    pub fn observed_device_label(&self) -> String {
        if !self.gpu_attached {
            return "cpu_f64".into();
        }
        if self
            .gpu_routing_totals()
            .is_some_and(|(dispatched, _, _)| dispatched == 0)
        {
            return "cpu_f64".into();
        }
        fn clean(opt: Option<&str>) -> Option<&str> {
            opt.map(str::trim).filter(|s| !s.is_empty())
        }
        match (
            clean(self.gpu_backend.as_deref()),
            clean(self.gpu_device.as_deref()),
        ) {
            (Some(b), Some(d)) => format!("gpu_f32:{b}:{d}"),
            (Some(b), None) => format!("gpu_f32:{b}"),
            (None, Some(d)) => format!("gpu_f32:unknown:{d}"),
            (None, None) => "gpu_f32".into(),
        }
    }
}

/// Nested stochastic scenario dependencies and retention prerequisites (`REP-02`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NestedScenarioDependencies {
    pub outer_scenario_count: usize,
    pub outer_source_kind: String,
    pub inner_mode: String,
    pub inner_scenario_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cte_level: Option<f64>,
    pub common_random_numbers: bool,
    pub seed_derivation_formula: String,
    pub reserve_model_tier: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub access_dependencies: Vec<String>,
}

/// Explicit keyed output observation stored for bit-exact or historical-policy replay checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputMetricSnapshot {
    pub metric_id: String,
    pub scope_id: String,
    pub metric_name: String,
    pub reproducibility_class: ReproducibilityClass,
    pub value: f64,
}

/// Canonical summary of output counts, metrics, and digest recorded on the bundle (`REP-02`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSummaryDigest {
    pub total_policies: usize,
    pub successful_policies: usize,
    pub failed_policies: usize,
    pub total_transactions: usize,
    pub blocks_processed: usize,
    pub aggregate_checksum: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<OutputMetricSnapshot>,
}

impl OutputSummaryDigest {
    /// Compute order-independent SHA-256 checksum over output counts and metrics.
    pub fn compute_checksum(&self) -> String {
        let mut buf = Vec::new();
        for n in [
            self.total_policies,
            self.successful_policies,
            self.failed_policies,
            self.total_transactions,
            self.blocks_processed,
        ] {
            buf.extend_from_slice(&(n as u64).to_le_bytes());
        }
        let mut sorted: Vec<&OutputMetricSnapshot> = self.metrics.iter().collect();
        sorted.sort_by(|a, b| {
            (
                a.scope_id.as_str(),
                a.metric_name.as_str(),
                a.metric_id.as_str(),
                a.reproducibility_class,
                a.value.to_bits(),
            )
                .cmp(&(
                    b.scope_id.as_str(),
                    b.metric_name.as_str(),
                    b.metric_id.as_str(),
                    b.reproducibility_class,
                    b.value.to_bits(),
                ))
        });
        buf.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
        for m in sorted {
            for s in [&m.scope_id, &m.metric_name, &m.metric_id] {
                buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
                buf.extend_from_slice(s.as_bytes());
            }
            let cls_byte = match m.reproducibility_class {
                ReproducibilityClass::MarketInput => 0_u8,
                ReproducibilityClass::ComputationalArtifact => 1_u8,
            };
            buf.push(cls_byte);
            buf.extend_from_slice(&m.value.to_bits().to_le_bytes());
        }
        sha256_hex(&buf)
    }

    /// Return a copy with `aggregate_checksum` populated from its contents.
    pub fn with_computed_checksum(mut self) -> Self {
        self.aggregate_checksum = self.compute_checksum();
        self
    }
}

/// Compact summary stamped on [`super::manifest::RunManifest::replay_provenance`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayProvenance {
    pub format_version: String,
    pub bundle_rel_path: String,
    pub bundle_digest: String,
    pub artifact_count: usize,
    pub blob_count: usize,
    pub market_input_count: usize,
    pub computational_artifact_count: usize,
    pub random_stream_count: usize,
    pub execution_settings: ExecutionSettingsRecord,
    pub nested_dependencies: NestedScenarioDependencies,
    pub output_summary: OutputSummaryDigest,
}

/// Complete self-contained replay bundle persisted at `runs/<run_id>.replay/bundle.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayBundleManifest {
    pub format_version: String,
    pub run_id: String,
    pub created_at_utc: String,
    pub engine_build: BuildInfo,
    pub raw_run_config_json: String,
    pub numerical_policy: NumericalPolicy,
    pub execution_settings: ExecutionSettingsRecord,
    pub nested_dependencies: NestedScenarioDependencies,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub random_streams: Vec<RandomStreamSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<PinnedArtifactRecord>,
    pub output_summary: OutputSummaryDigest,
    pub bundle_digest: String,
}

#[derive(Serialize)]
struct CanonicalBundlePayload<'a> {
    format_version: &'a str,
    run_id: &'a str,
    created_at_utc: &'a str,
    engine_build: &'a BuildInfo,
    raw_run_config_json: &'a str,
    numerical_policy: &'a NumericalPolicy,
    execution_settings: &'a ExecutionSettingsRecord,
    nested_dependencies: &'a NestedScenarioDependencies,
    random_streams: &'a [RandomStreamSpec],
    artifacts: &'a [PinnedArtifactRecord],
    output_summary: &'a OutputSummaryDigest,
}

impl ReplayBundleManifest {
    /// Compute canonical SHA-256 digest over all bundle fields excluding `bundle_digest`.
    pub fn compute_digest(&self) -> Result<String, String> {
        let payload = CanonicalBundlePayload {
            format_version: &self.format_version,
            run_id: &self.run_id,
            created_at_utc: &self.created_at_utc,
            engine_build: &self.engine_build,
            raw_run_config_json: &self.raw_run_config_json,
            numerical_policy: &self.numerical_policy,
            execution_settings: &self.execution_settings,
            nested_dependencies: &self.nested_dependencies,
            random_streams: &self.random_streams,
            artifacts: &self.artifacts,
            output_summary: &self.output_summary,
        };
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| format!("failed to serialize canonical replay bundle: {e}"))?;
        Ok(sha256_hex(&bytes))
    }

    /// Populate both `output_summary.aggregate_checksum` and `bundle_digest`.
    pub fn with_computed_digest(mut self) -> Result<Self, String> {
        self.output_summary = self.output_summary.with_computed_checksum();
        self.bundle_digest = self.compute_digest()?;
        Ok(self)
    }

    /// Summarize this bundle into compact manifest provenance metadata.
    pub fn to_provenance(&self, bundle_rel_path: impl Into<String>) -> ReplayProvenance {
        let mut unique_blobs = BTreeSet::new();
        let mut market_input_count = 0usize;
        let mut computational_artifact_count = 0usize;
        for a in &self.artifacts {
            if !a.blob_sha256.is_empty() {
                unique_blobs.insert(a.blob_sha256.as_str());
            }
            match a.reproducibility_class {
                ReproducibilityClass::MarketInput => market_input_count += 1,
                ReproducibilityClass::ComputationalArtifact => computational_artifact_count += 1,
            }
        }
        ReplayProvenance {
            format_version: self.format_version.clone(),
            bundle_rel_path: bundle_rel_path.into(),
            bundle_digest: self.bundle_digest.clone(),
            artifact_count: self.artifacts.len(),
            blob_count: unique_blobs.len(),
            market_input_count,
            computational_artifact_count,
            random_stream_count: self.random_streams.len(),
            execution_settings: self.execution_settings.clone(),
            nested_dependencies: self.nested_dependencies.clone(),
            output_summary: self.output_summary.clone(),
        }
    }
}

/// Explicit governance disclosure required when replaying on a different execution device (`REP-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceChangeDisclosure {
    pub expected_device: String,
    pub observed_device: String,
    pub approved_by: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equivalence_metric_id: Option<String>,
}

impl DeviceChangeDisclosure {
    /// Validate that device change disclosure is non-empty and matches observed devices.
    pub fn validate(&self, expected_device: &str, observed_device: &str) -> Result<(), String> {
        if self.approved_by.trim().is_empty() {
            return Err("device_disclosure.approved_by must be non-empty".to_string());
        }
        if self.reason.trim().is_empty() {
            return Err("device_disclosure.reason must be non-empty".to_string());
        }
        if self.expected_device != expected_device {
            return Err(format!(
                "device_disclosure.expected_device '{}' does not match original device '{}'",
                self.expected_device, expected_device
            ));
        }
        if self.observed_device != observed_device {
            return Err(format!(
                "device_disclosure.observed_device '{}' does not match replay device '{}'",
                self.observed_device, observed_device
            ));
        }
        Ok(())
    }
}

/// First-class record of a missing or corrupted replay dependency (`REP-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencyAnomaly {
    pub kind: DependencyAnomalyKind,
    pub artifact_id: String,
    pub role: ArtifactRole,
    pub logical_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_sha256: Option<String>,
    pub detail: String,
}

/// Numerical or discrete divergence observed during isolated replay comparison (`REP-03`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayDivergence {
    pub scope_id: String,
    pub metric_name: String,
    pub expected: f64,
    pub observed: f64,
    pub abs_diff: f64,
    pub rel_diff: f64,
    pub tolerance: f64,
    pub device_equivalence_mode: bool,
    pub detail: String,
}

/// Complete verification/replay report stamped on [`super::manifest::RunManifest::replay_verification`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayVerificationReport {
    pub target_run_id: String,
    pub mode: ReplayCheckMode,
    pub outcome: ReplayOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_digest: Option<String>,
    pub checked_artifacts: usize,
    pub verified_artifacts: usize,
    pub compared_metrics: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_execution_settings: Option<ExecutionSettingsRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub simulation_overrides: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_disclosure: Option<DeviceChangeDisclosure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anomalies: Vec<DependencyAnomaly>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_missing_or_changed: Option<DependencyAnomaly>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub divergences: Vec<ReplayDivergence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergence: Option<ReplayDivergence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconstructed_numerical_policy_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisory_disclosures: Vec<String>,
    pub rep01_passed: bool,
    pub rep02_passed: bool,
    pub rep03_passed: bool,
}

impl ReplayVerificationReport {
    /// True iff all three `REP` controls passed.
    #[inline]
    pub const fn all_passed(&self) -> bool {
        self.rep01_passed && self.rep02_passed && self.rep03_passed
    }
}

/// Finite-safe float helper for JSON-round-trippable [`ReplayDivergence`] fields.
#[inline]
fn finite_or_zero(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

struct ReportAcc<'a> {
    bundle: &'a ReplayBundleManifest,
    mode: ReplayCheckMode,
    expected_device: Option<String>,
    observed_device: Option<String>,
    observed_execution_settings: Option<ExecutionSettingsRecord>,
    simulation_overrides: Vec<String>,
    device_disclosure: Option<DeviceChangeDisclosure>,
    anomalies: Vec<DependencyAnomaly>,
    first_anomaly: Option<DependencyAnomaly>,
    divergences: Vec<ReplayDivergence>,
    first_divergence: Option<ReplayDivergence>,
    advisory_disclosures: Vec<String>,
    policy_hash: Option<String>,
}

impl<'a> ReportAcc<'a> {
    fn new(
        bundle: &'a ReplayBundleManifest,
        mode: ReplayCheckMode,
        device_disclosure: Option<DeviceChangeDisclosure>,
    ) -> Self {
        let mut advisory_disclosures = Vec::new();
        if bundle.engine_build.git_dirty {
            advisory_disclosures.push(
                "dirty_engine_build: binary compiled with uncommitted git modifications".into(),
            );
        }
        Self {
            bundle,
            mode,
            expected_device: None,
            observed_device: None,
            observed_execution_settings: None,
            simulation_overrides: Vec::new(),
            device_disclosure,
            anomalies: Vec::new(),
            first_anomaly: None,
            divergences: Vec::new(),
            first_divergence: None,
            advisory_disclosures,
            policy_hash: None,
        }
    }

    fn record_anomaly(&mut self, a: DependencyAnomaly) {
        if self.first_anomaly.is_none() {
            self.first_anomaly = Some(a.clone());
        }
        if self.anomalies.len() < MAX_STORED_REPLAY_ANOMALIES {
            self.anomalies.push(a);
        }
    }

    fn corrupt_bundle(&mut self, obs: Option<String>, detail: impl Into<String>) {
        self.record_anomaly(DependencyAnomaly {
            kind: DependencyAnomalyKind::CorruptBundle,
            artifact_id: self.bundle.run_id.clone(),
            role: ArtifactRole::OutputArtifact,
            logical_path: "bundle.json".into(),
            expected_sha256: Some(self.bundle.bundle_digest.clone()),
            observed_sha256: obs,
            detail: detail.into(),
        });
    }

    fn blob_anomaly(
        &mut self,
        kind: DependencyAnomalyKind,
        a: &PinnedArtifactRecord,
        obs: Option<String>,
        detail: impl Into<String>,
    ) {
        self.record_anomaly(DependencyAnomaly {
            kind,
            artifact_id: a.artifact_id.clone(),
            role: a.role,
            logical_path: a.logical_path.clone(),
            expected_sha256: (!a.blob_sha256.is_empty()).then(|| a.blob_sha256.clone()),
            observed_sha256: obs,
            detail: detail.into(),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn push_divergence(
        &mut self,
        scope_id: impl Into<String>,
        metric_name: impl Into<String>,
        expected: f64,
        observed: f64,
        abs_diff: f64,
        rel_diff: f64,
        tolerance: f64,
        device_equivalence_mode: bool,
        detail: impl Into<String>,
    ) {
        let d = ReplayDivergence {
            scope_id: scope_id.into(),
            metric_name: metric_name.into(),
            expected: finite_or_zero(expected),
            observed: finite_or_zero(observed),
            abs_diff: finite_or_zero(abs_diff),
            rel_diff: finite_or_zero(rel_diff),
            tolerance: finite_or_zero(tolerance),
            device_equivalence_mode,
            detail: detail.into(),
        };
        if self.first_divergence.is_none() {
            self.first_divergence = Some(d.clone());
        }
        if self.divergences.len() < MAX_STORED_REPLAY_DIVERGENCES {
            self.divergences.push(d);
        }
    }

    fn verify_bundle_metadata_and_policy(&mut self) -> Option<NumericalPolicy> {
        if self.bundle.format_version != REPLAY_BUNDLE_FORMAT_VERSION {
            self.corrupt_bundle(
                None,
                format!(
                    "unsupported replay bundle format_version '{}', expected '{}'",
                    self.bundle.format_version, REPLAY_BUNDLE_FORMAT_VERSION
                ),
            );
        }
        match self.bundle.compute_digest() {
            Ok(d) if d == self.bundle.bundle_digest => {}
            Ok(d) => self.corrupt_bundle(
                Some(d),
                "bundle_digest does not match canonical bundle contents",
            ),
            Err(e) => self.corrupt_bundle(None, e),
        }
        if let Err(anomaly) = self
            .bundle
            .execution_settings
            .validate_for_replay(&self.bundle.run_id)
        {
            self.record_anomaly(*anomaly);
        }
        match NumericalPolicy::from_manifest_snapshot(&self.bundle.numerical_policy) {
            Ok(p) => {
                self.policy_hash = Some(p.policy_hash.clone());
                Some(p)
            }
            Err(e) => {
                self.record_anomaly(DependencyAnomaly {
                    kind: DependencyAnomalyKind::MissingNumericalPolicy,
                    artifact_id: "numerical_policy".into(),
                    role: ArtifactRole::NumericalPolicy,
                    logical_path: "numerical_policy".into(),
                    expected_sha256: Some(self.bundle.numerical_policy.policy_hash.clone()),
                    observed_sha256: None,
                    detail: e,
                });
                None
            }
        }
    }

    fn finish(
        self,
        outcome: ReplayOutcome,
        checked_artifacts: usize,
        verified_artifacts: usize,
        compared_metrics: usize,
        rep012: bool,
        rep03: bool,
    ) -> ReplayVerificationReport {
        ReplayVerificationReport {
            target_run_id: self.bundle.run_id.clone(),
            mode: self.mode,
            outcome,
            bundle_digest: Some(self.bundle.bundle_digest.clone()),
            checked_artifacts,
            verified_artifacts,
            compared_metrics,
            expected_device: self.expected_device,
            observed_device: self.observed_device,
            observed_execution_settings: self.observed_execution_settings,
            simulation_overrides: self.simulation_overrides,
            device_disclosure: self.device_disclosure,
            anomalies: self.anomalies,
            first_missing_or_changed: self.first_anomaly,
            divergences: self.divergences,
            first_divergence: self.first_divergence,
            reconstructed_numerical_policy_hash: self.policy_hash,
            advisory_disclosures: self.advisory_disclosures,
            rep01_passed: rep012,
            rep02_passed: rep012,
            rep03_passed: rep03,
        }
    }
}

fn compare_metric_pair(
    acc: &mut ReportAcc<'_>,
    hist_policy: &NumericalPolicy,
    device_changed: bool,
    device_disclosure: Option<&DeviceChangeDisclosure>,
    exp: &OutputMetricSnapshot,
    obs: &OutputMetricSnapshot,
) -> Result<(), String> {
    if !device_changed {
        if let ExactComparisonOutcome::Failed { reason, .. } =
            compare_bit_identical_f64(exp.value, obs.value)
        {
            let abs_diff = if exp.value.is_finite() && obs.value.is_finite() {
                (obs.value - exp.value).abs()
            } else {
                0.0
            };
            let rel_diff = if exp.value.is_finite() && obs.value.is_finite() && exp.value != 0.0 {
                abs_diff / exp.value.abs()
            } else if abs_diff > 0.0 {
                1.0
            } else {
                0.0
            };
            acc.push_divergence(
                &exp.scope_id,
                &exp.metric_name,
                exp.value,
                obs.value,
                abs_diff,
                rel_diff,
                0.0,
                false,
                format!("{reason}: expected={}, observed={}", exp.value, obs.value),
            );
        }
        return Ok(());
    }

    let rule_metric_id = match device_disclosure {
        Some(d) => match d.equivalence_metric_id.as_deref() {
            Some(id) => id,
            None => exp.metric_id.as_str(),
        },
        None => exp.metric_id.as_str(),
    };
    let rule = hist_policy.metric(rule_metric_id).and_then(|p| {
        p.deterministic.as_ref().ok_or_else(|| {
            format!("historical NumericalPolicy metric '{rule_metric_id}' lacks deterministic rule")
        })
    })?;
    match compare_deterministic_value(rule, exp.value, obs.value) {
        DeterministicPointOutcome::Passed { .. } => {}
        DeterministicPointOutcome::FailedNonFinite { reason } => acc.push_divergence(
            &exp.scope_id,
            &exp.metric_name,
            exp.value,
            obs.value,
            0.0,
            0.0,
            rule.effective_tolerance(exp.value),
            true,
            format!("{reason}: expected={}, observed={}", exp.value, obs.value),
        ),
        DeterministicPointOutcome::FailedTolerance {
            abs_diff,
            effective_tol,
            ..
        } => {
            let rel_diff = if exp.value != 0.0 {
                abs_diff / exp.value.abs()
            } else {
                abs_diff
            };
            acc.push_divergence(
                &exp.scope_id,
                &exp.metric_name,
                exp.value,
                obs.value,
                abs_diff,
                rel_diff,
                effective_tol,
                true,
                format!(
                    "exceeded historical NumericalPolicy rule '{rule_metric_id}': |diff|={abs_diff:.6e} > tol={effective_tol:.6e}"
                ),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn sample_bundle_for_test(
    run_id: &str,
    policy: NumericalPolicy,
) -> ReplayBundleManifest {
    ReplayBundleManifest {
        format_version: REPLAY_BUNDLE_FORMAT_VERSION.into(),
        run_id: run_id.into(),
        created_at_utc: "2026-12-15T00:00:00Z".into(),
        engine_build: BuildInfo {
            version: "0.1.0".into(),
            git_sha: "abc123".into(),
            git_short: "abc123".into(),
            git_dirty: false,
            build_timestamp: "2026-12-15T00:00:00Z".into(),
            rustc_version: "rustc".into(),
            rustc_target: "x86_64-unknown-linux-gnu".into(),
            features: vec![],
        },
        raw_run_config_json: "{}".into(),
        execution_settings: ExecutionSettingsRecord {
            run_mode: "projection".into(),
            parallel: true,
            asset_model: "bond_portfolio".into(),
            control_catalog_version: super::controls::CURRENT_CONTROL_CATALOG_VERSION.into(),
            control_catalog_hash: super::controls::ControlCatalog::current().catalog_hash,
            numerical_policy_version: policy.policy_version.clone(),
            numerical_policy_hash: policy.policy_hash.clone(),
            control_evidence_digest: "0".repeat(64),
            ..Default::default()
        },
        nested_dependencies: NestedScenarioDependencies {
            outer_scenario_count: 1,
            outer_source_kind: "deterministic_projection".into(),
            inner_mode: "none".into(),
            seed_derivation_formula: "none".into(),
            reserve_model_tier: "full_engine".into(),
            ..Default::default()
        },
        numerical_policy: policy,
        random_streams: vec![],
        artifacts: vec![],
        output_summary: OutputSummaryDigest {
            total_policies: 1,
            successful_policies: 1,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 1,
            aggregate_checksum: String::new(),
            metrics: vec![],
        },
        bundle_digest: String::new(),
    }
    .with_computed_digest()
    .expect("sample bundle digest")
}

fn index_metrics<'a>(
    metrics: &'a [OutputMetricSnapshot],
    label: &str,
    device_changed: bool,
    acc: &mut ReportAcc<'_>,
) -> BTreeMap<(&'a str, &'a str), &'a OutputMetricSnapshot> {
    let mut map = BTreeMap::new();
    for m in metrics {
        let key = (m.scope_id.as_str(), m.metric_name.as_str());
        if map.insert(key, m).is_some() {
            acc.push_divergence(
                &m.scope_id,
                &m.metric_name,
                m.value,
                m.value,
                0.0,
                0.0,
                0.0,
                device_changed,
                format!("duplicate {label} metric key"),
            );
        }
    }
    map
}

/// Verify replay bundle structural integrity, historical `#642` policy,
/// output checksum, and observed blob digests without recalculating (`REP-03`).
pub fn evaluate_bundle_integrity(
    bundle: &ReplayBundleManifest,
    observed_blobs: &BTreeMap<String, (u64, String)>,
) -> ReplayVerificationReport {
    let mut acc = ReportAcc::new(bundle, ReplayCheckMode::IntegrityOnly, None);
    let _ = acc.verify_bundle_metadata_and_policy();

    let computed_out_checksum = bundle.output_summary.compute_checksum();
    if computed_out_checksum != bundle.output_summary.aggregate_checksum {
        acc.record_anomaly(DependencyAnomaly {
            kind: DependencyAnomalyKind::CorruptBundle,
            artifact_id: "output_summary".into(),
            role: ArtifactRole::OutputArtifact,
            logical_path: "output_summary".into(),
            expected_sha256: Some(bundle.output_summary.aggregate_checksum.clone()),
            observed_sha256: Some(computed_out_checksum),
            detail: "output_summary.aggregate_checksum mismatch".into(),
        });
    }

    let (mut checked, mut verified) = (0usize, 0usize);
    for a in &bundle.artifacts {
        if a.retention_tier != RetentionTier::ImmutableContentAddressedBlob && !a.required {
            continue;
        }
        checked += 1;
        if a.blob_sha256.is_empty() {
            acc.blob_anomaly(
                DependencyAnomalyKind::MissingBlob,
                a,
                None,
                "required artifact has empty blob_sha256",
            );
            continue;
        }
        match observed_blobs.get(&a.blob_sha256) {
            None => acc.blob_anomaly(
                DependencyAnomalyKind::MissingBlob,
                a,
                None,
                format!(
                    "missing pinned blob '{}' for '{}'",
                    a.blob_sha256, a.logical_path
                ),
            ),
            Some((len, sha)) if *len != a.byte_len => acc.blob_anomaly(
                DependencyAnomalyKind::ByteLengthMismatch,
                a,
                Some(sha.clone()),
                format!(
                    "byte length mismatch for '{}': expected {}, observed {}",
                    a.logical_path, a.byte_len, len
                ),
            ),
            Some((_, sha)) if *sha != a.blob_sha256 => acc.blob_anomaly(
                DependencyAnomalyKind::HashMismatch,
                a,
                Some(sha.clone()),
                format!("SHA-256 mismatch for pinned blob '{}'", a.logical_path),
            ),
            Some(_) => verified += 1,
        }
    }

    let ok = acc.anomalies.is_empty();
    let outcome = if ok {
        ReplayOutcome::ExactReproduction
    } else {
        ReplayOutcome::UnavailablePrerequisites
    };
    acc.finish(outcome, checked, verified, 0, ok, ok)
}

/// Observed execution context supplied alongside replay outputs (`#851`).
pub struct ReplayComparisonObservation<'a> {
    pub observed_outputs: &'a OutputSummaryDigest,
    pub observed_execution_settings: Option<&'a ExecutionSettingsRecord>,
    pub expected_device: &'a str,
    pub observed_device: &'a str,
    pub device_disclosure: Option<DeviceChangeDisclosure>,
    pub simulation_overrides: Vec<String>,
    pub integrity_anomalies: Vec<DependencyAnomaly>,
}

/// Compare isolated replay outputs against recorded bundle outputs using exact
/// bit-identity on matching devices or the reconstructed historical `#642`
/// `NumericalPolicy` under an explicit [`DeviceChangeDisclosure`] (`REP-03`).
pub fn evaluate_replay_comparison(
    bundle: &ReplayBundleManifest,
    mode: ReplayCheckMode,
    observed_outputs: &OutputSummaryDigest,
    expected_device: &str,
    observed_device: &str,
    device_disclosure: Option<DeviceChangeDisclosure>,
    integrity_anomalies: Vec<DependencyAnomaly>,
) -> ReplayVerificationReport {
    evaluate_replay_comparison_with_observation(
        bundle,
        mode,
        ReplayComparisonObservation {
            observed_outputs,
            observed_execution_settings: None,
            expected_device,
            observed_device,
            device_disclosure,
            simulation_overrides: Vec::new(),
            integrity_anomalies,
        },
    )
}

/// Compare isolated replay outputs and observed execution settings/routing/device
/// against recorded bundle provenance (`#851`, `REP-03`).
pub fn evaluate_replay_comparison_with_observation(
    bundle: &ReplayBundleManifest,
    mode: ReplayCheckMode,
    obs: ReplayComparisonObservation<'_>,
) -> ReplayVerificationReport {
    let ReplayComparisonObservation {
        observed_outputs,
        observed_execution_settings,
        expected_device,
        observed_device,
        device_disclosure,
        simulation_overrides,
        integrity_anomalies,
    } = obs;
    let mut acc = ReportAcc::new(bundle, mode, device_disclosure.clone());
    acc.expected_device = Some(expected_device.to_string());
    acc.observed_device = Some(observed_device.to_string());
    acc.observed_execution_settings = observed_execution_settings.cloned();
    if !simulation_overrides.is_empty() {
        acc.advisory_disclosures.push(format!(
            "device_simulation_override: {}",
            simulation_overrides.join("; ")
        ));
    }
    acc.simulation_overrides = simulation_overrides;
    if bundle.execution_settings.has_gpu_cpu_fallback() {
        acc.advisory_disclosures.push(format!(
            "original_gpu_cpu_fallback: totals={:?} fallbacks={:?}",
            bundle.execution_settings.gpu_routing_totals(),
            bundle.execution_settings.fallback_counts
        ));
    }
    if let Some(obs_es) = observed_execution_settings
        && obs_es.has_gpu_cpu_fallback()
    {
        acc.advisory_disclosures.push(format!(
            "observed_gpu_cpu_fallback: totals={:?} fallbacks={:?}",
            obs_es.gpu_routing_totals(),
            obs_es.fallback_counts
        ));
    }
    for a in integrity_anomalies {
        acc.record_anomaly(a);
    }

    let hist_policy = match acc.verify_bundle_metadata_and_policy() {
        Some(p) if acc.anomalies.is_empty() => p,
        _ => {
            let n = bundle.artifacts.len();
            let v = n.saturating_sub(acc.anomalies.len());
            return acc.finish(
                ReplayOutcome::UnavailablePrerequisites,
                n,
                v,
                0,
                false,
                false,
            );
        }
    };

    let n_art = bundle.artifacts.len();
    let device_changed = expected_device != observed_device;
    if device_changed {
        let dev_err = match &device_disclosure {
            None => Some(format!(
                "undisclosed execution device change: '{expected_device}' -> '{observed_device}'"
            )),
            Some(disc) => disc.validate(expected_device, observed_device).err(),
        };
        if let Some(msg) = dev_err {
            acc.record_anomaly(DependencyAnomaly {
                kind: DependencyAnomalyKind::UnsupportedDeviceChange,
                artifact_id: "execution_device".into(),
                role: ArtifactRole::EngineBuild,
                logical_path: "execution_settings".into(),
                expected_sha256: None,
                observed_sha256: None,
                detail: msg.clone(),
            });
            acc.push_divergence(
                "__device__",
                "execution_device",
                0.0,
                1.0,
                1.0,
                1.0,
                0.0,
                device_disclosure.is_some(),
                msg,
            );
            return acc.finish(ReplayOutcome::Mismatch, n_art, n_art, 0, true, false);
        }
        if let Some(disc) = &device_disclosure {
            acc.advisory_disclosures.push(format!(
                "device_change_disclosed: '{expected_device}' -> '{observed_device}' (approved_by={}, reason={})",
                disc.approved_by, disc.reason
            ));
        }
    }

    if let Some(obs_es) = observed_execution_settings {
        let mut check_exec = |changed: bool, name: &str, rec: String, obs: String| {
            if !changed {
                return;
            }
            if !device_changed {
                acc.push_divergence(
                    "__execution__",
                    name,
                    0.0,
                    1.0,
                    1.0,
                    1.0,
                    0.0,
                    false,
                    format!("{name} mismatch between recorded {rec} and observed {obs}"),
                );
            } else {
                acc.advisory_disclosures.push(format!(
                    "{name}_changed_under_disclosed_device: {rec} -> {obs}"
                ));
            }
        };
        let rec_rt = bundle.execution_settings.gpu_routing_totals();
        check_exec(
            bundle.execution_settings.gpu_routing != obs_es.gpu_routing,
            "gpu_routing",
            format!("{rec_rt:?}"),
            format!("{:?}", obs_es.gpu_routing_totals()),
        );
        check_exec(
            bundle.execution_settings.fallback_counts != obs_es.fallback_counts,
            "fallback_counts",
            format!("{:?}", bundle.execution_settings.fallback_counts),
            format!("{:?}", obs_es.fallback_counts),
        );
    }

    for (name, exp_c, obs_c) in [
        (
            "total_policies",
            bundle.output_summary.total_policies,
            observed_outputs.total_policies,
        ),
        (
            "successful_policies",
            bundle.output_summary.successful_policies,
            observed_outputs.successful_policies,
        ),
        (
            "failed_policies",
            bundle.output_summary.failed_policies,
            observed_outputs.failed_policies,
        ),
        (
            "blocks_processed",
            bundle.output_summary.blocks_processed,
            observed_outputs.blocks_processed,
        ),
        (
            "total_transactions",
            bundle.output_summary.total_transactions,
            observed_outputs.total_transactions,
        ),
    ] {
        if exp_c != obs_c {
            let abs_diff = (exp_c as f64 - obs_c as f64).abs();
            let rel_diff = if exp_c == 0 {
                abs_diff
            } else {
                abs_diff / (exp_c as f64)
            };
            acc.push_divergence(
                "__run__",
                name,
                exp_c as f64,
                obs_c as f64,
                abs_diff,
                rel_diff,
                0.0,
                device_changed,
                format!("discrete count mismatch for '{name}': {exp_c} vs {obs_c}"),
            );
        }
    }

    let expected_map = index_metrics(
        &bundle.output_summary.metrics,
        "expected",
        device_changed,
        &mut acc,
    );
    let observed_map = index_metrics(
        &observed_outputs.metrics,
        "observed",
        device_changed,
        &mut acc,
    );
    let all_keys: BTreeSet<(&str, &str)> = expected_map
        .keys()
        .chain(observed_map.keys())
        .copied()
        .collect();
    let mut compared_metrics = 0usize;

    for (scope_id, metric_name) in all_keys {
        match (
            expected_map.get(&(scope_id, metric_name)),
            observed_map.get(&(scope_id, metric_name)),
        ) {
            (Some(exp), None) => acc.push_divergence(
                scope_id,
                metric_name,
                exp.value,
                0.0,
                exp.value.abs(),
                1.0,
                0.0,
                device_changed,
                format!("missing observed metric '{scope_id}:{metric_name}' during replay"),
            ),
            (None, Some(obs)) => acc.push_divergence(
                scope_id,
                metric_name,
                0.0,
                obs.value,
                obs.value.abs(),
                1.0,
                0.0,
                device_changed,
                format!("unexpected extra metric '{scope_id}:{metric_name}' during replay"),
            ),
            (Some(exp), Some(obs)) => {
                compared_metrics += 1;
                if let Err(e) = compare_metric_pair(
                    &mut acc,
                    &hist_policy,
                    device_changed,
                    device_disclosure.as_ref(),
                    exp,
                    obs,
                ) {
                    acc.record_anomaly(DependencyAnomaly {
                        kind: DependencyAnomalyKind::MissingNumericalPolicy,
                        artifact_id: exp.metric_id.clone(),
                        role: ArtifactRole::NumericalPolicy,
                        logical_path: "numerical_policy".into(),
                        expected_sha256: acc.policy_hash.clone(),
                        observed_sha256: None,
                        detail: e,
                    });
                    return acc.finish(
                        ReplayOutcome::UnavailablePrerequisites,
                        n_art,
                        n_art,
                        compared_metrics,
                        false,
                        false,
                    );
                }
            }
            (None, None) => {}
        }
    }

    let ok = acc.divergences.is_empty();
    let outcome = if !ok {
        ReplayOutcome::Mismatch
    } else if device_changed {
        ReplayOutcome::ApprovedEquivalence
    } else {
        ReplayOutcome::ExactReproduction
    };
    acc.finish(outcome, n_art, n_art, compared_metrics, true, ok)
}

/// Built-in `ControlDefinition`s for `#646` (`REP-01..03`), activated in `v2026.12.15` (PR 3).
pub fn replay_control_definitions() -> Vec<ControlDefinition> {
    [
        (
            "REP-01",
            "Retain immutable snapshots or verifiable references with SHA-256 checksums for build, config, products, contracts, assumptions, valuation editions/elections, mappings, market data, scenarios, and RNG streams",
            ControlFrequency::EndOfRun,
            "replay_immutable_input_preservation",
            REPLAY_BUNDLE_EVIDENCE_KEY,
        ),
        (
            "REP-02",
            "Record execution settings, hardware/kernel versions, fallbacks, MarketInput vs ComputationalArtifact classifications, nested dependencies, and output checksums",
            ControlFrequency::EndOfRun,
            "replay_execution_and_dependency_provenance",
            REPLAY_BUNDLE_EVIDENCE_KEY,
        ),
        (
            "REP-03",
            "Verify bundle integrity without recalculation or run isolated replay/trace reconstruction classifying ExactReproduction, ApprovedEquivalence, Mismatch, or UnavailablePrerequisites",
            ControlFrequency::PostPersistence,
            "replay_integrity_and_isolated_reproduction",
            REPLAY_VERIFICATION_EVIDENCE_KEY,
        ),
    ]
    .into_iter()
    .map(|(id, purpose, frequency, rule, evidence)| ControlDefinition {
        control_id: id.into(),
        owner_role: "valuation_governance".into(),
        business_purpose: purpose.into(),
        applicable_products: ProductApplicability::All,
        applicable_bases: BasisApplicability::All,
        scope: ControlScope::Run,
        frequency,
        severity: ControlSeverity::Required,
        comparison_rule: rule.into(),
        required_evidence: vec![evidence.into()],
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::CURRENT_CONTROL_CATALOG_VERSION;

    fn sample_bundle_and_blobs() -> (ReplayBundleManifest, BTreeMap<String, (u64, String)>) {
        let mut artifacts = Vec::new();
        let mut blobs = BTreeMap::new();
        for (id, role, path, bytes, cls) in [
            (
                "cfg",
                ArtifactRole::RawRunConfig,
                "run_config.json",
                &br#"{"projection_months":12}"#[..],
                ReproducibilityClass::MarketInput,
            ),
            (
                "tbl_mort",
                ArtifactRole::RateTable,
                "tables/mort.csv",
                &b"age,qx\n30,0.001\n"[..],
                ReproducibilityClass::MarketInput,
            ),
            (
                "out_monthly",
                ArtifactRole::OutputArtifact,
                "run_monthly.json",
                &br#"{"ending_reserve":1000.0}"#[..],
                ReproducibilityClass::ComputationalArtifact,
            ),
        ] {
            let sha = sha256_hex(bytes);
            let len = bytes.len() as u64;
            blobs.insert(sha.clone(), (len, sha.clone()));
            artifacts.push(PinnedArtifactRecord {
                artifact_id: id.into(),
                role,
                logical_path: path.into(),
                blob_sha256: sha,
                byte_len: len,
                reproducibility_class: cls,
                retention_tier: RetentionTier::ImmutableContentAddressedBlob,
                access_note: "content-addressed blob".into(),
                required: true,
                config_path: Vec::new(),
            });
        }
        let mut bundle = sample_bundle_for_test("rep-test-001", NumericalPolicy::default_policy());
        bundle.artifacts = artifacts;
        bundle.random_streams = vec![RandomStreamSpec {
            stream_id: "inner_stochastic".into(),
            algorithm: "chacha20_seeded".into(),
            seed: 20_261_215,
            common_random_numbers: true,
            derivation_rule: "seed + alm_month * 10_000".into(),
        }];
        bundle.output_summary = OutputSummaryDigest {
            total_policies: 10,
            successful_policies: 10,
            failed_policies: 0,
            total_transactions: 120,
            blocks_processed: 1,
            aggregate_checksum: String::new(),
            metrics: vec![
                OutputMetricSnapshot {
                    metric_id: "statutory_reserve".into(),
                    scope_id: "BLK_1".into(),
                    metric_name: "ending_statutory_reserve".into(),
                    reproducibility_class: ReproducibilityClass::ComputationalArtifact,
                    value: 1000.0,
                },
                OutputMetricSnapshot {
                    metric_id: "cash_flow".into(),
                    scope_id: "BLK_1".into(),
                    metric_name: "net_cash_flow".into(),
                    reproducibility_class: ReproducibilityClass::ComputationalArtifact,
                    value: 250.5,
                },
            ],
        };
        (bundle.with_computed_digest().expect("bundle digest"), blobs)
    }

    #[test]
    fn checksum_and_provenance_counts_are_deterministic_and_market_separated() {
        let (bundle, _) = sample_bundle_and_blobs();
        let mut reversed_out = bundle.output_summary.clone();
        reversed_out.metrics.reverse();
        assert_eq!(
            reversed_out.compute_checksum(),
            bundle.output_summary.aggregate_checksum
        );

        let prov = bundle.to_provenance("runs/rep-test-001.replay/bundle.json");
        assert_eq!(prov.artifact_count, 3);
        assert_eq!(prov.blob_count, 3);
        assert_eq!(prov.market_input_count, 2);
        assert_eq!(prov.computational_artifact_count, 1);
        assert_eq!(prov.random_stream_count, 1);
    }

    #[test]
    fn bundle_integrity_detects_missing_hash_tamper_and_corrupt_bundle() {
        let (bundle, blobs) = sample_bundle_and_blobs();
        let ok = evaluate_bundle_integrity(&bundle, &blobs);
        assert_eq!(ok.outcome, ReplayOutcome::ExactReproduction);
        assert!(ok.all_passed());
        assert_eq!(ok.verified_artifacts, 3);

        // Missing blob
        let mut missing = blobs.clone();
        missing.remove(&bundle.artifacts[1].blob_sha256);
        let rep_missing = evaluate_bundle_integrity(&bundle, &missing);
        assert_eq!(rep_missing.outcome, ReplayOutcome::UnavailablePrerequisites);
        assert!(!rep_missing.all_passed());
        let first_m = rep_missing
            .first_missing_or_changed
            .as_ref()
            .expect("anomaly");
        assert_eq!(first_m.kind, DependencyAnomalyKind::MissingBlob);
        assert_eq!(first_m.logical_path, "tables/mort.csv");

        // Tampered blob hash (same byte len, wrong sha)
        let mut bad_hash = blobs.clone();
        bad_hash.insert(
            bundle.artifacts[1].blob_sha256.clone(),
            (bundle.artifacts[1].byte_len, "f".repeat(64)),
        );
        let rep_hash = evaluate_bundle_integrity(&bundle, &bad_hash);
        assert_eq!(
            rep_hash
                .first_missing_or_changed
                .as_ref()
                .expect("anomaly")
                .kind,
            DependencyAnomalyKind::HashMismatch
        );

        // Corrupt bundle digest + dirty engine build advisory
        let mut corrupt = bundle.clone();
        corrupt.engine_build.git_dirty = true;
        corrupt.bundle_digest = "0".repeat(64);
        let rep_corrupt = evaluate_bundle_integrity(&corrupt, &blobs);
        assert_eq!(rep_corrupt.outcome, ReplayOutcome::UnavailablePrerequisites);
        assert!(
            rep_corrupt
                .advisory_disclosures
                .iter()
                .any(|d| d.contains("dirty_engine_build"))
        );
    }

    #[test]
    fn replay_comparison_classifies_exact_approved_mismatch_and_unavailable() {
        let (bundle, _) = sample_bundle_and_blobs();

        let run_cmp = |obs: &OutputSummaryDigest,
                       dev: &str,
                       disc: Option<DeviceChangeDisclosure>,
                       anom: Vec<DependencyAnomaly>| {
            evaluate_replay_comparison(
                &bundle,
                ReplayCheckMode::IsolatedRunReplay,
                obs,
                "cpu_f64",
                dev,
                disc,
                anom,
            )
        };

        // 1. Exact reproduction on identical device & bit-exact metrics.
        let exact = run_cmp(&bundle.output_summary, "cpu_f64", None, vec![]);
        assert_eq!(exact.outcome, ReplayOutcome::ExactReproduction);
        assert!(exact.all_passed());

        // 2. Same device 1-ULP drift -> Mismatch with first_divergence.
        let mut ulp_drift = bundle.output_summary.clone();
        ulp_drift.metrics[0].value = f64::from_bits(ulp_drift.metrics[0].value.to_bits() + 1);
        let rep_ulp = run_cmp(&ulp_drift, "cpu_f64", None, vec![]);
        assert_eq!(rep_ulp.outcome, ReplayOutcome::Mismatch);
        assert!(!rep_ulp.rep03_passed);
        assert_eq!(
            rep_ulp.first_divergence.as_ref().expect("div").metric_name,
            "ending_statutory_reserve"
        );

        // 3. Undisclosed device change -> Mismatch.
        let undisclosed = run_cmp(&bundle.output_summary, "gpu_f32:Metal", None, vec![]);
        assert_eq!(undisclosed.outcome, ReplayOutcome::Mismatch);
        assert_eq!(
            undisclosed
                .first_missing_or_changed
                .as_ref()
                .expect("dev")
                .kind,
            DependencyAnomalyKind::UnsupportedDeviceChange
        );

        // 4. Disclosed device change within historical #642 gpu_f32_reserve tolerance -> ApprovedEquivalence.
        let mut gpu_obs = bundle.output_summary.clone();
        gpu_obs.metrics[0].value = 1000.05; // rel diff = 5e-5 <= 5e-4 gpu_f32_reserve tol
        let disclosure = DeviceChangeDisclosure {
            expected_device: "cpu_f64".into(),
            observed_device: "gpu_f32:Metal".into(),
            approved_by: "val_lead".into(),
            reason: "Verify historical run on Apple Metal worker".into(),
            equivalence_metric_id: Some("gpu_f32_reserve".into()),
        };
        let approved = run_cmp(&gpu_obs, "gpu_f32:Metal", Some(disclosure.clone()), vec![]);
        assert_eq!(approved.outcome, ReplayOutcome::ApprovedEquivalence);
        assert!(approved.all_passed());

        // 5. Disclosed device change exceeding tolerance -> Mismatch.
        gpu_obs.metrics[0].value = 1015.0;
        let tol_fail = run_cmp(&gpu_obs, "gpu_f32:Metal", Some(disclosure), vec![]);
        assert_eq!(tol_fail.outcome, ReplayOutcome::Mismatch);
        assert!(!tol_fail.rep03_passed);

        // 6. Non-finite value -> Mismatch and JSON round-trip safe.
        let mut nan_obs = bundle.output_summary.clone();
        nan_obs.metrics[0].value = f64::NAN;
        let nan_rep = run_cmp(&nan_obs, "cpu_f64", None, vec![]);
        assert_eq!(nan_rep.outcome, ReplayOutcome::Mismatch);
        let json = serde_json::to_string(&nan_rep).expect("serialize nan report");
        let back: ReplayVerificationReport = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, nan_rep);

        // 7. Missing metric key -> Mismatch.
        let mut dropped_obs = bundle.output_summary.clone();
        dropped_obs.metrics.pop();
        assert_eq!(
            run_cmp(&dropped_obs, "cpu_f64", None, vec![]).outcome,
            ReplayOutcome::Mismatch
        );

        // 8. Pre-existing anomaly -> UnavailablePrerequisites.
        let unavail = run_cmp(
            &bundle.output_summary,
            "cpu_f64",
            None,
            vec![DependencyAnomaly {
                kind: DependencyAnomalyKind::MissingBlob,
                artifact_id: "tbl_mort".into(),
                role: ArtifactRole::RateTable,
                logical_path: "tables/mort.csv".into(),
                expected_sha256: Some("abc".into()),
                observed_sha256: None,
                detail: "blob deleted".into(),
            }],
        );
        assert_eq!(unavail.outcome, ReplayOutcome::UnavailablePrerequisites);
        assert!(!unavail.rep03_passed);
    }

    #[test]
    fn replay_control_definitions_match_rep01_to_rep03_contract() {
        let defs = replay_control_definitions();
        let ids: Vec<&str> = defs.iter().map(|d| d.control_id.as_str()).collect();
        assert_eq!(ids, vec!["REP-01", "REP-02", "REP-03"]);
        assert_eq!(defs[0].required_evidence, vec![REPLAY_BUNDLE_EVIDENCE_KEY]);
        assert_eq!(defs[1].required_evidence, vec![REPLAY_BUNDLE_EVIDENCE_KEY]);
        assert_eq!(
            defs[2].required_evidence,
            vec![REPLAY_VERIFICATION_EVIDENCE_KEY]
        );
        assert_eq!(CURRENT_CONTROL_CATALOG_VERSION, "2026.12.19");
        assert_eq!(crate::common::ControlCatalog::current().controls.len(), 61);
    }

    #[test]
    fn legacy_pinned_artifact_without_config_path_deserializes_and_preserves_digest() {
        let (bundle, _) = sample_bundle_and_blobs();
        let mut val = serde_json::to_value(&bundle).expect("serialize bundle");
        for art in val["artifacts"].as_array_mut().expect("artifacts array") {
            let obj = art.as_object_mut().expect("artifact object");
            assert!(
                !obj.contains_key("config_path"),
                "empty config_path must be omitted from serialized bundle JSON"
            );
            obj.remove("config_path");
        }
        let roundtrip: ReplayBundleManifest =
            serde_json::from_value(val).expect("deserialize legacy bundle");
        assert_eq!(roundtrip.compute_digest().unwrap(), bundle.bundle_digest);
        assert!(roundtrip.artifacts.iter().all(|a| a.config_path.is_empty()));
    }

    #[test]
    fn execution_settings_spread_validation_and_digest_invariants() {
        let (proj_bundle, blobs) = sample_bundle_and_blobs();
        let proj_val = serde_json::to_value(&proj_bundle).expect("serialize proj");
        assert!(
            proj_val["execution_settings"]
                .get("settings_version")
                .is_none(),
            "legacy projection bundle omits absent settings_version"
        );
        assert!(
            proj_val["execution_settings"]
                .get("scenario_credit_spread")
                .is_none(),
            "legacy projection bundle omits absent scenario_credit_spread"
        );
        assert_eq!(
            evaluate_bundle_integrity(&proj_bundle, &blobs).outcome,
            ReplayOutcome::ExactReproduction,
            "projection bundle without scenario_credit_spread stays valid"
        );

        let mut dirsa_bundle = proj_bundle.clone();
        dirsa_bundle.execution_settings.run_mode = "dirsa".into();
        dirsa_bundle = dirsa_bundle.with_computed_digest().unwrap();
        assert_eq!(
            evaluate_bundle_integrity(&dirsa_bundle, &blobs).outcome,
            ReplayOutcome::ExactReproduction,
            "dirsa bundle without scenario_credit_spread stays valid"
        );

        let mut legacy_scen = proj_bundle.clone();
        legacy_scen.execution_settings.run_mode = "scenarios".into();
        legacy_scen = legacy_scen.with_computed_digest().unwrap();
        let rep = evaluate_bundle_integrity(&legacy_scen, &blobs);
        assert_eq!(rep.outcome, ReplayOutcome::UnavailablePrerequisites);
        assert!(!rep.rep01_passed && !rep.rep02_passed && !rep.rep03_passed);
        let anom = rep
            .first_missing_or_changed
            .expect("missing setting anomaly");
        assert_eq!(anom.kind, DependencyAnomalyKind::MissingExecutionSetting);
        assert!(anom.detail.contains("scenario_credit_spread"));

        let mut nan_scen = legacy_scen.clone();
        nan_scen.execution_settings.scenario_credit_spread = Some(f64::NAN);
        let err = nan_scen
            .execution_settings
            .validate_for_replay(&nan_scen.run_id)
            .expect_err("NaN spread must fail");
        assert_eq!(err.kind, DependencyAnomalyKind::CorruptBundle);

        let mut s1 = legacy_scen.clone();
        s1.execution_settings.settings_version = Some(EXECUTION_SETTINGS_VERSION.into());
        s1.execution_settings.scenario_credit_spread = Some(0.01);
        s1 = s1.with_computed_digest().unwrap();
        let mut s2 = s1.clone();
        s2.execution_settings.scenario_credit_spread = Some(0.025);
        s2 = s2.with_computed_digest().unwrap();
        assert_ne!(s1.bundle_digest, s2.bundle_digest);
        assert_eq!(
            evaluate_bundle_integrity(&s2, &blobs).outcome,
            ReplayOutcome::ExactReproduction
        );
    }

    #[test]
    fn two_devices_sharing_same_backend_produce_distinct_labels_and_trigger_undisclosed_change() {
        let (mut bundle, _) = sample_bundle_and_blobs();
        bundle.execution_settings.gpu_attached = true;
        bundle.execution_settings.gpu_backend = Some("Vulkan".into());
        bundle.execution_settings.gpu_device = Some("NVIDIA GeForce RTX 3080".into());
        bundle = bundle.with_computed_digest().unwrap();

        let mut other_es = bundle.execution_settings.clone();
        other_es.gpu_device = Some("AMD Radeon RX 7900 XTX".into());
        let (exp, obs) = (
            bundle.execution_settings.observed_device_label(),
            other_es.observed_device_label(),
        );
        assert_eq!(exp, "gpu_f32:Vulkan:NVIDIA GeForce RTX 3080");
        assert_eq!(obs, "gpu_f32:Vulkan:AMD Radeon RX 7900 XTX");
        let run = |disc| {
            evaluate_replay_comparison_with_observation(
                &bundle,
                ReplayCheckMode::IsolatedRunReplay,
                ReplayComparisonObservation {
                    observed_outputs: &bundle.output_summary,
                    observed_execution_settings: Some(&other_es),
                    expected_device: &exp,
                    observed_device: &obs,
                    device_disclosure: disc,
                    simulation_overrides: Vec::new(),
                    integrity_anomalies: Vec::new(),
                },
            )
        };
        let undisclosed = run(None);
        assert_eq!(undisclosed.outcome, ReplayOutcome::Mismatch);
        assert_eq!(
            undisclosed.first_missing_or_changed.unwrap().kind,
            DependencyAnomalyKind::UnsupportedDeviceChange
        );
        let approved = run(Some(DeviceChangeDisclosure {
            expected_device: exp.clone(),
            observed_device: obs.clone(),
            approved_by: "qa-lead".into(),
            reason: "cross-vendor Vulkan replay".into(),
            equivalence_metric_id: None,
        }));
        assert_eq!(approved.outcome, ReplayOutcome::ApprovedEquivalence);
        assert_eq!(approved.expected_device.as_deref(), Some(exp.as_str()));
        assert_eq!(approved.observed_device.as_deref(), Some(obs.as_str()));
    }

    #[test]
    fn gpu_attachment_with_cpu_fallback_is_truthfully_recorded_and_checked() {
        use crate::common::manifest::{GpuRoutingBucket as B, GpuRoutingReport};

        let mut dispatched_routing = GpuRoutingReport::default();
        dispatched_routing.record("statutory", "ul_standard", B::Dispatched("local".into()));
        let mut fallback_routing = GpuRoutingReport::default();
        for _ in 0..2 {
            fallback_routing.record(
                "statutory",
                "ul_standard",
                B::Refused("dispatch_failed".into()),
            );
        }
        let (mut bundle, _) = sample_bundle_and_blobs();
        let es = &mut bundle.execution_settings;
        es.use_gpu_requested = Some(true);
        es.gpu_attached = true;
        es.gpu_backend = Some("Vulkan".into());
        es.gpu_device = Some("RTX 4090".into());
        es.gpu_routing = Some(dispatched_routing.clone());
        es.merge_gpu_routing_fallbacks();
        bundle = bundle.with_computed_digest().unwrap();

        let mut fallback_es = bundle.execution_settings.clone();
        fallback_es.gpu_routing = Some(fallback_routing);
        fallback_es.fallback_counts.clear();
        fallback_es.merge_gpu_routing_fallbacks();
        fallback_es.merge_gpu_routing_fallbacks(); // idempotent
        assert_eq!(fallback_es.observed_device_label(), "cpu_f64");
        assert!(fallback_es.has_gpu_cpu_fallback());
        assert_eq!(
            fallback_es
                .fallback_counts
                .get("gpu_routing:refused:dispatch_failed"),
            Some(&2)
        );

        let (exp, obs) = (
            bundle.execution_settings.observed_device_label(),
            fallback_es.observed_device_label(),
        );
        assert_eq!(exp, "gpu_f32:Vulkan:RTX 4090");
        assert_eq!(obs, "cpu_f64");
        let cmp = |es: &ExecutionSettingsRecord, od: &str, ov: Vec<String>| {
            evaluate_replay_comparison_with_observation(
                &bundle,
                ReplayCheckMode::IsolatedRunReplay,
                ReplayComparisonObservation {
                    observed_outputs: &bundle.output_summary,
                    observed_execution_settings: Some(es),
                    expected_device: &exp,
                    observed_device: od,
                    device_disclosure: None,
                    simulation_overrides: ov,
                    integrity_anomalies: Vec::new(),
                },
            )
        };
        let rep = cmp(
            &fallback_es,
            &obs,
            vec!["observed_device_override: test".into()],
        );
        assert_eq!(rep.outcome, ReplayOutcome::Mismatch);
        assert_eq!(
            rep.first_missing_or_changed.as_ref().unwrap().kind,
            DependencyAnomalyKind::UnsupportedDeviceChange
        );
        assert!(
            rep.advisory_disclosures
                .iter()
                .any(|d| d.contains("device_simulation_override"))
        );
        assert!(
            rep.advisory_disclosures
                .iter()
                .any(|d| d.contains("observed_gpu_cpu_fallback"))
        );

        // Same device label, changed partial routing/fallback counts -> Mismatch.
        let mut partial_routing = dispatched_routing;
        partial_routing.record("statutory", "ul_standard", B::CpuMirror);
        let mut partial_es = bundle.execution_settings.clone();
        partial_es.gpu_routing = Some(partial_routing);
        partial_es.merge_gpu_routing_fallbacks();
        let rep_rt = cmp(&partial_es, &exp, Vec::new());
        assert_eq!(rep_rt.outcome, ReplayOutcome::Mismatch);
        assert!(
            rep_rt
                .divergences
                .iter()
                .any(|d| d.metric_name == "gpu_routing")
        );
        assert!(
            rep_rt
                .divergences
                .iter()
                .any(|d| d.metric_name == "fallback_counts")
        );
    }
}
