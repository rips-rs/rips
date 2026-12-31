//! Run Manifest — records what inputs the engine consumed at runtime.
//!
//! Closes the audit trust chain: the portal shows current file hashes,
//! and the manifest records what hashes the engine saw during a run.
//! Comparing the two lets an auditor confirm reproducibility.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::ActuarialResult;
use crate::common::build_info::BuildInfo;
use crate::gpvad::{AggregateReserveProvenance, CteAggregationGrouping};

use crate::git::compute_file_hash;

// ============================================================================
// Directory hashing
// ============================================================================

/// Walk a directory recursively, return relative_path -> SHA-256 for every file.
///
/// Uses the same SHA-256 algorithm as `actuarial_math::git::compute_file_hash()`.
pub fn hash_directory(base: &Path) -> ActuarialResult<BTreeMap<String, String>> {
    let mut hashes = BTreeMap::new();
    hash_directory_inner(base, base, &mut hashes)?;
    Ok(hashes)
}

fn hash_directory_inner(
    base: &Path,
    dir: &Path,
    hashes: &mut BTreeMap<String, String>,
) -> ActuarialResult<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            hash_directory_inner(base, &path, hashes)?;
        } else {
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let hash = compute_file_hash(&path)
                .map_err(|e| crate::ActuarialError::MissingData(e.to_string()))?;
            hashes.insert(rel, hash);
        }
    }
    Ok(())
}

// ============================================================================
// Product → assumption-bundle resolution (shared by inspect + manifest)
// ============================================================================

/// SHA-256 hex digest of raw bytes.
///
/// Exposed so a caller outside this crate can fingerprint an input without
/// taking its own `sha2` dependency and inventing a second digest convention.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Incremental SHA-256 hasher exposed so callers outside `actuarial-math` can
/// stream file trees without taking a direct `sha2` dependency.
pub struct Sha256Hasher(sha2::Sha256);

impl Sha256Hasher {
    /// Create a fresh SHA-256 hasher.
    pub fn new() -> Self {
        use sha2::Digest;
        Self(sha2::Sha256::new())
    }

    /// Feed a slice of bytes into the digest.
    pub fn update(&mut self, bytes: &[u8]) {
        use sha2::Digest;
        self.0.update(bytes);
    }

    /// Stream all bytes from `file` into the digest in fixed chunks.
    pub fn update_reader(&mut self, reader: &mut impl std::io::Read) -> std::io::Result<u64> {
        let mut buf = [0_u8; 8192];
        let mut total = 0_u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                return Ok(total);
            }
            self.update(&buf[..n]);
            total += n as u64;
        }
    }

    /// Finish hashing and return the 32-byte digest.
    pub fn finalize(self) -> [u8; 32] {
        use sha2::Digest;
        self.0.finalize().into()
    }
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

