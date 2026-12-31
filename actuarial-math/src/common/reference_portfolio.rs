//! Independent Reference Portfolio Framework (`spec/reference-portfolio/`, `#644`).
//!
//! Loads, tamper-checks (SHA-256), revision-audits (`v1 -> v2`), and evaluates
//! MIT clean-room synthetic reference cases against `#642` [`NumericalPolicy`]
//! without ever invoking production calculation functions to generate expected values.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::manifest::sha256_hex;
use super::numerical::{
    CohortBiasSummary, DeterministicPointOutcome, DeterministicRule, NumericalPolicy,
    compare_deterministic_value, evaluate_cohort_bias,
};

/// Required `EvidenceBag` key for `REF-01..03`.
pub const REFERENCE_EVIDENCE_KEY: &str = "reference_portfolio_verification";
/// Cohort identifier passed to [`evaluate_cohort_bias`] over reference finals.
pub const REFERENCE_COHORT_ID: &str = "reference_portfolio_finals";

/// Required calculation classes covered incrementally by `#644` (`REF-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceCalculationClass {
    TermProspectiveReserve,
    WholeLifeCommutation,
    SequentialUlValues,
    AnnuityGuarantees,
    ReinsuranceTreaty,
    DiscountedBondCashFlows,
    DurationByRepricing,
    FiniteDifferenceGreeks,
    StochasticAggregation,
}

impl ReferenceCalculationClass {
    pub const ALL: [Self; 9] = [
        Self::TermProspectiveReserve,
        Self::WholeLifeCommutation,
        Self::SequentialUlValues,
        Self::AnnuityGuarantees,
        Self::ReinsuranceTreaty,
        Self::DiscountedBondCashFlows,
        Self::DurationByRepricing,
        Self::FiniteDifferenceGreeks,
        Self::StochasticAggregation,
    ];
}

/// Complexity / stress regime required per class (`REF-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceCaseRegime {
    Ordinary,
    Boundary,
    Adverse,
}

impl ReferenceCaseRegime {
    pub const ALL: [Self; 3] = [Self::Ordinary, Self::Boundary, Self::Adverse];
}

/// Independent derivation method (`REF-01`: never a production calculation path).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceProvenanceKind {
    ClosedFormAnalytical,
    CommutationHandDerivation,
    IndependentSpreadsheetFormula,
    CleanRoomQuadrature,
    CleanRoomMonteCarlo,
}

/// Single expected intermediate or final checkpoint inside a [`ReferenceCase`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedCheckpoint {
    pub id: String,
    pub label: String,
    pub metric_id: String,
    pub expected: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_abs_tol_override: Option<f64>,
}

/// Self-contained MIT-licensed reference case (`<version>/<class>/<case_id>.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReferenceCase {
    pub case_id: String,
    pub version: String,
    pub class: ReferenceCalculationClass,
    pub regime: ReferenceCaseRegime,
    pub title: String,
    pub license: String,
    pub provenance: ReferenceProvenanceKind,
    pub reviewer: String,
    pub reviewed_at: NaiveDate,
    pub effective_date: NaiveDate,
    pub derivation_notes: String,
    pub inputs: serde_json::Value,
    #[serde(default)]
    pub expected_intermediates: Vec<ExpectedCheckpoint>,
    pub expected_finals: Vec<ExpectedCheckpoint>,
}

/// Pinned case entry in [`ReferenceVersionManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseManifestEntry {
    pub case_id: String,
    pub relative_path: String,
    pub sha256: String,
}

/// Explicit checkpoint delta recorded when an approved methodology revision creates a new version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevisionCaseDelta {
    pub case_id: String,
    pub checkpoint_id: String,
    pub prior_value: f64,
    pub new_value: f64,
    pub change_reason: String,
}

/// Mandatory methodology-revision governance block linking version `v(k)` back to `v(k-1)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReferenceRevisionRecord {
    pub previous_version: String,
    pub rationale: String,
    pub reviewer: String,
    pub approved_at: NaiveDate,
    pub unchanged_case_count: usize,
    #[serde(default)]
    pub changed_cases: Vec<RevisionCaseDelta>,
}

/// Immutable portfolio version manifest (`<version>/manifest.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReferenceVersionManifest {
    pub version: String,
    pub license: String,
    pub reviewer: String,
    pub approved_at: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<ReferenceRevisionRecord>,
    pub cases: Vec<CaseManifestEntry>,
}

/// Observed execution outputs supplied to [`evaluate_reference_portfolio`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservedCaseOutput {
    pub case_id: String,
    #[serde(default)]
    pub intermediates: BTreeMap<String, f64>,
    #[serde(default)]
    pub finals: BTreeMap<String, f64>,
}

/// Per-checkpoint evaluation result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointComparisonResult {
    pub checkpoint_id: String,
    pub is_final: bool,
    pub metric_id: String,
    pub expected: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abs_diff: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_tol: Option<f64>,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

/// Per-case verification outcome (`REF-02`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReferenceCaseResult {
    pub case_id: String,
    pub class: ReferenceCalculationClass,
    pub regime: ReferenceCaseRegime,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoints: Vec<CheckpointComparisonResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_reasons: Vec<String>,
}