/// SHA-256 hex digest over the sorted, newline-joined member file hashes.
///
/// Used for an assumption *group*'s compound hash in the `inspect` portal
/// bridge: the group's hash changes iff any constituent bundle's hash
/// changes, preserving the audit property across the multi-bundle-per-group
/// portal view.
pub fn compound_file_hash(member_hashes: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut sorted: Vec<&str> = member_hashes.iter().map(|s| s.as_str()).collect();
    sorted.sort_unstable();
    let mut hasher = Sha256::new();
    for h in sorted {
        hasher.update(h.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

// ============================================================================
// Lineage building from assumption configs
// ============================================================================

/// Complete record of what inputs the engine consumed during a projection run.
///
/// Written as JSON after each run. BTreeMap ensures deterministic output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunManifest {
    /// Unique run identifier (UUID).
    pub run_id: String,
    /// Optional human-readable name for the run.
    pub run_name: Option<String>,
    /// When the manifest was created.
    pub created_at: DateTime<Utc>,
    /// Projection start date.
    pub projection_start_date: NaiveDate,
    /// Path to the data directory used.
    pub data_dir: String,

    /// Product file hashes: product_id -> SHA-256.
    pub product_hashes: BTreeMap<String, String>,
    /// Assumption-bundle file hashes: bundle_id -> SHA-256 (Step 6).
    pub assumption_hashes: BTreeMap<String, String>,
    /// Rate table file hashes: "subdir/file.csv" -> SHA-256.
    pub rate_table_hashes: BTreeMap<String, String>,
    /// Lineage fingerprints: "product_id:basis" -> composed fingerprint (Step 6).
    pub lineage_fingerprints: BTreeMap<String, String>,
    /// Fingerprint of the account mappings and chart this run posted through.
    ///
    /// Every other input above is hashed; this one was not, and the gap was
    /// real rather than theoretical: `config/product_mappings.toml` lives
    /// OUTSIDE `data_dir`, which `hash_directory` walks, so editing it and
    /// re-running produced a different ledger with nothing in the manifest to
    /// say anything had changed. A run was reproducible in its numbers and not
    /// in its accounts.
    ///
    /// Covers the mapping source — the file's bytes, or the built-in fallback
    /// table when a run names no file — together with the chart of accounts, so
    /// a renamed or retyped account moves it too.
    ///
    /// `None` only on a manifest written before this field existed — a
    /// `--dry-run` writes no manifest at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_mapping_hash: Option<String>,

    /// Run status (e.g. "completed", "failed").
    pub status: String,
    /// Total policies in the run.
    pub total_policies: usize,
    /// Policies that projected successfully.
    pub successful_policies: usize,
    /// Policies that failed during projection.
    pub failed_policies: usize,
    /// Total accounting transactions generated.
    pub total_transactions: usize,
    /// Number of blocks processed.
    pub blocks_processed: usize,
    /// Wall-clock elapsed time in milliseconds.
    pub elapsed_ms: u64,

    /// Which per-policy / per-block detail tables this run wrote.
    ///
    /// Capture is opt-in and costly at scale — `policy_monthly_period` is a row
    /// per policy per month — so a run that writes nothing is a legitimate
    /// choice, not a fault. What was NOT legitimate is that it left no trace:
    /// afterwards, a run that captured nothing looked identical to one that had
    /// nothing to capture, and the far end of a projection is a diagnostic
    /// instrument you cannot use on data that was never written.
    ///
    /// Absent (and omitted from JSON) when the run had no tracestore
    /// configuration at all, which is itself the answer — it captured nothing.
    /// Pre-existing manifests deserialize unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_tables: Option<Vec<String>>,

    /// Engine build provenance — git SHA, dirty flag, build timestamp,
    /// rustc, target, features. Phase 4 of the build-info plan: every
    /// new manifest records exactly which engine binary produced it,
    /// closing the audit trust chain. Optional + skip_serializing_if so
    /// pre-Phase-4 manifests still deserialize cleanly (the trail page
    /// renders "build info not recorded" for them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_build: Option<BuildInfo>,

    /// Per-category rate-threshold breaches detected at run completion.
    /// Empty (and therefore omitted from JSON) when no thresholds were
    /// configured or no thresholds were exceeded. The Go server reads
    /// this slice to render a banner on the run's diagnostics page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threshold_breaches: Vec<ThresholdBreach>,

    /// **workbook-solve-for (REQ-121).** Per-policy endowment premiums
    /// solved at run setup when the projection assumptions carry
    /// `PremiumStrategy::SolveToMaturity` and the policy has no stated
    /// premium. Keyed by policy id; value is the solved annual premium
    /// (the §7702 cap when endowment was not achievable — see the run's
    /// diagnostics). Empty (omitted) on runs without the solve strategy.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub solved_endowment_premiums: BTreeMap<String, f64>,

    /// **Assumption-bundle Step 5 (REQ-111), re-keyed by
    /// per-product-assumptions Phase 2 (REQ-061).** The outer-loop
    /// assumption set each PRODUCT resolved at run start, keyed by
    /// product id, each ref carrying how the choice was made (explicit
    /// override vs. best_estimate default vs. statutory fallback).
    /// Single-product runs carry exactly one entry. Empty on
    /// pre-Step-5 manifests. Pre-Phase-2 manifests carried a single
    /// unkeyed ref; the deserializer normalizes that shape under the
    /// [`LEGACY_ANCHOR_PRODUCT_KEY`] key.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "de_outer_loop_bundle"
    )]
    pub outer_loop_bundle: BTreeMap<String, ResolvedBundleRef>,

    /// **Assumption-bundle Step 5 (REQ-111), re-keyed by
    /// per-product-assumptions Phase 1 (REQ-040).** Bundle references
    /// for every (product, basis) the run resolved: outer key is the
    /// product id, inner key the basis name (`statutory`,
    /// `best_estimate`, `guaranteed_gpv`, …). Single-product runs
    /// carry exactly one outer entry. Empty (and therefore omitted
    /// from JSON) on pre-Step-5 manifests or when the run produced no
    /// inner-loop reserves. Pre-Phase-1 manifests carried a flat
    /// basis-keyed map recording one anchor product's bundles; the
    /// deserializer normalizes that shape under the
    /// [`LEGACY_ANCHOR_PRODUCT_KEY`] outer key.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "de_basis_bundles"
    )]
    pub basis_bundles: BTreeMap<String, BTreeMap<String, ResolvedBundleRef>>,

    /// **reinvest-config R1 (REQ-031).** Resolved reinvestment-strategy
    /// label per affinity group (`product_key` → human-readable label,
    /// e.g. `months_of_outflow(3) → 20/40/30/10 @ 24/60/120/360mo,
    /// NAIC 2 Corporate, min $10000`). Populated for every group on
    /// bond-portfolio runs — groups with no configured strategy record
    /// `legacy_threshold`. Empty (and therefore omitted from JSON) on
    /// pre-feature manifests and simple-asset-model runs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reinvestment_modes: BTreeMap<String, String>,

    /// **reinvest-asset-classes R2 (REQ-141).** AG 53 PHNY review-threshold
    /// crossings evaluated at run setup: `"<group>/<class>@<tenor>mo"` →
    /// `"net_spread 3.4% > 3%"`. Review triggers (documented-rationale
    /// duty), never errors. Empty (and omitted from JSON) on pre-feature
    /// manifests and runs with no flagged classes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub phny_flags: BTreeMap<String, String>,

    /// **scenario-based-reserve.** Configured CALM / Bermuda SBA post-process
    /// reserves: `"<block>/<name>"` → a one-line summary (consumption mode,
    /// valuation-window size, prescribed-scenario labels). Config provenance so
    /// the candidate values in `block_scenario_reserve` are auditable from the
    /// manifest alone. Empty (and omitted from JSON) when none are configured.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scenario_based_reserves: BTreeMap<String, String>,

    /// Remote reserve-worker provenance (run-config remote dispatch).
    /// Present when the run configured `remote_workers`: the worker URLs
    /// and the local stochastic limit, e.g.
    /// `"urls=http://…:9090,http://…:9090; local_limit=5000"`.
    /// Absent (None) when the run computed everything in-process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_workers: Option<String>,

    /// stochastic-liability-duration provenance: the resolved
    /// `[reinvestment.dynamic.duration_targeting.stochastic]` block, e.g.
    /// `"tolerance_years=0.05; min_scenarios=10; max_scenarios=200;
    /// from_month=12"`. The per-firing outcomes are the
    /// `StochasticDurationResolved` diagnostics. Absent (None) when the block
    /// is not configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stochastic_liability_duration: Option<String>,

    /// aggregate-gpvad-reserve REQ-305: one record per aggregate stochastic
    /// reserve firing, keyed by batch id (`{block}_m{month}_stoch`) — the
    /// regulatory basis, starting assets and their basis, discount-path
    /// source, cash-flow timing, CTE level, scenario count, allocation basis,
    /// bank count, fixed-point scale and post-CTE adjustment. A reserve seeded
    /// with starting assets is not reproducible from assumptions alone. Empty
    /// (and omitted from JSON) when none ran.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aggregate_stochastic_reserve: BTreeMap<String, AggregateReserveProvenance>,

    /// Explicit local GPU / simplified-kernel dispatch provenance.
    /// Populated whenever `RunConfig.use_gpu == Some(true)` is requested on a
    /// stochastic run so auditors can verify the exact hardware adapter,
    /// backend, and `full_mechanics_horizon_months` tier boundary that
    /// produced the run's reserves. Omitted from JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_dispatch: Option<GpuDispatchProvenance>,

    /// Per-basis, per-family GPU valuation routing telemetry (`#751`). `None`
    /// (omitted from JSON) when no `ReserveDispatcher` was attached; `Some`
    /// (including `{"bases":{}}`) when a dispatcher was attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_routing: Option<GpuRoutingReport>,

    /// Company election for how stochastic policies within each ALM block were
    /// grouped before CTE aggregation (`block`, `product_family`, or
    /// `product_key`) (F3). `None` on pre-feature manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cte_aggregation_grouping: Option<CteAggregationGrouping>,

    /// Requested reconciliation execution mode (`inline_invariants` or
    /// `full_audit`, `#781`). `None` on pre-feature manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation_mode: Option<crate::common::ReconciliationMode>,

    /// Effective per-family reconciliation mode executed (disclosing
    /// `inline_unavailable` for batch-only families and `mode_conflict` across
    /// merged scenarios, `#781`). Omitted when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub family_reconciliation_modes: BTreeMap<String, crate::common::FamilyReconciliationMode>,

    /// Opt-in Variable Annuity pathwise AD Greeks provenance
    /// (`spec/pathwise-ad-greeks` REQ-301, D-6). Omitted from JSON when
    /// `va_greeks` is not enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub va_greeks: Option<VaGreeksManifestProvenance>,

    /// Opt-in Universal Life stochastic AD Greeks provenance
    /// (`spec/ad-chunking-and-ul-greeks` REQ-010, REQ-205). Omitted from JSON
    /// when `ul_greeks` is not enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ul_greeks: Option<UlGreeksManifestProvenance>,

    /// Liability Key-Rate Duration method (`bump_and_revalue` or `ad_single_pass`)
    /// actually executed across resolved KRD firings (`spec/pathwise-ad-greeks`
    /// REQ-301, REQ-302). Conservative across blocks and scenarios: records
    /// `bump_and_revalue` if any firing fell back from `ad_single_pass` to
    /// bump-and-revalue. Omitted from JSON (`None`) when key-rate duration was
    /// not configured or never resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub krd_method: Option<crate::interest::KeyRateMethod>,

    /// Structured counts of run degradations and fallbacks (diagnostics at
    /// `Warning`, `Error`, or `Critical` severity), keyed by category name
    /// (e.g. `ReserveCalculationFailed`, `ProjectionTruncated`,
    /// `LiquidationShortfall`). Empty (omitted from JSON) when a run completes
    /// with zero warnings or degradations.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub degradation_counts: BTreeMap<String, usize>,

    /// Per-block summary of KRD-immunizing reinvestment optimization
    /// (`spec/krd-reinvestment-optimizer` REQ-603, #449). Omitted from JSON
    /// when `reinvestment.dynamic.krd_immunization` is not configured.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub krd_optimization: BTreeMap<String, KrdOptimizationBlockSummary>,

    /// Opt-in Variable Annuity dynamic hedging provenance and per-block
    /// summary (`spec/va-dynamic-hedging` REQ-502, #450). Omitted from JSON
    /// when `dynamic_hedging` is not enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_hedging: Option<DynamicHedgeManifestProvenance>,

    /// Opt-in reinsurance treaty provenance and merged per-block ceded summary
    /// (`spec/reinsurance-engine-wiring` REQ-502, #447). Omitted from JSON when
    /// `reinsurance_config` is not configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reinsurance: Option<ReinsuranceManifestProvenance>,

    /// Calculation completeness (`completed`, `completed_with_warnings`, `incomplete`, `failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_quality: Option<super::controls::ResultQuality>,

    /// Release and ETL eligibility (`eligible`, `eligible_with_disclosures`, `research_only`, `blocked`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_status: Option<super::controls::PublicationStatus>,

    /// Severity-preserving diagnostic rollup (`spec/result-quality-controls` REQ-401, `#632` QLT-02).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_rollup: Option<super::controls::DiagnosticRollup>,

    /// Pre-frozen policy coverage inventory (`spec/result-quality-controls` REQ-301, `#632` QLT-01).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_coverage: Option<super::controls::PolicyCoverageSummary>,

    /// Pre-frozen outer scenario coverage inventory (`spec/result-quality-controls` REQ-301, `#632` QLT-01).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_coverage: Option<super::controls::CoverageSummary<u32>>,

    /// Versioned control evaluation report (`spec/result-quality-controls` REQ-101..104, `#631` CTL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_report: Option<super::controls::ControlEvaluationReport>,

    /// Governed research exception authorized for this run, if any (`#631` CTL-03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub research_exception: Option<super::controls::ResearchExceptionConfig>,

    /// Distribution completeness disclosure under `research_exception` (`#632` QLT-03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness_disclosure: Option<super::controls::DistributionCompletenessDisclosure>,

    /// Contextual effective assumption dispositions and pre-march table/curve coverage
    /// (`spec/assumption-disposition/`, `#635` ASM-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumption_dispositions: Option<super::assumptions::AssumptionDispositionReport>,

    /// Resolved valuation rules per `(cohort_or_product_key, basis)` (`#628` Track 3A, `#639` VAL-01).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resolved_valuation_rules:
        BTreeMap<String, BTreeMap<String, super::valuation::ResolvedValuationRule>>,

    /// Independent reserve constraint, cross-form, and tail verification report (`#639` VAL-02..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valuation_verification: Option<super::valuation::ValuationVerificationReport>,

    /// Frozen effective numerical comparison policy (`spec/numerical-policy/`, `#642` NUM-01).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numerical_policy: Option<super::numerical::NumericalPolicy>,

    /// Numerical verification and systematic-bias summary (`spec/numerical-policy/`, `#642` NUM-02..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numerical_verification: Option<super::numerical::NumericalVerificationReport>,

    /// Policy population and termination reconciliation summary (`spec/population-reconciliation/`, `#633` POP-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub population_verification: Option<super::population::PopulationVerificationReport>,

    /// Independent reference portfolio verification report (`spec/reference-portfolio/`, `#644` REF-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_verification:
        Option<super::reference_portfolio::ReferencePortfolioVerificationReport>,

    /// Execution-path equivalence verification report (`spec/execution-equivalence/`, `#643` EQV-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_equivalence: Option<super::execution_equivalence::ExecutionEquivalenceReport>,

    /// Contract value, loan & guarantee reconciliation report (`spec/contract-value-reconciliation/`, `#634` AV-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_value_verification: Option<super::contract_value::ContractValueVerificationReport>,

    /// Gross, ceded & net reinsurance reconciliation report (`spec/reinsurance-reconciliation/`, `#636` REI-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reinsurance_verification:
        Option<super::reinsurance_reconciliation::ReinsuranceVerificationReport>,

    /// Required reserve coverage, carry provenance & aggregate bridge report (`spec/reserve-coverage-reconciliation/`, `#641` RSV-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_coverage_verification:
        Option<super::reserve_coverage::ReserveCoverageVerificationReport>,

    /// Asset holdings, cash bridge & investment return reconciliation report (`spec/asset-reconciliation/`, `#638` AST-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_verification: Option<super::asset_reconciliation::AssetVerificationReport>,

    /// Accounting events, double-entry ledger & multi-basis statement reconciliation report (`spec/accounting-reconciliation/`, `#637` ACC-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting_verification:
        Option<super::accounting_reconciliation::AccountingVerificationReport>,

    /// Property-based contract invariant verification report (`spec/property-invariants/`, `#645` PROP-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property_verification: Option<super::property_invariants::PropertyVerificationReport>,

    /// Metamorphic validation report (`spec/metamorphic-validation/`, `#647` META-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metamorphic_verification: Option<super::metamorphic::MetamorphicVerificationReport>,

    /// Immutable replay input and execution provenance (`spec/reproducible-replay/`, `#646` REP-01..02).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_provenance: Option<super::replay::ReplayProvenance>,

    /// Replay integrity or isolated reproduction verification report (`spec/reproducible-replay/`, `#646` REP-03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_verification: Option<super::replay::ReplayVerificationReport>,

    /// Manifest-first baseline vs. candidate comparison report (`spec/run-comparison/`, `#648` CMP-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_comparison: Option<super::comparison::RunComparisonReport>,

    /// Signed opening-to-closing reserve movement bridge (`spec/reserve-movement-bridge/`, `#640` MOV-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_movement_bridge: Option<super::reserve_movement::ReserveMovementBridgeReport>,

    /// Immutable valuation assurance summary & exception index (`spec/assurance-portal/`, `#649` AUD-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assurance_summary: Option<super::assurance_report::AssuranceEvidenceSummary>,

    /// Operational control tier, sampling & benchmark governance report (`spec/control-tier-operations/`, `#650` OPS-01..03).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operations_governance: Option<super::operations_governance::OperationsGovernanceReport>,

    /// Outer-loop decrement mode (`None` / omitted when `ExpectedFractional`, `#451`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decrement_mode: Option<crate::policy_month::DecrementMode>,
}

impl RunManifest {
    /// Construct a completed [`RunManifest`] with empty/`None` defaults for all
    /// optional provenance fields.
    ///
    /// Callers populate only the fields relevant to their run instead of
    /// duplicating all 38 struct fields across entry points.
    pub fn new_completed(
        run_id: String,
        projection_start_date: NaiveDate,
        data_dir: String,
    ) -> Self {
        Self {
            run_id,
            run_name: None,
            created_at: Utc::now(),
            projection_start_date,
            data_dir,
            product_hashes: BTreeMap::new(),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 0,
            successful_policies: 0,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 0,
            elapsed_ms: 0,
            captured_tables: None,
            engine_build: None,
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        }
    }
}

/// Disclosed statutory reserve-credit policy for YRT treaties (`REQ-301`, D3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YrtReserveCreditPolicy {
    /// v1 does not book a `1/2 c_x` unearned mortality reserve credit for YRT (`0.0`).
    #[default]
    NoneV1,
}

/// Explicit scenario-weighting provenance for multi-scenario summaries
/// (`#628` PR 1C, `#636` REI-03).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioWeightingSummary {
    /// Weighting scheme applied across outer scenarios (currently `"equal_weight"`).
    pub scheme: String,
    /// Total scenarios evaluated in the outer sweep (`N`).
    pub scenario_count: usize,
    /// Uniform weight per scenario (`1.0 / N`, or `0.0` when `N == 0`).
    pub uniform_weight: f64,
}

impl ScenarioWeightingSummary {
    pub fn equal_weight(scenario_count: usize) -> Self {
        let uniform_weight = if scenario_count > 0 {
            1.0 / (scenario_count as f64)
        } else {
            0.0
        };
        Self {
            scheme: "equal_weight".to_string(),
            scenario_count,
            uniform_weight,
        }
    }
}

/// Equal-weighted mean across outer scenarios that preserves exact 0-ULP bit
/// identity when all scenarios produce identical values (`#636` REI-03).
pub(crate) fn equal_weight_mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let first = values[0];
    if values.iter().all(|v| v.to_bits() == first.to_bits()) {
        return first;
    }
    values.iter().sum::<f64>() / (values.len() as f64)
}

/// Summary distribution statistics (`mean`, `min`, `max`, `cte70`, `cte95`) across
/// an outer scenario fan (`#628` PR 1C, `#636` REI-03).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ScenarioMetricDistribution {
    pub mean: f64,
    pub min: f64,
    pub max: f64,
    pub cte70: f64,
    pub cte95: f64,
}

impl ScenarioMetricDistribution {
    pub fn from_samples(values: &[f64]) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        let first = values[0];
        if values.iter().all(|v| v.to_bits() == first.to_bits()) {
            return Self {
                mean: first,
                min: first,
                max: first,
                cte70: first,
                cte95: first,
            };
        }
        let mean = equal_weight_mean(values);
        let min = values
            .iter()
            .copied()
            .min_by(f64::total_cmp)
            .unwrap_or(first);
        let max = values
            .iter()
            .copied()
            .max_by(f64::total_cmp)
            .unwrap_or(first);
        Self {
            mean,
            min,
            max,
            cte70: crate::hedging::compute_upper_tail_cte(values, 0.70),
            cte95: crate::hedging::compute_upper_tail_cte(values, 0.95),
        }
    }
}

/// Single-scenario vs. multi-scenario per-block reinsurance summary payload
/// (`#628` PR 1C, `#636` REI-03).
#[derive(Debug, Clone, PartialEq)]
pub enum ReinsuranceSummaryOutcome {
    SingleScenario(BTreeMap<String, crate::reinsurance::BlockReinsuranceSummary>),
    MultiScenario(BTreeMap<String, crate::reinsurance::MultiScenarioBlockReinsuranceSummary>),
}

/// Single-scenario vs. multi-scenario per-block dynamic hedging summary payload
/// (`#628` PR 1C).
#[derive(Debug, Clone, PartialEq)]
pub enum HedgeSummaryOutcome {
    SingleScenario(BTreeMap<String, crate::hedging::BlockHedgeSummary>),
    MultiScenario(BTreeMap<String, crate::hedging::MultiScenarioBlockHedgeSummary>),
}

/// Audit provenance and per-block ceded summary recorded on
/// [`RunManifest::reinsurance`] (`spec/reinsurance-engine-wiring` REQ-502, #447;
/// multi-scenario disambiguation `#628` PR 1C, `#636` REI-03).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReinsuranceManifestProvenance {
    pub config_path: String,
    pub config_hash: String,
    pub yrt_reserve_credit_policy: YrtReserveCreditPolicy,
    /// Product code -> matched `(treaty_id, treaty_kind)` in deterministic order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub matched_treaties: BTreeMap<String, String>,
    /// Blocks where Term YRT evaluated `NAAR = DB` because no `fixed_reserves`
    /// schedule was loaded (`yrt_term_reserve_absent_using_face`, D2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub yrt_term_unscheduled_blocks: Vec<String>,
    /// Single-projection per-block cumulative ceded cash flows and ending reserve credits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blocks: BTreeMap<String, crate::reinsurance::BlockReinsuranceSummary>,
    /// Multi-scenario per-block reinsurance summaries separating scenario weighting,
    /// expected financial values, distributions, and execution totals (`#636` REI-03).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub multi_scenario_blocks:
        BTreeMap<String, crate::reinsurance::MultiScenarioBlockReinsuranceSummary>,
}

/// Audit provenance and per-block summary for dynamic VA hedging
/// recorded on [`RunManifest::dynamic_hedging`] (`spec/va-dynamic-hedging`
/// REQ-502, #450; multi-scenario disambiguation `#628` PR 1C).
/// Intentionally carries no statutory VM-21 labels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DynamicHedgeManifestProvenance {
    pub greek_target: crate::hedging::HedgeGreekTarget,
    pub target_basis: String,
    pub delta_source: crate::hedging::HedgeDeltaSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_mode: Option<crate::gpu::DeltaSeedMode>,
    pub rate_rho_mode: crate::gpu::RateRhoMode,
    pub rebalance_frequency: crate::hedging::RebalanceFrequency,
    pub swap_tenor_months: u32,
    pub target_delta_ratio: f64,
    pub target_rho_ratio: f64,
    pub error_factor_e: f64,
    pub futures_transaction_cost_bps: f64,
    pub futures_roll_cost_bps: f64,
    pub swap_transaction_cost_bps: f64,
    pub swap_roll_cost_bps: f64,
    pub include_inception_cost: bool,
    /// Single-projection per-block dynamic hedging summary.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blocks: BTreeMap<String, crate::hedging::BlockHedgeSummary>,
    /// Multi-scenario per-block dynamic hedging summaries separating expected
    /// financial P&L/costs, distributions, and execution counters (`#628` PR 1C).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub multi_scenario_blocks: BTreeMap<String, crate::hedging::MultiScenarioBlockHedgeSummary>,
}

impl DynamicHedgeManifestProvenance {
    /// Build manifest provenance from validated config + single- or multi-scenario
    /// per-block summaries. Returns `None` when `cfg` is absent or `enabled == false`.
    pub fn from_config_and_outcome(
        cfg: Option<&crate::hedging::DynamicHedgeConfig>,
        va_greeks: Option<&crate::gpu::VaGreeksConfig>,
        outcome: HedgeSummaryOutcome,
    ) -> Option<Self> {
        let cfg = cfg.filter(|c| c.enabled)?;
        let validated = cfg.validate().ok()?;
        let (delta_mode, rate_rho_mode) = match va_greeks {
            Some(vg) => (vg.delta_mode, vg.rate_rho_mode),
            None => (None, crate::gpu::RateRhoMode::default()),
        };
        let (blocks, multi_scenario_blocks) = match outcome {
            HedgeSummaryOutcome::SingleScenario(b) => (b, BTreeMap::new()),
            HedgeSummaryOutcome::MultiScenario(mb) => (BTreeMap::new(), mb),
        };
        Some(Self {
            greek_target: validated.greek_target,
            target_basis: cfg.target_basis.clone(),
            delta_source: cfg.delta_source,
            delta_mode,
            rate_rho_mode,
            rebalance_frequency: cfg.rebalance_frequency,
            swap_tenor_months: cfg.swap_tenor_months,
            target_delta_ratio: cfg.target_delta_ratio,
            target_rho_ratio: cfg.target_rho_ratio,
            error_factor_e: validated.error_factor_e,
            futures_transaction_cost_bps: cfg.futures_transaction_cost_bps,
            futures_roll_cost_bps: cfg.futures_roll_cost_bps,
            swap_transaction_cost_bps: cfg.swap_transaction_cost_bps,
            swap_roll_cost_bps: cfg.swap_roll_cost_bps,
            include_inception_cost: cfg.include_inception_cost,
            blocks,
            multi_scenario_blocks,
        })
    }
}

/// End-of-run per-block summary surfaced in `KrdReinvestmentSummary` and
/// [`RunManifest::krd_optimization`] (`spec/krd-reinvestment-optimizer` REQ-603).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KrdOptimizationBlockSummary {
    /// Number of outer scenarios aggregated into these execution counts when
    /// emitted by a multi-scenario run (`None` on single-projection runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenarios_executed: Option<usize>,
    pub optimized_months: u32,
    pub fallback_months: u32,
    pub pre_firing_months: u32,
    pub transition_count: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fallback_reasons: BTreeMap<String, u32>,
    pub max_krd_age_months_observed: u32,
    pub mean_post_dv01_mismatch: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources_used: Vec<String>,
}