/// Published gap entry across the 27-cell `(class, regime)` coverage matrix (`REF-02`, `REF-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageGap {
    pub class: ReferenceCalculationClass,
    pub regime: ReferenceCaseRegime,
    pub current_count: usize,
    pub status: String,
}

/// Explicit 27-cell `(class, regime)` portfolio coverage audit (`REF-02`, `REF-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceCoverageMatrix {
    pub total_cells: usize,
    pub covered_cells: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub counts_by_class: BTreeMap<ReferenceCalculationClass, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage_gaps: Vec<CoverageGap>,
}

/// Structured reference-portfolio verification artifact stored on [`super::manifest::RunManifest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReferencePortfolioVerificationReport {
    pub portfolio_version: String,
    pub manifest_hash: String,
    pub numerical_policy_hash: String,
    pub cases_total: usize,
    pub cases_evaluated: usize,
    pub cases_passed: usize,
    pub cases_failed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_verified: Option<bool>,
    pub coverage_matrix: ReferenceCoverageMatrix,
    pub cohort_bias: CohortBiasSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub case_results: Vec<ReferenceCaseResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub integrity_errors: Vec<String>,
    pub ref01_passed: bool,
    pub ref02_passed: bool,
    pub ref03_passed: bool,
}

impl ReferencePortfolioVerificationReport {
    #[inline]
    pub fn all_passed(&self) -> bool {
        self.ref01_passed && self.ref02_passed && self.ref03_passed
    }
}

fn is_safe_relative_path(rel: &str) -> bool {
    let p = Path::new(rel);
    !rel.trim().is_empty()
        && !p.is_absolute()
        && p.components().all(|c| matches!(c, Component::Normal(_)))
}

fn validate_checkpoint_list(
    case_id: &str,
    list: &[ExpectedCheckpoint],
    seen: &mut BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    for cp in list {
        if cp.id.trim().is_empty() || cp.label.trim().is_empty() || cp.metric_id.trim().is_empty() {
            errors.push(format!(
                "case '{case_id}': checkpoint has empty id/label/metric_id"
            ));
        }
        if !seen.insert(cp.id.clone()) {
            errors.push(format!(
                "case '{case_id}': duplicate checkpoint id '{}'",
                cp.id
            ));
        }
        if !cp.expected.is_finite() {
            errors.push(format!(
                "case '{case_id}' checkpoint '{}': non-finite expected value",
                cp.id
            ));
        }
        if let Some(ov) = cp.max_abs_tol_override
            && (!ov.is_finite() || ov <= 0.0)
        {
            errors.push(format!(
                "case '{case_id}' checkpoint '{}': invalid max_abs_tol_override ({ov})",
                cp.id
            ));
        }
    }
}

fn validate_case_metadata(case: &ReferenceCase, expected_version: &str, errors: &mut Vec<String>) {
    if case.version.trim() != expected_version {
        errors.push(format!(
            "case '{}' version '{}' mismatches manifest '{}'",
            case.case_id, case.version, expected_version
        ));
    }
    if case.license.trim() != "MIT" {
        errors.push(format!(
            "case '{}' license must be 'MIT', found '{}'",
            case.case_id, case.license
        ));
    }
    if case.reviewer.trim().is_empty() || case.title.trim().is_empty() {
        errors.push(format!("case '{}' missing reviewer or title", case.case_id));
    }
    if case.derivation_notes.trim().is_empty() {
        errors.push(format!(
            "case '{}' missing step-by-step derivation_notes",
            case.case_id
        ));
    }
    if case.expected_finals.is_empty() {
        errors.push(format!(
            "case '{}' must declare at least one expected_finals checkpoint",
            case.case_id
        ));
    }
    let mut seen = BTreeSet::new();
    validate_checkpoint_list(
        &case.case_id,
        &case.expected_intermediates,
        &mut seen,
        errors,
    );
    validate_checkpoint_list(&case.case_id, &case.expected_finals, &mut seen, errors);
}