impl KrdOptimizationBlockSummary {
    /// Merge another scenario/segment's block summary into `self`.
    pub fn merge(&mut self, other: &Self) {
        let total_opt = self.optimized_months + other.optimized_months;
        if total_opt > 0 {
            let weighted = self.mean_post_dv01_mismatch * f64::from(self.optimized_months)
                + other.mean_post_dv01_mismatch * f64::from(other.optimized_months);
            self.mean_post_dv01_mismatch = weighted / f64::from(total_opt);
        }
        self.optimized_months = total_opt;
        self.fallback_months += other.fallback_months;
        self.pre_firing_months += other.pre_firing_months;
        self.transition_count += other.transition_count;
        self.max_krd_age_months_observed = self
            .max_krd_age_months_observed
            .max(other.max_krd_age_months_observed);
        for (k, &v) in &other.fallback_reasons {
            *self.fallback_reasons.entry(k.clone()).or_insert(0) += v;
        }
        let mut sources: std::collections::BTreeSet<String> =
            self.sources_used.iter().cloned().collect();
        sources.extend(other.sources_used.iter().cloned());
        self.sources_used = sources.into_iter().collect();
    }
}

/// Audit provenance for local GPU reserve dispatch recorded on [`RunManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDispatchProvenance {
    /// Whether `use_gpu: true` was explicitly requested in `RunConfig`.
    pub requested: bool,
    /// Whether a local hardware GPU dispatcher was actually attached.
    pub attached: bool,
    /// GPU backend name (e.g. `"metal"`, `"vulkan"`), if attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Hardware adapter name (e.g. `"Apple M4 Pro"`, `"NVIDIA GeForce RTX 3080"`), if attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Configured `full_mechanics_horizon_months` tier boundary, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_mechanics_horizon_months: Option<u32>,
    /// wgpu backends enabled for adapter selection (`PRIMARY` unless `WGPU_BACKEND` overrides), `#805`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_backends: Option<Vec<String>>,
    /// Raw `WGPU_BACKEND` environment override, when set (`#805`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wgpu_backend_override: Option<String>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Destination bucket for one firing `(scenario, block_id, alm_month, family, basis)` unit (`#751`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuRoutingBucket {
    Dispatched(String),
    CpuMirror,
    Refused(String),
}

/// Per-`(basis_name, family)` GPU valuation routing and refusal counts (`#751`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuBasisRouting {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dispatched: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cpu_mirror: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refused: BTreeMap<String, u64>,
}

impl GpuBasisRouting {
    /// Sum `other` into `self` key-by-key.
    pub fn merge(&mut self, other: &Self) {
        for (executor, &count) in &other.dispatched {
            *self.dispatched.entry(executor.clone()).or_insert(0) += count;
        }
        self.cpu_mirror += other.cpu_mirror;
        for (reason, &count) in &other.refused {
            *self.refused.entry(reason.clone()).or_insert(0) += count;
        }
    }

    /// Total firing units recorded across all buckets.
    pub fn total_units(&self) -> u64 {
        self.dispatched.values().copied().sum::<u64>()
            + self.cpu_mirror
            + self.refused.values().copied().sum::<u64>()
    }
}

/// Per-basis, per-family GPU valuation routing telemetry serialized in
/// [`RunManifest::gpu_routing`] and `ProgressEvent::RunCompleted` (`#751`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuRoutingReport {
    /// `basis_name -> family_key ("ul_standard" | "variable_annuity" | "rila" | "iul") -> counts`.
    #[serde(default)]
    pub bases: BTreeMap<String, BTreeMap<String, GpuBasisRouting>>,
}

impl GpuRoutingReport {
    /// Record one firing `(basis, family_key)` unit into `bucket`.
    pub fn record(
        &mut self,
        basis: impl Into<String>,
        family_key: impl Into<String>,
        bucket: GpuRoutingBucket,
    ) {
        let e = self
            .bases
            .entry(basis.into())
            .or_default()
            .entry(family_key.into())
            .or_default();
        match bucket {
            GpuRoutingBucket::Dispatched(ex) => *e.dispatched.entry(ex).or_insert(0) += 1,
            GpuRoutingBucket::CpuMirror => e.cpu_mirror += 1,
            GpuRoutingBucket::Refused(r) => *e.refused.entry(r).or_insert(0) += 1,
        }
    }

    /// Additively merge `other` into `self` across all keys.
    pub fn merge(&mut self, other: &Self) {
        for (basis, fams) in &other.bases {
            let dst = self.bases.entry(basis.clone()).or_default();
            for (fam, rt) in fams {
                dst.entry(fam.clone()).or_default().merge(rt);
            }
        }
    }

    /// Total firing units recorded across every basis, family, and bucket.
    pub fn total_units(&self) -> u64 {
        self.bases
            .values()
            .flat_map(|f| f.values())
            .map(GpuBasisRouting::total_units)
            .sum()
    }
}

/// Audit provenance for opt-in Variable Annuity pathwise AD Greeks recorded on
/// [`RunManifest`] (`spec/pathwise-ad-greeks` REQ-301, D-6;
/// `spec/ad-chunking-and-ul-greeks` REQ-010..REQ-011).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaGreeksManifestProvenance {
    /// Active Delta seeding mode (`total_account_value` or `equity_only`).
    pub delta_mode: crate::gpu::DeltaSeedMode,
    /// Active Rho rate-shock definition (`discount_only` or `risk_neutral_gbm_drift`).
    pub rate_rho_mode: crate::gpu::RateRhoMode,
    /// Active Fee sensitivity lane target (`all_fees`, `contract_me_admin`, or `rider_fees`).
    pub fee_target: crate::gpu::FeeSensitivityTarget,
    /// Whether VA key-rate duration profiles were requested.
    pub compute_krd: bool,
    /// Whether multiplicative mortality sensitivity was requested.
    pub compute_mortality: bool,
    /// Additional sensitivities requested beyond `(Delta, Rho, Fee)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_sensitivities: Vec<crate::gpu::VaSensitivity>,
    /// Policy governing blocks whose reported reserve ran on `FullEngine`.
    #[serde(default)]
    pub full_engine_policy: crate::ad::FullEngineGreeksPolicy,
    /// Registered kernel identifier executed (`"variable_annuity_greeks"`).
    pub kernel_id: String,
    /// Model tier executing VA Greeks (`SimplifiedKernel` or `FullEngine`).
    pub model_tier: crate::gpvad::ReserveModelTier,
    /// Model tier that produced the block's reported reserve.
    #[serde(default)]
    pub reserve_model_tier: crate::gpvad::ReserveModelTier,
    /// Numerical method that produced the Greeks (`ad_forward`, `full_engine_bump`, ...).
    #[serde(default)]
    pub method: crate::ad::GreeksMethod,
    /// Observed accumulation mode (`GpuWorkgroupF32Neumaier` or `ExactCpuF64`).
    pub accumulation_mode: crate::gpvad::AccumulationMode,
}

/// Audit provenance for opt-in Universal Life stochastic AD Greeks recorded on
/// [`RunManifest`] (`spec/ad-chunking-and-ul-greeks` REQ-010, REQ-011, REQ-205).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UlGreeksManifestProvenance {
    /// Requested UL sensitivities (effective list).
    pub sensitivities: Vec<crate::gpu::UlSensitivity>,
    /// Discontinuity handling policy (`fallback_to_bump_and_revalue` or `refuse`).
    pub discontinuity_policy: crate::gpu::DiscontinuityPolicy,
    /// Policy governing blocks whose reported reserve ran on `FullEngine`.
    pub full_engine_policy: crate::ad::FullEngineGreeksPolicy,
    /// Registered kernel identifier executed (`"ul_standard_greeks"`).
    pub kernel_id: String,
    /// Model tier executing UL Greeks (`SimplifiedKernel` or `FullEngine`).
    pub model_tier: crate::gpvad::ReserveModelTier,
    /// Model tier that produced the block's reported reserve.
    pub reserve_model_tier: crate::gpvad::ReserveModelTier,
    /// Numerical method that produced the Greeks (`ad_forward`, `bump_and_revalue_fallback`, `full_engine_bump`).
    pub method: crate::ad::GreeksMethod,
    /// Observed accumulation mode (`GpuWorkgroupF32Neumaier` or `ExactCpuF64`).
    pub accumulation_mode: crate::gpvad::AccumulationMode,
    /// Total discontinuous `(policy, scenario)` jump events observed across UL blocks.
    #[serde(default)]
    pub total_jump_events: u64,
}

/// Outer key under which a pre-per-product (flat, basis-keyed)
/// `basis_bundles` map is normalized on read. Those manifests recorded
/// one anchor product's bundles without saying which product it was.
pub const LEGACY_ANCHOR_PRODUCT_KEY: &str = "(anchor)";

/// Deserialize `basis_bundles` accepting both the per-product nested
/// shape and the pre-per-product flat (basis-keyed) shape; flat maps
/// normalize under [`LEGACY_ANCHOR_PRODUCT_KEY`].
pub fn de_basis_bundles<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, BTreeMap<String, ResolvedBundleRef>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Shape {
        Nested(BTreeMap<String, BTreeMap<String, ResolvedBundleRef>>),
        Flat(BTreeMap<String, ResolvedBundleRef>),
    }
    Ok(match Shape::deserialize(deserializer)? {
        Shape::Nested(n) => n,
        Shape::Flat(f) if f.is_empty() => BTreeMap::new(),
        Shape::Flat(f) => BTreeMap::from([(LEGACY_ANCHOR_PRODUCT_KEY.to_string(), f)]),
    })
}

/// Deserialize `outer_loop_bundle` accepting both the per-product map
/// shape and the pre-Phase-2 single-ref (or null) shape; a bare ref
/// normalizes under [`LEGACY_ANCHOR_PRODUCT_KEY`].
pub fn de_outer_loop_bundle<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, ResolvedBundleRef>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Shape {
        Map(BTreeMap<String, ResolvedBundleRef>),
        Single(Option<ResolvedBundleRef>),
    }
    Ok(match Shape::deserialize(deserializer)? {
        Shape::Map(m) => m,
        Shape::Single(None) => BTreeMap::new(),
        Shape::Single(Some(r)) => BTreeMap::from([(LEGACY_ANCHOR_PRODUCT_KEY.to_string(), r)]),
    })
}

/// Audit record of a bundle / assumption-set the engine resolved at run
/// start. Recorded on `RunManifest.outer_loop_bundle` and
/// `RunManifest.basis_bundles` so an auditor can reconstruct exactly
/// which assumption file backed the run.
///
/// Fields are populated from the resolved `AssumptionBundle` (or
/// Why a particular outer-loop bundle was selected. Recorded on the
/// run manifest alongside the resolved id so an auditor can
/// distinguish explicit picks from defaulted picks at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OuterLoopSource {
    /// `RunConfig.outer_loop_assumption_bundle` named the bundle.
    Explicit,
    /// The product's `best_estimate` `[[valuation_bases]]` entry
    /// supplied the bundle (the actuarial-natural default).
    ProductBestEstimate,
    /// The product had no `best_estimate` basis, so the engine fell
    /// back to the `statutory` basis bundle.
    ProductStatutoryFallback,
}

/// `LegacyAdaptedBundle`) post-Step-2; `source` distinguishes the new
/// bundle path from the legacy projection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedBundleRef {
    /// Bundle id (new shape) or synthesized `<group>_<basis>_legacy`
    /// (legacy-adapted shape).
    pub bundle_id: String,
    /// Effective period start of the resolved bundle.
    pub effective_start: NaiveDate,
    /// Effective period end (inclusive) when bounded; omitted when
    /// the bundle is open-ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_end: Option<NaiveDate>,
    /// Absolute path to the source file on disk. `None` when the
    /// bundle was synthesized from a legacy basis block on the fly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    /// Where the bundle was loaded from (production / local /
    /// legacy-adapted).
    pub source_tag: BundleSourceTag,
    /// Resolved discount-mode label from the bundle's `[discount]` section,
    /// e.g. `"flat(0.045)"`, `"curves_per_step(curves/by_step.csv)"`,
    /// `"derive_from_yield(A/Corporate, 90bps, f=2)"`. Audit traceability for the
    /// spot-rate-discount feature. `#[serde(default)]` keeps pre-feature
    /// manifests readable (empty string).
    #[serde(default)]
    pub discount_mode: String,
    /// Resolved earned-rate mode label from the bundle's `[earned_rate]`
    /// section, e.g. `"from_assets"`, `"flat(0.052)"`, or
    /// `"naer(start=portfolio → A +90bps @120mo, runoff 84mo)"`. Empty when the
    /// bundle has no `[earned_rate]` section. `#[serde(default)]` keeps
    /// pre-feature manifests readable.
    #[serde(default)]
    pub earned_rate_mode: String,
    /// For `outer_loop_bundle` only: how this bundle was selected
    /// (explicit override vs. best-estimate default vs. statutory
    /// fallback). Absent on `basis_bundles` entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outer_loop_source: Option<OuterLoopSource>,
}

/// Where a `ResolvedBundleRef` was loaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleSourceTag {
    /// Loaded from the production assumptions directory.
    Production,
    /// Loaded from the gitignored local-overrides directory.
    Local,
    /// Synthesized on the fly from a legacy multi-basis assumption
    /// file. Goes away when Step 6 of the rollout removes legacy
    /// support.
    LegacyAdapted,
}

impl ResolvedBundleRef {
    /// Attach an outer-loop source tag, returning `self` for chaining.
    pub fn with_outer_loop_source(mut self, source: OuterLoopSource) -> Self {
        self.outer_loop_source = Some(source);
        self
    }
}

/// One breach entry — a category whose diagnostic-count rate
/// exceeded its configured threshold at run completion.
///
/// `rate` is `count / policy_months` so callers don't have to redo
/// the division. `policy_months` is `total_policies × projection_months`,
/// the same denominator the engine used when computing the rate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThresholdBreach {
    pub category: String,
    pub count: u64,
    pub policy_months: u64,
    pub rate: f64,
    pub threshold: f64,
}

// ============================================================================
// Manifest inputs (intermediate before merging with run results)
// ============================================================================

/// Intermediate holding the hashes and fingerprints computed from the data directory.
/// Merged with run results to produce the final `RunManifest`.
#[derive(Debug, Clone)]
pub struct ManifestInputs {
    /// Product file hashes: product_id -> SHA-256.
    pub product_hashes: BTreeMap<String, String>,
    /// Assumption-bundle file hashes: bundle_id -> SHA-256 (Step 6).
    pub assumption_hashes: BTreeMap<String, String>,
    /// Rate table file hashes: "subdir/file.csv" -> SHA-256.
    pub rate_table_hashes: BTreeMap<String, String>,
    /// Lineage fingerprints: "product_id:basis" -> composed fingerprint (Step 6).
    pub lineage_fingerprints: BTreeMap<String, String>,
}

/// Write a manifest as pretty JSON to `output_dir/runs/{run_id}.json`.
///
/// Creates the `runs/` subdirectory if it doesn't exist.
pub fn write_manifest(manifest: &RunManifest, output_dir: &Path) -> ActuarialResult<()> {
    let runs_dir = output_dir.join("runs");
    std::fs::create_dir_all(&runs_dir)?;

    let path = runs_dir.join(format!("{}.json", manifest.run_id));
    let json = serde_json::to_string_pretty(manifest)?;
    std::fs::write(&path, json)?;

    Ok(())
}