/// Load a versioned portfolio from disk and verify SHA-256 digests, MIT license,
/// and independent derivation governance (`REF-01`, `REQ-101`, `REQ-102`).
pub fn load_and_validate_portfolio(
    version_dir: &Path,
) -> Result<(ReferenceVersionManifest, Vec<ReferenceCase>, String), Vec<String>> {
    let manifest_path = version_dir.join("manifest.toml");
    let manifest_bytes = std::fs::read(&manifest_path)
        .map_err(|e| vec![format!("failed reading {}: {e}", manifest_path.display())])?;
    let manifest_hash = sha256_hex(&manifest_bytes);
    let manifest_str = std::str::from_utf8(&manifest_bytes)
        .map_err(|e| vec![format!("non-UTF8 {}: {e}", manifest_path.display())])?;
    let manifest: ReferenceVersionManifest = toml::from_str(manifest_str)
        .map_err(|e| vec![format!("invalid {}: {e}", manifest_path.display())])?;

    let mut errors = Vec::new();
    if manifest.version.trim().is_empty() || manifest.reviewer.trim().is_empty() {
        errors.push("manifest.toml requires non-empty version and reviewer".to_string());
    }
    if manifest.license.trim() != "MIT" {
        errors.push(format!(
            "manifest license must be 'MIT', found '{}'",
            manifest.license
        ));
    }
    if manifest.cases.is_empty() {
        errors.push("manifest.toml must declare at least one reference case".to_string());
    }

    let mut seen_ids = BTreeSet::new();
    let mut seen_paths = BTreeSet::new();
    let mut cases = Vec::with_capacity(manifest.cases.len());

    for entry in &manifest.cases {
        if !seen_ids.insert(entry.case_id.clone()) {
            errors.push(format!(
                "duplicate case_id '{}' in manifest.toml",
                entry.case_id
            ));
        }
        if !seen_paths.insert(entry.relative_path.clone()) {
            errors.push(format!(
                "duplicate relative_path '{}' in manifest.toml",
                entry.relative_path
            ));
        }
        if !is_safe_relative_path(&entry.relative_path) {
            errors.push(format!(
                "unsafe case path '{}' in manifest.toml",
                entry.relative_path
            ));
            continue;
        }
        let full_path = version_dir.join(&entry.relative_path);
        let Ok(bytes) = std::fs::read(&full_path) else {
            errors.push(format!("missing case file {}", full_path.display()));
            continue;
        };
        let actual_hash = sha256_hex(&bytes);
        if actual_hash != entry.sha256 {
            errors.push(format!(
                "SHA-256 mismatch on '{}' ({}): expected {}, got {actual_hash}",
                entry.case_id, entry.relative_path, entry.sha256
            ));
        }
        let Ok(case_str) = std::str::from_utf8(&bytes) else {
            errors.push(format!("non-UTF8 case file {}", full_path.display()));
            continue;
        };
        match toml::from_str::<ReferenceCase>(case_str) {
            Ok(case) => {
                if case.case_id != entry.case_id {
                    errors.push(format!(
                        "case file '{}' declares case_id '{}' != manifest '{}'",
                        entry.relative_path, case.case_id, entry.case_id
                    ));
                }
                validate_case_metadata(&case, &manifest.version, &mut errors);
                cases.push(case);
            }
            Err(e) => errors.push(format!("invalid TOML in {}: {e}", entry.relative_path)),
        }
    }

    if errors.is_empty() {
        Ok((manifest, cases, manifest_hash))
    } else {
        Err(errors)
    }
}

fn case_checkpoints(case: &ReferenceCase) -> BTreeMap<&str, f64> {
    case.expected_intermediates
        .iter()
        .chain(&case.expected_finals)
        .map(|cp| (cp.id.as_str(), cp.expected))
        .collect()
}