/// Write monthly block results as JSON to `output_dir/runs/{run_id}_monthly.json`.
pub fn write_monthly_results<T: Serialize>(
    run_id: &str,
    block_results: &T,
    output_dir: &Path,
) -> ActuarialResult<()> {
    let runs_dir = output_dir.join("runs");
    std::fs::create_dir_all(&runs_dir)?;

    let path = runs_dir.join(format!("{}_monthly.json", run_id));
    let json = serde_json::to_string_pretty(block_results)?;
    std::fs::write(&path, json)?;

    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_hash_directory_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        fs::write(dir.path().join("b.txt"), b"world").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/c.txt"), b"nested").unwrap();

        let hashes1 = hash_directory(dir.path()).unwrap();
        let hashes2 = hash_directory(dir.path()).unwrap();

        assert_eq!(hashes1, hashes2);
        assert_eq!(hashes1.len(), 3);
        assert!(hashes1.contains_key("a.txt"));
        assert!(hashes1.contains_key("b.txt"));
        assert!(hashes1.contains_key("sub/c.txt"));
    }

    #[test]
    fn test_hash_directory_uses_btreemap() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("z.txt"), b"last").unwrap();
        fs::write(dir.path().join("a.txt"), b"first").unwrap();

        let hashes = hash_directory(dir.path()).unwrap();
        let keys: Vec<&String> = hashes.keys().collect();
        assert_eq!(keys, vec!["a.txt", "z.txt"]);
    }

    #[test]
    fn test_hash_matches_git_compute_file_hash() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("test.txt");
        fs::write(&file_path, b"hello world").unwrap();

        let hashes = hash_directory(dir.path()).unwrap();
        let dir_hash = &hashes["test.txt"];

        let direct_hash = compute_file_hash(&file_path).unwrap();
        assert_eq!(dir_hash, &direct_hash);
    }

    #[test]
    fn test_write_manifest_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = RunManifest {
            run_id: "test-run-001".to_string(),
            run_name: Some("Test Run".to_string()),
            created_at: Utc::now(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            data_dir: "data/".to_string(),
            product_hashes: BTreeMap::new(),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 100,
            successful_policies: 98,
            failed_policies: 2,
            total_transactions: 500,
            blocks_processed: 10,
            elapsed_ms: 1234,
            captured_tables: None,
            engine_build: None,
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        };

        write_manifest(&manifest, dir.path()).unwrap();

        let path = dir.path().join("runs/test-run-001.json");
        assert!(path.exists());

        let content = fs::read_to_string(&path).unwrap();
        let loaded: RunManifest = serde_json::from_str(&content).unwrap();
        assert_eq!(loaded.run_id, "test-run-001");
        assert_eq!(loaded.total_policies, 100);
    }

    #[test]
    fn test_manifest_json_deterministic() {
        let manifest = RunManifest {
            run_id: "det-test".to_string(),
            run_name: None,
            created_at: DateTime::from_timestamp(1700000000, 0).unwrap(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            data_dir: "data/".to_string(),
            product_hashes: BTreeMap::from([
                ("z_product".to_string(), "hash_z".to_string()),
                ("a_product".to_string(), "hash_a".to_string()),
            ]),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 0,
            successful_policies: 0,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 0,
            elapsed_ms: 0,
            captured_tables: None,
            engine_build: None,
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        };

        let json1 = serde_json::to_string_pretty(&manifest).unwrap();
        let json2 = serde_json::to_string_pretty(&manifest).unwrap();
        assert_eq!(json1, json2);

        // BTreeMap guarantees "a_product" comes before "z_product"
        let a_pos = json1.find("a_product").unwrap();
        let z_pos = json1.find("z_product").unwrap();
        assert!(a_pos < z_pos);
    }

    #[test]
    fn manifest_omits_engine_build_field_when_none() {
        // Phase 4 of the build-info plan: the field is opt-in. Pre-Phase-4
        // manifests have engine_build = None, and the JSON must NOT carry
        // the field at all (skip_serializing_if). This is what lets old
        // manifests on disk round-trip through new readers without
        // becoming "missing build info" alarms; they just don't carry it.
        let manifest = RunManifest {
            run_id: "no-build".to_string(),
            run_name: None,
            created_at: DateTime::from_timestamp(1700000000, 0).unwrap(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            data_dir: "data/".to_string(),
            product_hashes: BTreeMap::new(),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 0,
            successful_policies: 0,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 0,
            elapsed_ms: 0,
            captured_tables: None,
            engine_build: None,
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        };
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(
            !json.contains("engine_build"),
            "engine_build = None should not appear in JSON; got: {}",
            json
        );

        // Reading old JSON (no engine_build field) must succeed and
        // produce engine_build = None.
        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert!(back.engine_build.is_none());
    }

    #[test]
    fn manifest_round_trips_engine_build_when_set() {
        // Pin that the field, when populated, makes it through the full
        // serialize → deserialize cycle. This is the audit-load-bearing
        // test for Phase 4 — a downstream reader (Go server, audit page)
        // must be able to recover the exact build provenance the engine
        // wrote.
        let bi = BuildInfo {
            version: "0.1.0".to_string(),
            git_sha: "abc123def".to_string(),
            git_short: "abc123de".to_string(),
            git_dirty: true,
            build_timestamp: "2026-04-26T03:00:00Z".to_string(),
            rustc_version: "rustc 1.94.0".to_string(),
            rustc_target: "aarch64-apple-darwin".to_string(),
            features: vec!["gpu".to_string()],
        };
        let manifest = RunManifest {
            run_id: "with-build".to_string(),
            run_name: None,
            created_at: DateTime::from_timestamp(1700000000, 0).unwrap(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            data_dir: "data/".to_string(),
            product_hashes: BTreeMap::new(),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 0,
            successful_policies: 0,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 0,
            elapsed_ms: 0,
            captured_tables: None,
            engine_build: Some(bi.clone()),
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        };
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("engine_build"));
        assert!(json.contains("abc123def"));
        assert!(json.contains(r#""git_dirty":true"#));

        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.engine_build, Some(bi));
    }

    /// stochastic-liability-duration REQ-308: the block's provenance is
    /// absent unless configured, and round-trips when it is.
    #[test]
    fn manifest_round_trips_stochastic_liability_duration() {
        let mut manifest = RunManifest {
            run_id: "reinvest".to_string(),
            run_name: None,
            created_at: DateTime::from_timestamp(1700000000, 0).unwrap(),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            data_dir: "data/".to_string(),
            product_hashes: BTreeMap::new(),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 0,
            successful_policies: 0,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 0,
            elapsed_ms: 0,
            captured_tables: None,
            engine_build: None,
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        };

        let json = serde_json::to_string(&manifest).unwrap();
        assert!(!json.contains("stochastic_liability_duration"));
        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert!(back.stochastic_liability_duration.is_none());

        manifest.stochastic_liability_duration =
            Some("tolerance_years=0.05; min_scenarios=10; max_scenarios=200; from_month=12".into());
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("stochastic_liability_duration"));
        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.stochastic_liability_duration,
            manifest.stochastic_liability_duration
        );
    }

    /// aggregate-gpvad-reserve REQ-305: absent unless an aggregate stochastic
    /// reserve ran; every field of every firing round-trips.
    #[test]
    fn manifest_round_trips_aggregate_stochastic_reserve() {
        let mut manifest = RunManifest {
            run_id: "gpvad".to_string(),
            run_name: None,
            created_at: DateTime::from_timestamp(1700000000, 0).unwrap(),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            data_dir: "data/".to_string(),
            product_hashes: BTreeMap::new(),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 0,
            successful_policies: 0,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 0,
            elapsed_ms: 0,
            captured_tables: None,
            engine_build: None,
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        };

        let json = serde_json::to_string(&manifest).unwrap();
        assert!(!json.contains("aggregate_stochastic_reserve"));
        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert!(back.aggregate_stochastic_reserve.is_empty());

        let firing = AggregateReserveProvenance {
            regulatory_basis: "vm20".into(),
            starting_asset_basis: "explicit".into(),
            starting_assets: 10_500_000.25,
            discount_path_source: "vm20_treasury_x1.05".into(),
            cash_flow_timing: "beginning_of_month".into(),
            cte_level: 0.7,
            num_scenarios: 200,
            allocation_basis: "account_value".into(),
            num_tiles: 1,
            accumulation_mode: crate::gpvad::AccumulationMode::GpuWorkgroupF32Neumaier,
            post_cte_adjustment: 0.0,
            earned_rate_source: Some("recipe_naer_config".into()),
            model_tier: crate::gpvad::ReserveModelTier::FullEngine,
        };
        manifest
            .aggregate_stochastic_reserve
            .insert("UL_BLOCK_m12_stoch".into(), firing.clone());
        let json = serde_json::to_string(&manifest).unwrap();
        for key in [
            "regulatory_basis",
            "starting_asset_basis",
            "starting_assets",
            "discount_path_source",
            "cash_flow_timing",
            "cte_level",
            "num_scenarios",
            "allocation_basis",
            "num_tiles",
            "accumulation_mode",
            "post_cte_adjustment",
            "earned_rate_source",
        ] {
            assert!(json.contains(key), "{key} missing from {json}");
        }
        assert!(
            !json.contains("fixed_point_scale"),
            "retired fixed_point_scale should not be emitted in new manifests: {json}"
        );
        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.aggregate_stochastic_reserve["UL_BLOCK_m12_stoch"],
            firing
        );
        assert_eq!(
            back.aggregate_stochastic_reserve,
            manifest.aggregate_stochastic_reserve
        );

        // E3 backward-compatibility: legacy manifests carrying `"num_banks"` and
        // `"fixed_point_scale"` must still deserialize cleanly.
        let legacy_json = json.replace(
            r#""num_tiles":1"#,
            r#""num_banks":4,"fixed_point_scale":100.0"#,
        );
        let legacy_back: RunManifest = serde_json::from_str(&legacy_json).unwrap();
        assert_eq!(
            legacy_back.aggregate_stochastic_reserve["UL_BLOCK_m12_stoch"].num_tiles,
            4
        );

        // E4 / E16: Pre-E4 manifests lacking `"accumulation_mode"` must
        // deserialize as `AccumulationMode::Unspecified`, never silently as
        // `ExactCpuF64`.
        let mut legacy_val: serde_json::Value = serde_json::from_str(&json).unwrap();
        legacy_val["aggregate_stochastic_reserve"]["UL_BLOCK_m12_stoch"]
            .as_object_mut()
            .unwrap()
            .remove("accumulation_mode");
        let legacy_back: RunManifest = serde_json::from_value(legacy_val).unwrap();
        assert_eq!(
            legacy_back.aggregate_stochastic_reserve["UL_BLOCK_m12_stoch"].accumulation_mode,
            crate::gpvad::AccumulationMode::Unspecified
        );
    }

    #[test]
    fn manifest_round_trips_reinvestment_modes() {
        // reinvest-config REQ-031: populated map survives the round trip;
        // empty map is omitted from JSON; pre-feature manifests (no key)
        // deserialize to an empty map.
        let mut manifest = RunManifest {
            run_id: "reinvest".to_string(),
            run_name: None,
            created_at: DateTime::from_timestamp(1700000000, 0).unwrap(),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            data_dir: "data/".to_string(),
            product_hashes: BTreeMap::new(),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 0,
            successful_policies: 0,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 0,
            elapsed_ms: 0,
            captured_tables: None,
            engine_build: None,
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        };

        // Empty map: key omitted (pre-feature readers see no change).
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(!json.contains("reinvestment_modes"));
        // Pre-feature JSON (no key) deserializes to an empty map.
        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert!(back.reinvestment_modes.is_empty());

        // Populated map round-trips.
        manifest.reinvestment_modes.insert(
            "ul_standard_F_NS_age45".to_string(),
            "months_of_outflow(3) → 20/40/30/10 @ 24/60/120/360mo, NAIC 2 Corporate, min $10000"
                .to_string(),
        );
        manifest.reinvestment_modes.insert(
            "gul_lifetime_M_NS_age60".to_string(),
            "legacy_threshold".to_string(),
        );
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("reinvestment_modes"));
        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.reinvestment_modes, manifest.reinvestment_modes);

        // phny_flags (reinvest-asset-classes R2, REQ-141): same contract —
        // empty omitted, pre-feature parse, populated round-trip.
        assert!(!json.contains("phny_flags"));
        assert!(back.phny_flags.is_empty());
        manifest.phny_flags.insert(
            "ul_standard_F_NS_age45/direct_lending@60mo".to_string(),
            "net_spread 3.4% > 3%".to_string(),
        );
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("phny_flags"));
        let back: RunManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.phny_flags, manifest.phny_flags);
    }
}

#[cfg(test)]
mod captured_tables_tests {
    use super::*;

    /// A run that captured nothing must be distinguishable afterwards from one
    /// that had nothing to capture. Before this field they looked identical.
    #[test]
    fn absent_and_empty_mean_different_things() {
        let no_block: Option<Vec<String>> = None;
        let block_all_off: Option<Vec<String>> = Some(vec![]);
        assert_ne!(
            no_block, block_all_off,
            "None = no tracestore config at all; Some([]) = configured and every \
             table switched off. Both capture nothing; only one was asked to."
        );
    }

    /// A complete manifest, so fixtures come from the struct rather than from
    /// hand-written JSON that goes stale when a required field is added.
    fn sample_manifest() -> RunManifest {
        RunManifest {
            run_id: "r1".to_string(),
            run_name: None,
            created_at: Utc::now(),
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            data_dir: "data".to_string(),
            product_hashes: BTreeMap::new(),
            assumption_hashes: BTreeMap::new(),
            rate_table_hashes: BTreeMap::new(),
            lineage_fingerprints: BTreeMap::new(),
            account_mapping_hash: None,
            status: "completed".to_string(),
            total_policies: 1,
            successful_policies: 1,
            failed_policies: 0,
            total_transactions: 0,
            blocks_processed: 1,
            elapsed_ms: 1,
            captured_tables: None,
            engine_build: None,
            threshold_breaches: Vec::new(),
            solved_endowment_premiums: BTreeMap::new(),
            outer_loop_bundle: BTreeMap::new(),
            basis_bundles: BTreeMap::new(),
            reinvestment_modes: BTreeMap::new(),
            phny_flags: BTreeMap::new(),
            scenario_based_reserves: BTreeMap::new(),
            remote_workers: None,
            stochastic_liability_duration: None,
            aggregate_stochastic_reserve: BTreeMap::new(),
            gpu_dispatch: None,
            gpu_routing: None,
            cte_aggregation_grouping: None,
            reconciliation_mode: None,
            family_reconciliation_modes: BTreeMap::new(),
            va_greeks: None,
            ul_greeks: None,
            krd_method: None,
            degradation_counts: BTreeMap::new(),
            krd_optimization: BTreeMap::new(),
            dynamic_hedging: None,
            reinsurance: None,
            result_quality: None,
            publication_status: None,
            diagnostic_rollup: None,
            policy_coverage: None,
            scenario_coverage: None,
            control_report: None,
            research_exception: None,
            completeness_disclosure: None,
            assumption_dispositions: None,
            resolved_valuation_rules: BTreeMap::new(),
            valuation_verification: None,
            numerical_policy: None,
            numerical_verification: None,
            population_verification: None,
            reference_verification: None,
            execution_equivalence: None,
            contract_value_verification: None,
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            accounting_verification: None,
            property_verification: None,
            metamorphic_verification: None,
            replay_provenance: None,
            replay_verification: None,
            run_comparison: None,
            reserve_movement_bridge: None,
            assurance_summary: None,
            operations_governance: None,
            decrement_mode: None,
        }
    }

    /// Old manifests deserialize unchanged — the field is optional and skipped
    /// when absent, so nothing written before this exists becomes unreadable.
    ///
    /// Built by round-tripping a real manifest and deleting the key, rather
    /// than hand-writing JSON, so the fixture cannot drift from the struct.
    #[test]
    fn manifest_without_reconciliation_mode_deserializes() {
        let mut json = serde_json::to_value(sample_manifest()).expect("serializes");
        let obj = json.as_object_mut().unwrap();
        obj.remove("reconciliation_mode");
        obj.remove("family_reconciliation_modes");
        let m: RunManifest = serde_json::from_value(json).expect("legacy manifest loads");
        assert!(m.reconciliation_mode.is_none());
        assert!(m.family_reconciliation_modes.is_empty());
    }

    #[test]
    fn pre_existing_manifests_still_deserialize() {
        let mut json = serde_json::to_value(sample_manifest()).expect("serializes");
        json.as_object_mut().unwrap().remove("captured_tables");
        let m: RunManifest = serde_json::from_value(json).expect("old manifest loads");
        assert!(m.captured_tables.is_none());
    }

    /// And the table list survives a round trip.
    #[test]
    fn captured_tables_round_trip() {
        let mut manifest = sample_manifest();
        manifest.captured_tables = Some(vec![
            "policy_monthly_period".to_string(),
            "block_liability_monthly".to_string(),
        ]);
        let json = serde_json::to_value(&manifest).expect("serializes");
        let back: RunManifest = serde_json::from_value(json).expect("loads");
        assert_eq!(back.captured_tables, manifest.captured_tables);
    }

    /// A run with no tracestore block at all omits the key entirely, which is
    /// itself the answer: it captured nothing.
    #[test]
    fn no_tracestore_omits_the_key() {
        let json = serde_json::to_value(sample_manifest()).expect("serializes");
        assert!(
            !json.as_object().unwrap().contains_key("captured_tables"),
            "None must be skipped, not written as null"
        );
    }

    #[test]
    fn gpu_dispatch_provenance_round_trips_and_omits_when_none() {
        let plain = serde_json::to_value(sample_manifest()).expect("serializes");
        assert!(
            !plain.as_object().unwrap().contains_key("gpu_dispatch"),
            "None gpu_dispatch must be omitted"
        );

        let mut manifest = sample_manifest();
        manifest.gpu_dispatch = Some(GpuDispatchProvenance {
            requested: true,
            attached: true,
            backend: Some("Metal".to_string()),
            device: Some("Apple M4 Pro".to_string()),
            full_mechanics_horizon_months: Some(36),
            enabled_backends: Some(vec![
                "vulkan".to_string(),
                "metal".to_string(),
                "dx12".to_string(),
                "webgpu".to_string(),
            ]),
            wgpu_backend_override: Some("metal".to_string()),
        });
        let json = serde_json::to_value(&manifest).expect("serializes");
        let back: RunManifest = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back.gpu_dispatch, manifest.gpu_dispatch);

        // Explicitly empty enabled_backends serializes as `[]` (distinct from None/legacy).
        let empty_sel = GpuDispatchProvenance {
            requested: true,
            attached: false,
            backend: None,
            device: None,
            full_mechanics_horizon_months: None,
            enabled_backends: Some(Vec::new()),
            wgpu_backend_override: Some("bogus".to_string()),
        };
        let empty_json = serde_json::to_value(&empty_sel).expect("serializes");
        let empty_obj = empty_json.as_object().unwrap();
        assert_eq!(
            empty_obj.get("enabled_backends"),
            Some(&serde_json::json!([]))
        );
        assert_eq!(
            empty_obj.get("wgpu_backend_override"),
            Some(&serde_json::json!("bogus"))
        );
        let empty_back: GpuDispatchProvenance =
            serde_json::from_value(empty_json).expect("deserializes");
        assert_eq!(empty_back, empty_sel);

        // Unavailable selection omits both keys.
        let unavail = GpuDispatchProvenance {
            requested: true,
            attached: false,
            backend: None,
            device: None,
            full_mechanics_horizon_months: None,
            enabled_backends: None,
            wgpu_backend_override: None,
        };
        let unavail_json = serde_json::to_value(&unavail).expect("serializes");
        let unavail_obj = unavail_json.as_object().unwrap();
        assert!(!unavail_obj.contains_key("enabled_backends"));
        assert!(!unavail_obj.contains_key("wgpu_backend_override"));