/// Verify an approved methodology revision `prior -> current` retains prior expectations and
/// declares every changed checkpoint explicitly (`REF-01`, `REF-03`, `REQ-103`).
pub fn verify_version_revision(
    prior: (&ReferenceVersionManifest, &[ReferenceCase]),
    current: (&ReferenceVersionManifest, &[ReferenceCase]),
) -> Result<(), Vec<String>> {
    let (p_man, p_cases) = prior;
    let (c_man, c_cases) = current;
    let mut errors = Vec::new();

    if c_man.version == p_man.version {
        errors.push(format!(
            "revised version '{}' matches prior version",
            c_man.version
        ));
    }
    let Some(rev) = &c_man.revision else {
        errors.push(format!(
            "version '{}' missing [revision] metadata block",
            c_man.version
        ));
        return Err(errors);
    };
    if rev.previous_version != p_man.version {
        errors.push(format!(
            "revision.previous_version '{}' != prior '{}'",
            rev.previous_version, p_man.version
        ));
    }
    if rev.rationale.trim().is_empty() || rev.reviewer.trim().is_empty() {
        errors.push("revision requires non-empty rationale and reviewer".to_string());
    }

    let p_map: HashMap<&str, &ReferenceCase> =
        p_cases.iter().map(|c| (c.case_id.as_str(), c)).collect();
    let c_map: HashMap<&str, &ReferenceCase> =
        c_cases.iter().map(|c| (c.case_id.as_str(), c)).collect();

    let mut declared_deltas: HashMap<(&str, &str), &RevisionCaseDelta> = HashMap::new();
    for d in &rev.changed_cases {
        if d.change_reason.trim().is_empty() {
            errors.push(format!(
                "delta ({}, {}) missing change_reason",
                d.case_id, d.checkpoint_id
            ));
        }
        if (d.prior_value - d.new_value).abs() == 0.0 {
            errors.push(format!(
                "delta ({}, {}) has zero value change",
                d.case_id, d.checkpoint_id
            ));
        }
        if declared_deltas
            .insert((d.case_id.as_str(), d.checkpoint_id.as_str()), d)
            .is_some()
        {
            errors.push(format!(
                "duplicate delta ({}, {})",
                d.case_id, d.checkpoint_id
            ));
        }
        let p_val = p_map
            .get(d.case_id.as_str())
            .and_then(|c| case_checkpoints(c).get(d.checkpoint_id.as_str()).copied());
        let c_val = c_map
            .get(d.case_id.as_str())
            .and_then(|c| case_checkpoints(c).get(d.checkpoint_id.as_str()).copied());
        match (p_val, c_val) {
            (Some(pv), Some(cv)) => {
                if (pv - d.prior_value).abs() > 1e-15 || (cv - d.new_value).abs() > 1e-15 {
                    errors.push(format!(
                        "delta ({}, {}) declared ({} -> {}), actual ({pv} -> {cv})",
                        d.case_id, d.checkpoint_id, d.prior_value, d.new_value
                    ));
                }
            }
            _ => errors.push(format!(
                "delta ({}, {}) missing from prior or current version",
                d.case_id, d.checkpoint_id
            )),
        }
    }

    let mut unchanged = 0usize;
    for (id, p_case) in &p_map {
        let Some(c_case) = c_map.get(id) else {
            continue;
        };
        let (p_cps, c_cps) = (case_checkpoints(p_case), case_checkpoints(c_case));
        let mut case_changed = false;
        for (cp_id, pv) in &p_cps {
            match c_cps.get(cp_id) {
                Some(cv) if cv.to_bits() == pv.to_bits() => {}
                Some(_) | None => {
                    case_changed = true;
                    if !declared_deltas.contains_key(&(*id, *cp_id)) {
                        errors.push(format!("unexplained revision change on ({id}, {cp_id}) without changed_cases delta"));
                    }
                }
            }
        }
        if !case_changed && p_cps.len() == c_cps.len() {
            unchanged += 1;
        }
    }
    if unchanged != rev.unchanged_case_count {
        errors.push(format!(
            "revision.unchanged_case_count={} != actual {unchanged}",
            rev.unchanged_case_count
        ));
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Build the 27-cell `(class, regime)` coverage matrix publishing zero-count gaps (`REF-02`).
pub fn build_coverage_matrix(cases: &[ReferenceCase]) -> ReferenceCoverageMatrix {
    let mut cell_counts: BTreeMap<(ReferenceCalculationClass, ReferenceCaseRegime), usize> =
        BTreeMap::new();
    let mut counts_by_class: BTreeMap<ReferenceCalculationClass, usize> = BTreeMap::new();
    for class in ReferenceCalculationClass::ALL {
        counts_by_class.insert(class, 0);
        for regime in ReferenceCaseRegime::ALL {
            cell_counts.insert((class, regime), 0);
        }
    }
    for c in cases {
        *cell_counts.entry((c.class, c.regime)).or_insert(0) += 1;
        *counts_by_class.entry(c.class).or_insert(0) += 1;
    }
    let mut covered_cells = 0usize;
    let mut coverage_gaps = Vec::new();
    for ((class, regime), count) in cell_counts {
        if count > 0 {
            covered_cells += 1;
        } else {
            coverage_gaps.push(CoverageGap {
                class,
                regime,
                current_count: 0,
                status: "missing".to_string(),
            });
        }
    }
    ReferenceCoverageMatrix {
        total_cells: ReferenceCalculationClass::ALL.len() * ReferenceCaseRegime::ALL.len(),
        covered_cells,
        counts_by_class,
        coverage_gaps,
    }
}

fn evaluate_checkpoint(
    cp: &ExpectedCheckpoint,
    is_final: bool,
    observed_val: Option<f64>,
    numerical_policy: &NumericalPolicy,
) -> CheckpointComparisonResult {
    let metric = match numerical_policy.metric(&cp.metric_id) {
        Ok(m) => m,
        Err(reason) => {
            return CheckpointComparisonResult {
                checkpoint_id: cp.id.clone(),
                is_final,
                metric_id: cp.metric_id.clone(),
                expected: cp.expected,
                observed: observed_val,
                abs_diff: None,
                effective_tol: None,
                passed: false,
                failure_reason: Some(reason),
            };
        }
    };
    let Some(base_rule) = metric.deterministic.as_ref() else {
        return CheckpointComparisonResult {
            checkpoint_id: cp.id.clone(),
            is_final,
            metric_id: cp.metric_id.clone(),
            expected: cp.expected,
            observed: observed_val,
            abs_diff: None,
            effective_tol: None,
            passed: false,
            failure_reason: Some(format!(
                "metric '{}' lacks deterministic rule",
                cp.metric_id
            )),
        };
    };
    let eff_rule = if let Some(ov) = cp.max_abs_tol_override {
        if !ov.is_finite() || ov <= 0.0 || ov > base_rule.abs_tol {
            return CheckpointComparisonResult {
                checkpoint_id: cp.id.clone(),
                is_final,
                metric_id: cp.metric_id.clone(),
                expected: cp.expected,
                observed: observed_val,
                abs_diff: None,
                effective_tol: Some(base_rule.effective_tolerance(cp.expected)),
                passed: false,
                failure_reason: Some(format!(
                    "case max_abs_tol_override ({ov}) cannot relax policy abs_tol ({})",
                    base_rule.abs_tol
                )),
            };
        }
        DeterministicRule {
            abs_tol: ov,
            rel_tol: base_rule.rel_tol,
            zero_band: base_rule.zero_band,
        }
    } else {
        base_rule.clone()
    };

    let Some(actual) = observed_val else {
        return CheckpointComparisonResult {
            checkpoint_id: cp.id.clone(),
            is_final,
            metric_id: cp.metric_id.clone(),
            expected: cp.expected,
            observed: None,
            abs_diff: None,
            effective_tol: Some(eff_rule.effective_tolerance(cp.expected)),
            passed: false,
            failure_reason: Some(format!("missing observed checkpoint '{}'", cp.id)),
        };
    };

    match compare_deterministic_value(&eff_rule, cp.expected, actual) {
        DeterministicPointOutcome::Passed {
            abs_diff,
            effective_tol,
            ..
        } => CheckpointComparisonResult {
            checkpoint_id: cp.id.clone(),
            is_final,
            metric_id: cp.metric_id.clone(),
            expected: cp.expected,
            observed: Some(actual),
            abs_diff: Some(abs_diff),
            effective_tol: Some(effective_tol),
            passed: true,
            failure_reason: None,
        },
        DeterministicPointOutcome::FailedTolerance {
            abs_diff,
            effective_tol,
            ..
        } => CheckpointComparisonResult {
            checkpoint_id: cp.id.clone(),
            is_final,
            metric_id: cp.metric_id.clone(),
            expected: cp.expected,
            observed: Some(actual),
            abs_diff: Some(abs_diff),
            effective_tol: Some(effective_tol),
            passed: false,
            failure_reason: Some(format!(
                "checkpoint '{}': expected={}, observed={actual}, abs_diff={abs_diff:.6e} > tol={effective_tol:.6e}",
                cp.id, cp.expected
            )),
        },
        DeterministicPointOutcome::FailedNonFinite { reason } => CheckpointComparisonResult {
            checkpoint_id: cp.id.clone(),
            is_final,
            metric_id: cp.metric_id.clone(),
            expected: cp.expected,
            observed: Some(actual),
            abs_diff: None,
            effective_tol: Some(eff_rule.effective_tolerance(cp.expected)),
            passed: false,
            failure_reason: Some(reason),
        },
    }
}

/// Evaluate observed execution outputs against validated independent [`ReferenceCase`]s
/// under `numerical_policy` (`REF-01..03`).
pub fn evaluate_reference_portfolio(
    manifest: &ReferenceVersionManifest,
    manifest_hash: &str,
    cases: &[ReferenceCase],
    observed: &[ObservedCaseOutput],
    numerical_policy: &NumericalPolicy,
    prior_version: Option<(&ReferenceVersionManifest, &[ReferenceCase])>,
) -> Result<ReferencePortfolioVerificationReport, String> {
    let numerical_policy_hash = numerical_policy.compute_hash()?;
    let mut integrity_errors = Vec::new();
    if manifest.license.trim() != "MIT" {
        integrity_errors.push(format!(
            "manifest license must be 'MIT', found '{}'",
            manifest.license
        ));
    }
    if manifest.reviewer.trim().is_empty() || cases.is_empty() {
        integrity_errors
            .push("manifest requires non-empty reviewer and at least one case".to_string());
    }
    for c in cases {
        validate_case_metadata(c, &manifest.version, &mut integrity_errors);
    }

    let revision_verified =
        prior_version.map(
            |prior| match verify_version_revision(prior, (manifest, cases)) {
                Ok(()) => true,
                Err(errs) => {
                    integrity_errors.extend(errs);
                    false
                }
            },
        );

    let mut obs_map: HashMap<&str, &ObservedCaseOutput> = HashMap::with_capacity(observed.len());
    for o in observed {
        if obs_map.insert(o.case_id.as_str(), o).is_some() {
            integrity_errors.push(format!(
                "duplicate observed output for case '{}'",
                o.case_id
            ));
        }
    }

    let mut sorted_cases: Vec<&ReferenceCase> = cases.iter().collect();
    sorted_cases.sort_by(|a, b| a.case_id.cmp(&b.case_id));

    let mut case_results = Vec::with_capacity(sorted_cases.len());
    let mut bias_records: Vec<(String, f64, f64, bool)> = Vec::new();
    let (mut cases_evaluated, mut cases_passed, mut cases_failed) = (0usize, 0usize, 0usize);

    for c in sorted_cases {
        let Some(obs) = obs_map.get(c.case_id.as_str()) else {
            cases_failed += 1;
            case_results.push(ReferenceCaseResult {
                case_id: c.case_id.clone(),
                class: c.class,
                regime: c.regime,
                passed: false,
                checkpoints: Vec::new(),
                failure_reasons: vec![format!(
                    "missing observed output for reference case '{}'",
                    c.case_id
                )],
            });
            continue;
        };
        cases_evaluated += 1;
        let mut checkpoints =
            Vec::with_capacity(c.expected_intermediates.len() + c.expected_finals.len());
        let mut failure_reasons = Vec::new();

        for cp in &c.expected_intermediates {
            let res = evaluate_checkpoint(
                cp,
                false,
                obs.intermediates.get(&cp.id).copied(),
                numerical_policy,
            );
            if let Some(reason) = &res.failure_reason {
                failure_reasons.push(reason.clone());
            }
            checkpoints.push(res);
        }
        for cp in &c.expected_finals {
            let res =
                evaluate_checkpoint(cp, true, obs.finals.get(&cp.id).copied(), numerical_policy);
            if let Some(reason) = &res.failure_reason {
                failure_reasons.push(reason.clone());
            }
            if let Some(actual) = res.observed
                && actual.is_finite()
                && res.expected.is_finite()
            {
                bias_records.push((
                    format!("{}:{}", c.case_id, cp.id),
                    res.expected,
                    actual,
                    res.passed,
                ));
            }
            checkpoints.push(res);
        }

        let passed = failure_reasons.is_empty();
        if passed {
            cases_passed += 1;
        } else {
            cases_failed += 1;
        }
        case_results.push(ReferenceCaseResult {
            case_id: c.case_id.clone(),
            class: c.class,
            regime: c.regime,
            passed,
            checkpoints,
            failure_reasons,
        });
    }

    let coverage_matrix = build_coverage_matrix(cases);
    let cohort_bias = evaluate_cohort_bias(REFERENCE_COHORT_ID, &bias_records, None);
    let cases_total = cases.len();
    let ref01_passed = integrity_errors.is_empty();
    let ref02_passed = cases_failed == 0 && cases_evaluated == cases_total && cases_total > 0;
    let ref03_passed = integrity_errors.is_empty()
        && revision_verified.unwrap_or(true)
        && cases_evaluated == cases_total;

    Ok(ReferencePortfolioVerificationReport {
        portfolio_version: manifest.version.clone(),
        manifest_hash: manifest_hash.to_string(),
        numerical_policy_hash,
        cases_total,
        cases_evaluated,
        cases_passed,
        cases_failed,
        revision_verified,
        coverage_matrix,
        cohort_bias,
        case_results,
        integrity_errors,
        ref01_passed,
        ref02_passed,
        ref03_passed,
    })
}

/// Built-in `ControlDefinition`s for `#644` (`REF-01..03`), for activation in `v2026.12.6` (PR 3).
pub fn reference_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::EndOfRun;
    use ControlScope::Run;
    [
        (
            "REF-01",
            "model_governance",
            "Enforce MIT clean-room reference portfolio SHA-256 integrity, non-production derivation metadata, and approved reviewer provenance",
            "reference_manifest_hashes_license_and_independent_derivations_valid",
        ),
        (
            "REF-02",
            "valuation_actuary",
            "Verify observed intermediate and final outputs across reference calculation classes against approved tolerances",
            "all_reference_cases_evaluated_and_within_approved_tolerances",
        ),
        (
            "REF-03",
            "model_governance",
            "Publish explicit class-by-regime coverage gaps and enforce two-version retention with declared checkpoint deltas on revisions",
            "coverage_matrix_published_and_methodology_revisions_retain_prior_deltas",
        ),
    ]
    .into_iter()
    .map(|(id, owner, purpose, rule)| ControlDefinition {
        control_id: id.to_string(),
        owner_role: owner.to_string(),
        business_purpose: purpose.to_string(),
        applicable_products: ProductApplicability::All,
        applicable_bases: BasisApplicability::All,
        scope: Run,
        frequency: EndOfRun,
        severity: ControlSeverity::Required,
        comparison_rule: rule.to_string(),
        required_evidence: vec![REFERENCE_EVIDENCE_KEY.to_string()],
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::controls::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };

    fn write_case(dir: &Path, rel_path: &str, case: &ReferenceCase) -> CaseManifestEntry {
        let full = dir.join(rel_path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        let raw = toml::to_string_pretty(case).unwrap();
        let sha256 = sha256_hex(raw.as_bytes());
        std::fs::write(full, raw).unwrap();
        CaseManifestEntry {
            case_id: case.case_id.clone(),
            relative_path: rel_path.to_string(),
            sha256,
        }
    }

    fn write_manifest(dir: &Path, manifest: &ReferenceVersionManifest) {
        std::fs::write(
            dir.join("manifest.toml"),
            toml::to_string_pretty(manifest).unwrap(),
        )
        .unwrap();
    }

    fn mk_bond_case(version: &str, pv_t1: f64, pv_t2: f64, total: f64) -> ReferenceCase {
        ReferenceCase {
            case_id: "ref_bond_001".into(),
            version: version.into(),
            class: ReferenceCalculationClass::DiscountedBondCashFlows,
            regime: ReferenceCaseRegime::Ordinary,
            title: "2y annual 5% bond at par".into(),
            license: "MIT".into(),
            provenance: ReferenceProvenanceKind::ClosedFormAnalytical,
            reviewer: "validator@rips.example".into(),
            reviewed_at: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            effective_date: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            derivation_notes: "PV = 50/1.05 + 1050/1.05^2 = 1000.0".into(),
            inputs: serde_json::json!({ "rate": 0.05, "flows": [[1.0, 50.0], [2.0, 1050.0]] }),
            expected_intermediates: vec![
                ExpectedCheckpoint {
                    id: "pv_t1".into(),
                    label: "t=1 PV".into(),
                    metric_id: "bond_market_value".into(),
                    expected: pv_t1,
                    max_abs_tol_override: None,
                },
                ExpectedCheckpoint {
                    id: "pv_t2".into(),
                    label: "t=2 PV".into(),
                    metric_id: "bond_market_value".into(),
                    expected: pv_t2,
                    max_abs_tol_override: None,
                },
            ],
            expected_finals: vec![ExpectedCheckpoint {
                id: "total_pv".into(),
                label: "Total PV".into(),
                metric_id: "bond_market_value".into(),
                expected: total,
                max_abs_tol_override: None,
            }],
        }
    }

    fn mk_reserve_case(version: &str) -> ReferenceCase {
        ReferenceCase {
            case_id: "ref_term_001".into(),
            version: version.into(),
            class: ReferenceCalculationClass::TermProspectiveReserve,
            regime: ReferenceCaseRegime::Ordinary,
            title: "1y terminal reserve at t=0".into(),
            license: "MIT".into(),
            provenance: ReferenceProvenanceKind::CommutationHandDerivation,
            reviewer: "validator@rips.example".into(),
            reviewed_at: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            effective_date: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            derivation_notes: "V_0 = 1000*q_0*v - P_0 = 0 at equivalence".into(),
            inputs: serde_json::json!({ "qx": 0.01, "i": 0.04, "face": 1000.0 }),
            expected_intermediates: vec![ExpectedCheckpoint {
                id: "pv_claims".into(),
                label: "PV claims".into(),
                metric_id: "statutory_reserve".into(),
                expected: 1000.0 * 0.01 / 1.04,
                max_abs_tol_override: None,
            }],
            expected_finals: vec![ExpectedCheckpoint {
                id: "net_reserve".into(),
                label: "Net reserve".into(),
                metric_id: "statutory_reserve".into(),
                expected: 0.0,
                max_abs_tol_override: None,
            }],
        }
    }

    #[test]
    fn clean_portfolio_loads_and_passes_with_explicit_coverage_gaps() {
        let tmp = tempfile::tempdir().unwrap();
        let v1_dir = tmp.path().join("v1");
        let bond = mk_bond_case("v1", 50.0 / 1.05, 1050.0 / (1.05 * 1.05), 1000.0);
        let term = mk_reserve_case("v1");
        let e1 = write_case(&v1_dir, "discounted_bond_cash_flows/bond.toml", &bond);
        let e2 = write_case(&v1_dir, "term_prospective_reserve/term.toml", &term);
        let man = ReferenceVersionManifest {
            version: "v1".into(),
            license: "MIT".into(),
            reviewer: "validator@rips.example".into(),
            approved_at: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            revision: None,
            cases: vec![e1, e2],
        };
        write_manifest(&v1_dir, &man);

        let (loaded_man, loaded_cases, hash) = load_and_validate_portfolio(&v1_dir).unwrap();
        let observed = vec![
            ObservedCaseOutput {
                case_id: "ref_bond_001".into(),
                intermediates: BTreeMap::from([
                    ("pv_t1".into(), 50.0 / 1.05),
                    ("pv_t2".into(), 1050.0 / (1.05 * 1.05)),
                ]),
                finals: BTreeMap::from([("total_pv".into(), 1000.0)]),
            },
            ObservedCaseOutput {
                case_id: "ref_term_001".into(),
                intermediates: BTreeMap::from([("pv_claims".into(), 1000.0 * 0.01 / 1.04)]),
                finals: BTreeMap::from([("net_reserve".into(), 0.0)]),
            },
        ];
        let policy = NumericalPolicy::default_policy();
        let rep = evaluate_reference_portfolio(
            &loaded_man,
            &hash,
            &loaded_cases,
            &observed,
            &policy,
            None,
        )
        .unwrap();
        assert!(rep.all_passed(), "{:?}", rep.case_results);
        assert_eq!(rep.coverage_matrix.total_cells, 27);
        assert_eq!(rep.coverage_matrix.covered_cells, 2);
        assert_eq!(rep.coverage_matrix.coverage_gaps.len(), 25);
    }

    #[test]
    fn tampered_case_file_and_non_mit_license_fail_loudly() {
        let tmp = tempfile::tempdir().unwrap();
        let v1_dir = tmp.path().join("v1");
        let bond = mk_bond_case("v1", 50.0 / 1.05, 1050.0 / (1.05 * 1.05), 1000.0);
        let e1 = write_case(&v1_dir, "discounted_bond_cash_flows/bond.toml", &bond);
        write_manifest(
            &v1_dir,
            &ReferenceVersionManifest {
                version: "v1".into(),
                license: "MIT".into(),
                reviewer: "validator@rips.example".into(),
                approved_at: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
                revision: None,
                cases: vec![e1.clone()],
            },
        );
        // Tamper the case file without re-signing manifest.toml.
        let p = v1_dir.join(&e1.relative_path);
        let mut altered = std::fs::read_to_string(&p).unwrap();
        altered.push_str("\n# silent tamper\n");
        std::fs::write(&p, altered).unwrap();
        let errs = load_and_validate_portfolio(&v1_dir).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("SHA-256 mismatch")),
            "{errs:?}"
        );

        // Non-MIT license rejected even with matching hash.
        let mut gpl_case = bond;
        gpl_case.license = "GPL-3.0".into();
        let v_bad = tmp.path().join("v_bad");
        let eg = write_case(&v_bad, "discounted_bond_cash_flows/bond.toml", &gpl_case);
        write_manifest(
            &v_bad,
            &ReferenceVersionManifest {
                version: "v1".into(),
                license: "GPL-3.0".into(),
                reviewer: "validator@rips.example".into(),
                approved_at: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
                revision: None,
                cases: vec![eg],
            },
        );
        let bad_errs = load_and_validate_portfolio(&v_bad).unwrap_err();
        assert!(bad_errs.iter().any(|e| e.contains("MIT")), "{bad_errs:?}");
    }

    #[test]
    fn shifted_discount_period_fails_even_if_two_paths_agree() {
        let bond = mk_bond_case("v1", 50.0 / 1.05, 1050.0 / (1.05 * 1.05), 1000.0);
        let man = ReferenceVersionManifest {
            version: "v1".into(),
            license: "MIT".into(),
            reviewer: "validator@rips.example".into(),
            approved_at: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            revision: None,
            cases: vec![CaseManifestEntry {
                case_id: "ref_bond_001".into(),
                relative_path: "discounted_bond_cash_flows/bond.toml".into(),
                sha256: "0".repeat(64),
            }],
        };
        // Both CPU and GPU paths erroneously apply v^{t-1}: t=1 gives 50.0, t=2 gives 1000.0 -> total 1050.0.
        let shifted_cpu = ObservedCaseOutput {
            case_id: "ref_bond_001".into(),
            intermediates: BTreeMap::from([("pv_t1".into(), 50.0), ("pv_t2".into(), 1000.0)]),
            finals: BTreeMap::from([("total_pv".into(), 1050.0)]),
        };
        let shifted_gpu = shifted_cpu.clone();
        assert_eq!(shifted_cpu, shifted_gpu);

        let policy = NumericalPolicy::default_policy();
        let rep = evaluate_reference_portfolio(&man, "h", &[bond], &[shifted_cpu], &policy, None)
            .unwrap();
        assert!(!rep.ref02_passed);
        assert!(!rep.all_passed());
        let final_cp = rep.case_results[0]
            .checkpoints
            .iter()
            .find(|c| c.checkpoint_id == "total_pv")
            .unwrap();
        assert!(!final_cp.passed);
        assert!((final_cp.abs_diff.unwrap() - 50.0).abs() < 1e-12);
    }

    #[test]
    fn approved_v1_to_v2_revision_retains_both_while_unexplained_change_fails() {
        let v1_case = mk_bond_case("v1", 50.0 / 1.05, 1050.0 / (1.05 * 1.05), 1000.0);
        let v1_man = ReferenceVersionManifest {
            version: "v1".into(),
            license: "MIT".into(),
            reviewer: "rev1@rips.example".into(),
            approved_at: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            revision: None,
            cases: vec![],
        };
        let mut v2_case = mk_bond_case("v2", 50.0 / 1.05, 1050.0 / (1.05 * 1.05), 995.0);
        v2_case.version = "v2".into();
        let v2_good = ReferenceVersionManifest {
            version: "v2".into(),
            license: "MIT".into(),
            reviewer: "rev2@rips.example".into(),
            approved_at: NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(),
            revision: Some(ReferenceRevisionRecord {
                previous_version: "v1".into(),
                rationale: "Apply approved $5 closing transaction fee convention".into(),
                reviewer: "rev2@rips.example".into(),
                approved_at: NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(),
                unchanged_case_count: 0,
                changed_cases: vec![RevisionCaseDelta {
                    case_id: "ref_bond_001".into(),
                    checkpoint_id: "total_pv".into(),
                    prior_value: 1000.0,
                    new_value: 995.0,
                    change_reason: "Explicit fee adjustment approved by model governance".into(),
                }],
            }),
            cases: vec![],
        };
        assert!(
            verify_version_revision(
                (&v1_man, std::slice::from_ref(&v1_case)),
                (&v2_good, std::slice::from_ref(&v2_case))
            )
            .is_ok()
        );

        let mut v2_bad = v2_good;
        v2_bad.revision.as_mut().unwrap().changed_cases.clear();
        let errs =
            verify_version_revision((&v1_man, &[v1_case]), (&v2_bad, &[v2_case])).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("unexplained revision change")),
            "{errs:?}"
        );
    }

    #[test]
    fn relaxing_override_and_missing_observation_fail_loudly() {
        let mut bond = mk_bond_case("v1", 50.0 / 1.05, 1050.0 / (1.05 * 1.05), 1000.0);
        bond.expected_finals[0].max_abs_tol_override = Some(10.0); // looser than policy default
        let man = ReferenceVersionManifest {
            version: "v1".into(),
            license: "MIT".into(),
            reviewer: "validator@rips.example".into(),
            approved_at: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            revision: None,
            cases: vec![],
        };
        let obs = ObservedCaseOutput {
            case_id: "ref_bond_001".into(),
            intermediates: BTreeMap::from([
                ("pv_t1".into(), 50.0 / 1.05),
                ("pv_t2".into(), 1050.0 / (1.05 * 1.05)),
            ]),
            finals: BTreeMap::from([("total_pv".into(), 1000.0)]),
        };
        let policy = NumericalPolicy::default_policy();
        let rep = evaluate_reference_portfolio(&man, "h", &[bond.clone()], &[obs], &policy, None)
            .unwrap();
        assert!(!rep.ref02_passed);

        // Missing observation for declared case fails REF-02 and REF-03.
        let rep_missing =
            evaluate_reference_portfolio(&man, "h", &[bond], &[], &policy, None).unwrap();
        assert!(!rep_missing.ref02_passed);
        assert!(!rep_missing.ref03_passed);
        assert_eq!(rep_missing.cases_evaluated, 0);
    }

    #[test]
    fn missing_reference_evidence_forces_not_evaluated_and_blocked() {
        let cat =
            ControlCatalog::try_new("2026.12.6-test", reference_control_definitions()).unwrap();
        let inputs: BTreeMap<String, ControlCheckInput> = cat
            .controls
            .iter()
            .map(|c| {
                (
                    c.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        let report = cat.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        assert!(
            report
                .evaluations
                .iter()
                .all(|e| matches!(e.outcome, ControlOutcome::NotEvaluated { .. }))
        );
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &report, None),
            PublicationStatus::Blocked
        );
    }
}