        // Legacy JSON lacking the new fields still deserializes cleanly with None.
        let legacy: GpuDispatchProvenance = serde_json::from_value(serde_json::json!({
            "requested": true,
            "attached": true,
            "backend": "vulkan",
            "device": "RTX 4090",
            "full_mechanics_horizon_months": 36
        }))
        .expect("legacy deserializes");
        assert_eq!(legacy.enabled_backends, None);
        assert_eq!(legacy.wgpu_backend_override, None);
    }

    #[test]
    fn degradation_counts_round_trips_and_omits_when_empty() {
        let plain = serde_json::to_value(sample_manifest()).expect("serializes");
        assert!(
            !plain
                .as_object()
                .unwrap()
                .contains_key("degradation_counts"),
            "empty degradation_counts must be omitted"
        );

        let mut manifest = sample_manifest();
        manifest
            .degradation_counts
            .insert("ReserveCalculationFailed".to_string(), 3);
        manifest
            .degradation_counts
            .insert("ProjectionTruncated".to_string(), 1);
        let json = serde_json::to_value(&manifest).expect("serializes");
        let back: RunManifest = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back.degradation_counts, manifest.degradation_counts);
    }

    #[test]
    fn result_quality_and_controls_round_trip_and_preserve_legacy_manifests() {
        use crate::common::controls::{
            CategoryDiagnosticSummary, ControlCatalog, ControlCheckInput, ControlOutcome,
            DiagnosticRollup, DistributionCompletenessDisclosure, EvidenceBag, IdCoverageLedger,
            PolicyCoverageSummary, PublicationStatus, ResearchExceptionConfig, ResultQuality,
            derive_publication_status,
        };

        // 1. Unset fields are omitted so pre-Spec-2A manifests stay byte-clean
        //    and deserialize with `None`.
        let plain = serde_json::to_value(sample_manifest()).expect("serializes");
        let obj = plain.as_object().unwrap();
        for key in [
            "result_quality",
            "publication_status",
            "diagnostic_rollup",
            "policy_coverage",
            "scenario_coverage",
            "control_report",
            "research_exception",
            "completeness_disclosure",
            "assumption_dispositions",
            "resolved_valuation_rules",
            "valuation_verification",
            "numerical_policy",
            "numerical_verification",
            "population_verification",
            "reference_verification",
            "execution_equivalence",
            "contract_value_verification",
            "reinsurance_verification",
            "reserve_coverage_verification",
            "asset_verification",
            "accounting_verification",
            "property_verification",
            "metamorphic_verification",
            "replay_provenance",
            "replay_verification",
            "run_comparison",
            "reserve_movement_bridge",
            "assurance_summary",
            "operations_governance",
            "decrement_mode",
        ] {
            assert!(!obj.contains_key(key), "None {key} must be omitted");
        }
        let legacy_back: RunManifest = serde_json::from_value(plain).expect("deserializes");
        assert!(legacy_back.result_quality.is_none());
        assert!(legacy_back.publication_status.is_none());
        assert!(legacy_back.control_report.is_none());

        // 2. Populated failing/research manifest round-trips every assurance field cleanly.
        let catalog = ControlCatalog::current();
        let mut evidence = EvidenceBag::new();
        for key in [
            "run_config_validated",
            "scenario_coverage_ledger",
            "policy_coverage_ledger",
            "diagnostic_rollup",
            "threshold_evaluation",
            "scenario_completeness_gate",
            "control_inventory_frozen",
            "assumption_disposition_ledger",
            "assumption_table_coverage_audit",
            "assumption_runtime_reconciliation",
            "assumption_preflight_gate",
            "valuation_rule_resolution_ledger",
            "valuation_methodology_and_constraint_audit",
            "valuation_equivalence_and_tail_audit",
            "numerical_policy_frozen",
            "numerical_comparison_evidence",
            "numerical_bias_audit",
            "population_reconciliation",
            "reference_portfolio_verification",
            "execution_equivalence_verification",
            "contract_value_reconciliation",
            "reinsurance_reconciliation",
            "reserve_coverage_verification",
            "asset_reconciliation",
            "accounting_reconciliation",
            "property_invariants_verification",
            "metamorphic_validation",
            "replay_bundle_provenance",
            "replay_verification",
            "run_comparison",
            "reserve_movement_bridge",
            "assurance_evidence_summary",
            "operations_governance_report",
        ] {
            evidence.insert(key);
        }
        let mut inputs: BTreeMap<String, ControlCheckInput> = catalog
            .controls
            .iter()
            .map(|d| {
                (
                    d.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        for cid in ["REI-01", "REI-02", "REI-03"] {
            inputs.insert(
                cid.into(),
                ControlCheckInput::Exclude {
                    reason: "reinsurance_config not enabled".into(),
                },
            );
        }
        inputs.insert(
            "QLT-02".into(),
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "2 reserve errors across 1 policy-scenario pair".into(),
            }),
        );
        inputs.insert(
            "QLT-03".into(),
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "scenario 17 excluded from research tail".into(),
            }),
        );
        let report = catalog.evaluate(&inputs, &evidence);
        let exc = ResearchExceptionConfig {
            actor: "actuary@carrier.example".to_string(),
            reason: "Stress sensitivity study".to_string(),
            scope: "QLT-02,QLT-03".to_string(),
            approved_at: DateTime::from_timestamp(1_765_555_200, 0).unwrap(),
            allow_incomplete_distributions: true,
            allow_unsupported_assumptions: false,
            allow_relaxed_numerical_policy: false,
        };
        let quality = ResultQuality::Incomplete;
        let pub_status = derive_publication_status(quality, &report, Some(&exc));
        assert_eq!(pub_status, PublicationStatus::ResearchOnly);

        let mut pol_ledger = IdCoverageLedger::freeze(["POL_1".to_string()]).unwrap();
        pol_ledger.record_completed("POL_1".to_string());
        let mut scen_ledger = IdCoverageLedger::freeze([0_u32, 17]).unwrap();
        scen_ledger.record_completed(0);
        scen_ledger.record_completed(17);

        let mut manifest = sample_manifest();
        manifest.result_quality = Some(quality);
        manifest.publication_status = Some(pub_status);
        manifest.diagnostic_rollup = Some(DiagnosticRollup {
            info_count: 0,
            warning_count: 0,
            error_count: 2,
            critical_count: 0,
            categories: BTreeMap::from([(
                "ReserveCalculationFailed".to_string(),
                CategoryDiagnosticSummary {
                    warning_count: 0,
                    error_count: 2,
                    critical_count: 0,
                    affected_blocks: vec!["BLK_UL".to_string()],
                    affected_policy_scenario_pairs: 1,
                    first_example: Some("basis 'statutory' failed at month 12".to_string()),
                },
            )]),
        });
        manifest.policy_coverage = Some(PolicyCoverageSummary {
            run: pol_ledger.finalize(),
            by_block: BTreeMap::new(),
        });
        manifest.scenario_coverage = Some(scen_ledger.finalize());
        manifest.control_report = Some(report);
        let policy = crate::common::NumericalPolicy::default_policy();
        let pop_report =
            crate::common::reconcile_population(&[], &[], &policy).expect("empty pop report");
        manifest.numerical_policy = Some(policy);
        manifest.population_verification = Some(pop_report);
        manifest.reference_verification =
            Some(crate::common::ReferencePortfolioVerificationReport {
                portfolio_version: "v1".into(),
                manifest_hash: "0".repeat(64),
                numerical_policy_hash: "0".repeat(64),
                cases_total: 0,
                cases_evaluated: 0,
                cases_passed: 0,
                cases_failed: 0,
                revision_verified: None,
                coverage_matrix: crate::common::build_coverage_matrix(&[]),
                cohort_bias: crate::common::evaluate_cohort_bias(
                    crate::common::REFERENCE_COHORT_ID,
                    &[],
                    None,
                ),
                case_results: Vec::new(),
                integrity_errors: Vec::new(),
                ref01_passed: true,
                ref02_passed: true,
                ref03_passed: true,
            });
        manifest.execution_equivalence = Some(crate::common::ExecutionEquivalenceReport {
            numerical_policy_hash: "0".repeat(64),
            routes: Vec::new(),
            comparisons: Vec::new(),
            cohort_bias: crate::common::evaluate_cohort_bias(
                crate::common::EQUIVALENCE_COHORT_ID,
                &[],
                None,
            ),
            coverage_gaps: Vec::new(),
            first_divergence: None,
            integrity_errors: Vec::new(),
            eqv01_passed: true,
            eqv02_passed: true,
            eqv03_passed: true,
        });
        manifest.contract_value_verification = Some(
            crate::common::reconcile_contract_values(
                &[],
                &[],
                manifest
                    .numerical_policy
                    .as_ref()
                    .expect("numerical_policy set"),
            )
            .unwrap(),
        );
        manifest.reinsurance_verification = Some(
            crate::common::reconcile_reinsurance(
                &[],
                &[],
                &[],
                manifest
                    .numerical_policy
                    .as_ref()
                    .expect("numerical_policy set"),
            )
            .unwrap(),
        );
        manifest.reserve_coverage_verification = Some(
            crate::common::reconcile_reserve_coverage(
                &[],
                &[],
                &[],
                &[],
                manifest
                    .numerical_policy
                    .as_ref()
                    .expect("numerical_policy set"),
            )
            .unwrap(),
        );
        manifest.asset_verification = Some(
            crate::common::reconcile_assets(
                &[],
                &[],
                &[],
                manifest
                    .numerical_policy
                    .as_ref()
                    .expect("numerical_policy set"),
            )
            .unwrap(),
        );
        manifest.accounting_verification = Some(crate::common::reconcile_accounting(
            &crate::common::AccountingReconciliationInput {
                minor_unit_scale: 2,
                suspense_account_codes: vec!["00110190".into()],
                expected_events: vec![],
                journal_groups: vec![],
                roll_forwards: vec![],
                presentation_rules: vec![],
                working_store_state: crate::common::ExternalBridgeState::Unavailable,
                working_store_reason: None,
                working_store_rows: vec![],
                permanent_rollup_state: crate::common::ExternalBridgeState::Unavailable,
                permanent_rollup_reason: None,
                permanent_rollup_rows: vec![],
                require_working_store: false,
                require_permanent_rollup: false,
                statement_lines: vec![],
            },
            manifest
                .numerical_policy
                .as_ref()
                .expect("numerical_policy set"),
        ));
        let prop_stats: Vec<_> = crate::common::PropertyFamily::ALL
            .iter()
            .map(|f| crate::common::FamilyExecutionStats {
                family: *f,
                attempted_cases: 1,
                executed_cases: 1,
                discarded_cases: 0,
                discard_reasons: BTreeMap::new(),
                invalid_inputs_tested: 1,
                invalid_inputs_rejected: 1,
                regressions_executed: 0,
                regressions_passed: 0,
                rules_evaluated: 1,
                vacuous: false,
            })
            .collect();
        manifest.property_verification = Some(crate::common::build_property_verification_report(
            42,
            manifest
                .numerical_policy
                .as_ref()
                .expect("numerical_policy set")
                .policy_hash
                .clone(),
            1,
            prop_stats,
            vec![],
        ));
        manifest.metamorphic_verification = Some(
            crate::common::evaluate_metamorphic_observations(
                42,
                &[],
                manifest
                    .numerical_policy
                    .as_ref()
                    .expect("numerical_policy set"),
            )
            .expect("metamorphic report"),
        );
        let rep_bundle = crate::common::replay::sample_bundle_for_test(
            &manifest.run_id,
            manifest
                .numerical_policy
                .clone()
                .expect("numerical_policy set"),
        );
        manifest.replay_provenance = Some(rep_bundle.to_provenance("runs/r1.replay/bundle.json"));
        manifest.replay_verification = Some(crate::common::evaluate_bundle_integrity(
            &rep_bundle,
            &BTreeMap::new(),
        ));
        manifest.research_exception = Some(exc.clone());
        manifest.completeness_disclosure = Some(DistributionCompletenessDisclosure {
            original_result_quality: ResultQuality::Incomplete,
            expected_scenarios: 2,
            included_scenarios: 1,
            omitted_scenario_ids: vec![17],
            effective_uniform_weight: 1.0,
            research_exception: exc,
        });

        let json = serde_json::to_value(&manifest).expect("serializes");
        assert_eq!(json["result_quality"].as_str(), Some("incomplete"));
        assert_eq!(json["publication_status"].as_str(), Some("research_only"));
        let back: RunManifest = serde_json::from_value(json).expect("round-trips");
        assert_eq!(back.result_quality, manifest.result_quality);
        assert_eq!(back.publication_status, manifest.publication_status);
        assert_eq!(back.diagnostic_rollup, manifest.diagnostic_rollup);
        assert_eq!(back.policy_coverage, manifest.policy_coverage);
        assert_eq!(back.scenario_coverage, manifest.scenario_coverage);
        assert_eq!(back.control_report, manifest.control_report);
        assert_eq!(back.numerical_policy, manifest.numerical_policy);
        assert_eq!(
            back.population_verification,
            manifest.population_verification
        );
        assert_eq!(back.reference_verification, manifest.reference_verification);
        assert_eq!(back.execution_equivalence, manifest.execution_equivalence);
        assert_eq!(
            back.contract_value_verification,
            manifest.contract_value_verification
        );
        assert_eq!(
            back.reinsurance_verification,
            manifest.reinsurance_verification
        );
        assert_eq!(
            back.reserve_coverage_verification,
            manifest.reserve_coverage_verification
        );
        assert_eq!(back.asset_verification, manifest.asset_verification);
        assert_eq!(
            back.accounting_verification,
            manifest.accounting_verification
        );
        assert_eq!(back.property_verification, manifest.property_verification);
        assert_eq!(
            back.metamorphic_verification,
            manifest.metamorphic_verification
        );
        assert_eq!(back.replay_provenance, manifest.replay_provenance);
        assert_eq!(back.replay_verification, manifest.replay_verification);
        assert_eq!(back.research_exception, manifest.research_exception);
        assert_eq!(
            back.completeness_disclosure,
            manifest.completeness_disclosure
        );
    }

    #[test]
    fn gpu_routing_report_round_trips_merges_and_reads_legacy_manifest() {
        use GpuRoutingBucket as B;
        let (mut a, mut b) = (GpuRoutingReport::default(), GpuRoutingReport::default());
        let (ul_k, va_k, ri_k) = ("ul_standard", "variable_annuity", "rila");
        a.record("st", ul_k, B::Dispatched("local".into()));
        a.record("st", ul_k, B::Refused("horizon_full_engine".into()));
        a.record("va", va_k, B::CpuMirror);
        b.record("st", ul_k, B::Dispatched("local".into()));
        b.record("st", ul_k, B::Dispatched("hybrid".into()));
        b.record(
            "ri",
            ri_k,
            B::Refused("ineligible_mechanic:commissions".into()),
        );
        a.merge(&b);
        let ul = &a.bases["st"][ul_k];
        assert_eq!(a.total_units(), 6);
        assert_eq!((ul.cpu_mirror, ul.total_units()), (0, 4));
        assert_eq!(ul.dispatched.get("local"), Some(&2));
        assert_eq!(ul.dispatched.get("hybrid"), Some(&1));
        assert_eq!(ul.refused.get("horizon_full_engine"), Some(&1));
        assert_eq!(a.bases["va"][va_k].cpu_mirror, 1);
        let ri_c = a.bases["ri"][ri_k]
            .refused
            .get("ineligible_mechanic:commissions");
        assert_eq!(ri_c, Some(&1));
        let v = serde_json::to_value(&a).unwrap();
        let rt: GpuRoutingReport = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(rt, a);
        let va_v = &v["bases"]["va"][va_k];
        assert!(va_v.get("dispatched").is_none() && va_v.get("refused").is_none());
        assert!(v["bases"]["ri"][ri_k].get("cpu_mirror").is_none());
        let d = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut mf = RunManifest::new_completed("run-legacy".into(), d, "data".into());
        let leg = serde_json::to_string(&mf).unwrap();
        assert!(!leg.contains("gpu_routing"));
        let back_leg: RunManifest = serde_json::from_str(&leg).unwrap();
        assert!(back_leg.gpu_routing.is_none());
        mf.gpu_routing = Some(GpuRoutingReport::default());
        let ev = serde_json::to_value(&mf).unwrap();
        assert_eq!(ev["gpu_routing"], serde_json::json!({"bases": {}}));
        let back: RunManifest = serde_json::from_value(ev).unwrap();
        assert_eq!(back.gpu_routing, mf.gpu_routing);
    }
}
