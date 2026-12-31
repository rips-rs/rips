//! Pure Execution-Path Equivalence Framework (`spec/execution-equivalence/`, `#643`).
//!
//! Enforces execution-route provenance & anti-fallback rules (`EQV-01`, `EQV-03`),
//! six-part observation identity & classification bijection prior to numeric
//! comparison with deterministic first-divergence localization (`EQV-02`), and
//! `#642` [`NumericalPolicy`] tolerance and unnetted cohort-bias evaluation (`EQV-03`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::{
    CohortBiasSummary, DeterministicPointOutcome, ExactComparisonOutcome, NumericalPolicy,
    compare_bit_identical_f64, compare_deterministic_value, evaluate_cohort_bias,
};

/// Required `EvidenceBag` key for `EQV-01` and `EQV-03`.
pub const EQUIVALENCE_EVIDENCE_KEY: &str = "execution_equivalence_verification";
/// Cohort identifier passed to [`evaluate_cohort_bias`] over matched equivalence observations.
pub const EQUIVALENCE_COHORT_ID: &str = "execution_equivalence_observations";

/// Execution path classification covered by `#643` (`EQV-01`, `EQV-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPathKind {
    CpuSequential,
    CpuRayonParallel,
    GpuWgpuF32,
    RemoteWorker,
    WarmCache,
    ColdCache,
    SingleContract,
    GroupedBlock,
}

impl ExecutionPathKind {
    pub const ALL: [Self; 8] = [
        Self::CpuSequential,
        Self::CpuRayonParallel,
        Self::GpuWgpuF32,
        Self::RemoteWorker,
        Self::WarmCache,
        Self::ColdCache,
        Self::SingleContract,
        Self::GroupedBlock,
    ];
}

/// Recorded execution route, hardware probe, and fallback provenance (`EQV-01`, `EQV-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionRouteRecord {
    pub route_id: String,
    pub requested_path: ExecutionPathKind,
    pub actual_path: ExecutionPathKind,
    pub accelerator_available: bool,
    pub remote_worker_available: bool,
    pub fallback_occurred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_tier: Option<String>,
    pub precision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_count: Option<usize>,
    pub shuffled_order: bool,
}

impl ExecutionRouteRecord {
    /// Returns `true` when a requested accelerator or remote-worker route silently or explicitly
    /// fell back to another path (`EQV-03`: a CPU fallback never counts as a GPU pass).
    #[inline]
    pub fn is_disallowed_fallback(&self) -> bool {
        matches!(
            self.requested_path,
            ExecutionPathKind::GpuWgpuF32 | ExecutionPathKind::RemoteWorker
        ) && (self.fallback_occurred || self.actual_path != self.requested_path)
    }
}

/// Explicit six-part observation identity key (`EQV-02`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EquivalenceObservationKey {
    pub contract_id: String,
    pub block_id: String,
    pub basis: String,
    pub scenario_index: u32,
    pub month: u32,
    pub metric_id: String,
}

impl fmt::Display for EquivalenceObservationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}/{}/s{}/m{}/{}",
            self.contract_id,
            self.block_id,
            self.basis,
            self.scenario_index,
            self.month,
            self.metric_id
        )
    }
}

/// Single observed scalar output with optional semantic classification tag (`EQV-02`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EquivalenceObservation {
    pub key: EquivalenceObservationKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification: Option<String>,
    pub value: f64,
}

/// Comparison mode enforced between two matched execution routes (`EQV-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EquivalenceComparisonMode {
    BitIdenticalF64,
    NumericalPolicyMetric,
}

/// Pre-numeric ID & classification bijection audit between two routes (`EQV-02`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EquivalenceCoverageAudit {
    pub baseline_count: usize,
    pub candidate_count: usize,
    pub matched_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duplicate_keys_baseline: Vec<EquivalenceObservationKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duplicate_keys_candidate: Vec<EquivalenceObservationKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_in_candidate: Vec<EquivalenceObservationKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unexpected_in_candidate: Vec<EquivalenceObservationKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classification_mismatches: Vec<String>,
    pub exact_bijection: bool,
}

/// Deterministic earliest divergence across sorted observation keys (`EQV-02`, `EQV-03`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirstDivergenceRecord {
    pub key: EquivalenceObservationKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_tol: Option<f64>,
    pub reason: String,
}

/// Pairwise execution-path comparison outcome (`EQV-02`, `EQV-03`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EquivalencePathComparison {
    pub baseline_route_id: String,
    pub candidate_route_id: String,
    pub mode: EquivalenceComparisonMode,
    pub coverage: EquivalenceCoverageAudit,
    pub matched_evaluated: usize,
    pub numeric_failures: usize,
    pub fallback_refused: bool,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergence: Option<FirstDivergenceRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_reasons: Vec<String>,
    pub cohort_bias: CohortBiasSummary,
}

/// Explicit coverage gap emitted when a required path is unavailable or fallback-blocked (`EQV-01`, `EQV-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EquivalenceCoverageGap {
    pub path: ExecutionPathKind,
    pub status: String,
    pub reason: String,
}

/// Top-level execution-equivalence verification artifact stored on [`super::manifest::RunManifest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionEquivalenceReport {
    pub numerical_policy_hash: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<ExecutionRouteRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comparisons: Vec<EquivalencePathComparison>,
    pub cohort_bias: CohortBiasSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage_gaps: Vec<EquivalenceCoverageGap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergence: Option<FirstDivergenceRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub integrity_errors: Vec<String>,
    pub eqv01_passed: bool,
    pub eqv02_passed: bool,
    pub eqv03_passed: bool,
}

impl ExecutionEquivalenceReport {
    #[inline]
    pub fn all_passed(&self) -> bool {
        self.eqv01_passed && self.eqv02_passed && self.eqv03_passed
    }
}

type ObsMap<'a> = BTreeMap<&'a EquivalenceObservationKey, (Option<&'a str>, f64)>;

fn index_observations(
    obs: &[EquivalenceObservation],
) -> (ObsMap<'_>, Vec<EquivalenceObservationKey>) {
    let mut map = BTreeMap::new();
    let mut dups = BTreeSet::new();
    for item in obs {
        if map
            .insert(&item.key, (item.classification.as_deref(), item.value))
            .is_some()
        {
            dups.insert(item.key.clone());
        }
    }
    (map, dups.into_iter().collect())
}

/// Verify six-part key & semantic classification bijection before any numeric check (`EQV-02`).
pub fn verify_observation_bijection(
    baseline: &[EquivalenceObservation],
    candidate: &[EquivalenceObservation],
) -> EquivalenceCoverageAudit {
    let (b_map, duplicate_keys_baseline) = index_observations(baseline);
    let (c_map, duplicate_keys_candidate) = index_observations(candidate);

    let mut missing_in_candidate = Vec::new();
    let mut unexpected_in_candidate = Vec::new();
    let mut classification_mismatches = Vec::new();
    let mut matched_count = 0usize;

    for (key, (b_cls, _)) in &b_map {
        match c_map.get(key) {
            Some((c_cls, _)) => {
                matched_count += 1;
                if b_cls != c_cls {
                    classification_mismatches.push(format!(
                        "{key}: baseline={:?} != candidate={:?}",
                        b_cls.unwrap_or("<none>"),
                        c_cls.unwrap_or("<none>"),
                    ));
                }
            }
            None => missing_in_candidate.push((*key).clone()),
        }
    }
    for key in c_map.keys() {
        if !b_map.contains_key(key) {
            unexpected_in_candidate.push((*key).clone());
        }
    }

    let exact_bijection = duplicate_keys_baseline.is_empty()
        && duplicate_keys_candidate.is_empty()
        && missing_in_candidate.is_empty()
        && unexpected_in_candidate.is_empty()
        && classification_mismatches.is_empty();

    EquivalenceCoverageAudit {
        baseline_count: baseline.len(),
        candidate_count: candidate.len(),
        matched_count,
        duplicate_keys_baseline,
        duplicate_keys_candidate,
        missing_in_candidate,
        unexpected_in_candidate,
        classification_mismatches,
        exact_bijection,
    }
}

fn earliest_bijection_divergence(
    audit: &EquivalenceCoverageAudit,
    b_map: &ObsMap<'_>,
    c_map: &ObsMap<'_>,
) -> Option<FirstDivergenceRecord> {
    if let Some(k) = audit.duplicate_keys_baseline.first() {
        return Some(FirstDivergenceRecord {
            key: k.clone(),
            baseline_value: None,
            candidate_value: None,
            effective_tol: None,
            reason: format!("duplicate key in baseline: {k}"),
        });
    }
    if let Some(k) = audit.duplicate_keys_candidate.first() {
        return Some(FirstDivergenceRecord {
            key: k.clone(),
            baseline_value: None,
            candidate_value: None,
            effective_tol: None,
            reason: format!("duplicate key in candidate: {k}"),
        });
    }
    if let Some(k) = audit.missing_in_candidate.first() {
        return Some(FirstDivergenceRecord {
            key: k.clone(),
            baseline_value: b_map.get(k).map(|(_, v)| *v),
            candidate_value: None,
            effective_tol: None,
            reason: format!("missing key in candidate: {k}"),
        });
    }
    if let Some(k) = audit.unexpected_in_candidate.first() {
        return Some(FirstDivergenceRecord {
            key: k.clone(),
            baseline_value: None,
            candidate_value: c_map.get(k).map(|(_, v)| *v),
            effective_tol: None,
            reason: format!("unexpected key in candidate: {k}"),
        });
    }
    for (k, (b_cls, b_val)) in b_map {
        if let Some((c_cls, c_val)) = c_map.get(k)
            && b_cls != c_cls
        {
            return Some(FirstDivergenceRecord {
                key: (*k).clone(),
                baseline_value: Some(*b_val),
                candidate_value: Some(*c_val),
                effective_tol: None,
                reason: format!(
                    "classification mismatch on {k}: baseline={:?} != candidate={:?}",
                    b_cls.unwrap_or("<none>"),
                    c_cls.unwrap_or("<none>"),
                ),
            });
        }
    }
    None
}

fn compare_matched_observation(
    key: &EquivalenceObservationKey,
    b_val: f64,
    c_val: f64,
    mode: EquivalenceComparisonMode,
    numerical_policy: &NumericalPolicy,
) -> Result<Option<(Option<f64>, String)>, String> {
    match mode {
        EquivalenceComparisonMode::BitIdenticalF64 => {
            match compare_bit_identical_f64(b_val, c_val) {
                ExactComparisonOutcome::Passed => Ok(None),
                ExactComparisonOutcome::Failed { reason, .. } => Ok(Some((
                    Some(0.0),
                    format!("{key}: {reason} (baseline={b_val}, candidate={c_val})"),
                ))),
            }
        }
        EquivalenceComparisonMode::NumericalPolicyMetric => {
            let policy = numerical_policy.metric(&key.metric_id)?;
            let rule = policy.deterministic.as_ref().ok_or_else(|| {
                format!(
                    "metric '{}' lacks deterministic tolerance rule in NumericalPolicy",
                    key.metric_id
                )
            })?;
            match compare_deterministic_value(rule, b_val, c_val) {
                DeterministicPointOutcome::Passed { .. } => Ok(None),
                DeterministicPointOutcome::FailedTolerance {
                    abs_diff,
                    effective_tol,
                    ..
                } => Ok(Some((
                    Some(effective_tol),
                    format!(
                        "{key}: baseline={b_val}, candidate={c_val}, abs_diff={abs_diff:.6e} > tol={effective_tol:.6e}"
                    ),
                ))),
                DeterministicPointOutcome::FailedNonFinite { reason } => {
                    Ok(Some((None, format!("{key}: {reason}"))))
                }
            }
        }
    }
}

/// Compare candidate observations against baseline under ID bijection, anti-fallback,
/// `#642` tolerance, and sorted `first_divergence` rules (`EQV-02`, `EQV-03`).
pub fn compare_execution_paths(
    baseline_route_id: &str,
    baseline_obs: &[EquivalenceObservation],
    candidate_route: &ExecutionRouteRecord,
    candidate_obs: &[EquivalenceObservation],
    mode: EquivalenceComparisonMode,
    numerical_policy: &NumericalPolicy,
) -> Result<EquivalencePathComparison, String> {
    let coverage = verify_observation_bijection(baseline_obs, candidate_obs);
    let (b_map, _) = index_observations(baseline_obs);
    let (c_map, _) = index_observations(candidate_obs);
    let mut failure_reasons = Vec::new();
    let fallback_refused = candidate_route.is_disallowed_fallback();
    if fallback_refused {
        failure_reasons.push(format!(
            "route '{}' requested {:?} but ran {:?} (fallback_occurred={}): CPU fallback cannot count as pass",
            candidate_route.route_id,
            candidate_route.requested_path,
            candidate_route.actual_path,
            candidate_route.fallback_occurred
        ));
    }

    if !coverage.exact_bijection {
        let first_divergence = earliest_bijection_divergence(&coverage, &b_map, &c_map);
        if let Some(ref fd) = first_divergence {
            failure_reasons.push(fd.reason.clone());
        }
        return Ok(EquivalencePathComparison {
            baseline_route_id: baseline_route_id.to_string(),
            candidate_route_id: candidate_route.route_id.clone(),
            mode,
            coverage,
            matched_evaluated: 0,
            numeric_failures: 0,
            fallback_refused,
            passed: false,
            first_divergence,
            failure_reasons,
            cohort_bias: evaluate_cohort_bias(EQUIVALENCE_COHORT_ID, &[], None),
        });
    }

    let mut matched_evaluated = 0usize;
    let mut numeric_failures = 0usize;
    let mut first_divergence: Option<FirstDivergenceRecord> = None;
    let mut bias_records = Vec::with_capacity(b_map.len());

    for (key, (_, b_val)) in &b_map {
        let (_, c_val) = c_map[key];
        matched_evaluated += 1;
        let mismatch = compare_matched_observation(key, *b_val, c_val, mode, numerical_policy)?;
        let pt_ok = mismatch.is_none();
        if let Some((effective_tol, reason)) = mismatch {
            numeric_failures += 1;
            if first_divergence.is_none() {
                first_divergence = Some(FirstDivergenceRecord {
                    key: (*key).clone(),
                    baseline_value: Some(*b_val),
                    candidate_value: Some(c_val),
                    effective_tol,
                    reason: reason.clone(),
                });
            }
            if failure_reasons.len() < 8 {
                failure_reasons.push(reason);
            }
        }
        if b_val.is_finite() && c_val.is_finite() {
            bias_records.push((key.to_string(), *b_val, c_val, pt_ok));
        }
    }

    let cohort_bias = evaluate_cohort_bias(EQUIVALENCE_COHORT_ID, &bias_records, None);
    let passed = !fallback_refused
        && coverage.exact_bijection
        && numeric_failures == 0
        && matched_evaluated > 0
        && !cohort_bias.materiality_breached;

    Ok(EquivalencePathComparison {
        baseline_route_id: baseline_route_id.to_string(),
        candidate_route_id: candidate_route.route_id.clone(),
        mode,
        coverage,
        matched_evaluated,
        numeric_failures,
        fallback_refused,
        passed,
        first_divergence,
        failure_reasons,
        cohort_bias,
    })
}

fn validate_route(
    route: &ExecutionRouteRecord,
    seen: &mut BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    if route.route_id.trim().is_empty() || route.precision.trim().is_empty() {
        errors.push(format!(
            "route '{}' requires non-empty route_id and precision",
            route.route_id
        ));
    }
    if !seen.insert(route.route_id.clone()) {
        errors.push(format!("duplicate route_id '{}'", route.route_id));
    }
}

/// Evaluate multi-path equivalence across routes, enforcing ID bijection, `#642` tolerances,
/// anti-fallback guards, unnetted cohort bias, and explicit coverage gaps (`EQV-01..03`).
pub fn evaluate_execution_equivalence(
    baseline_route: &ExecutionRouteRecord,
    baseline_obs: &[EquivalenceObservation],
    candidates: &[(
        &ExecutionRouteRecord,
        &[EquivalenceObservation],
        EquivalenceComparisonMode,
    )],
    required_paths: &[ExecutionPathKind],
    numerical_policy: &NumericalPolicy,
) -> Result<ExecutionEquivalenceReport, String> {
    let numerical_policy_hash = numerical_policy.compute_hash()?;
    let mut integrity_errors = Vec::new();
    let mut seen_routes = BTreeSet::new();
    validate_route(baseline_route, &mut seen_routes, &mut integrity_errors);

    let mut routes = Vec::with_capacity(1 + candidates.len());
    routes.push(baseline_route.clone());

    let mut comparisons = Vec::with_capacity(candidates.len());
    let mut all_bias_records = Vec::new();
    let mut first_divergence: Option<FirstDivergenceRecord> = None;

    for &(cand_route, cand_obs, mode) in candidates {
        validate_route(cand_route, &mut seen_routes, &mut integrity_errors);
        routes.push(cand_route.clone());
        let cmp = compare_execution_paths(
            &baseline_route.route_id,
            baseline_obs,
            cand_route,
            cand_obs,
            mode,
            numerical_policy,
        )?;
        if let Some(ref fd) = cmp.first_divergence {
            let replace = first_divergence.as_ref().is_none_or(|cur| fd.key < cur.key);
            if replace {
                first_divergence = Some(fd.clone());
            }
        }
        if cmp.coverage.exact_bijection {
            let (b_map, _) = index_observations(baseline_obs);
            let (c_map, _) = index_observations(cand_obs);
            for (k, (_, bv)) in b_map {
                let (_, cv) = c_map[k];
                if bv.is_finite() && cv.is_finite() {
                    let ok = cmp.first_divergence.as_ref().is_none_or(|d| &d.key != k);
                    all_bias_records.push((format!("{}:{k}", cand_route.route_id), bv, cv, ok));
                }
            }
        }
        comparisons.push(cmp);
    }

    let cohort_bias = evaluate_cohort_bias(EQUIVALENCE_COHORT_ID, &all_bias_records, None);

    let mut coverage_gaps = Vec::new();
    for &req_path in required_paths {
        let matching_routes: Vec<&ExecutionRouteRecord> = routes
            .iter()
            .filter(|r| r.requested_path == req_path)
            .collect();
        if matching_routes.is_empty() {
            let (status, reason) = match req_path {
                ExecutionPathKind::GpuWgpuF32
                    if !routes.iter().any(|r| r.accelerator_available) =>
                {
                    (
                        "not_evaluated_unavailable",
                        "no hardware GPU adapter available on host",
                    )
                }
                ExecutionPathKind::RemoteWorker
                    if !routes.iter().any(|r| r.remote_worker_available) =>
                {
                    (
                        "not_evaluated_unavailable",
                        "no remote reserve worker configured",
                    )
                }
                _ => ("missing", "required execution path was not executed"),
            };
            coverage_gaps.push(EquivalenceCoverageGap {
                path: req_path,
                status: status.to_string(),
                reason: reason.to_string(),
            });
            continue;
        }
        if matching_routes.iter().any(|r| r.is_disallowed_fallback()) {
            coverage_gaps.push(EquivalenceCoverageGap {
                path: req_path,
                status: "fallback_refused".to_string(),
                reason: "CPU/local fallback cannot satisfy requested hardware or worker path"
                    .to_string(),
            });
        }
    }

    let eqv01_passed = integrity_errors.is_empty() && !comparisons.is_empty();
    let eqv02_passed =
        !comparisons.is_empty() && comparisons.iter().all(|c| c.coverage.exact_bijection);
    let eqv03_passed = eqv01_passed
        && eqv02_passed
        && comparisons.iter().all(|c| c.passed && !c.fallback_refused)
        && !cohort_bias.materiality_breached;

    Ok(ExecutionEquivalenceReport {
        numerical_policy_hash,
        routes,
        comparisons,
        cohort_bias,
        coverage_gaps,
        first_divergence,
        integrity_errors,
        eqv01_passed,
        eqv02_passed,
        eqv03_passed,
    })
}

/// Built-in `ControlDefinition`s for `#643` (`EQV-01`, `EQV-03`), complementing shipped
/// `EQV-02` in [`super::controls::ControlCatalog`], activated in `v2026.12.7` (PR 3).
pub fn equivalence_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::EndOfRun;
    use ControlScope::Run;
    [
        (
            "EQV-01",
            "platform_engineering",
            "Execute identical inputs and draws across supported CPU, parallel, cache, grouped, GPU, and worker routes while recording hardware availability and fallbacks",
            "supported_execution_paths_executed_with_explicit_route_and_fallback_provenance",
        ),
        (
            "EQV-03",
            "valuation_actuary",
            "Verify execution-path equivalence under NumericalPolicy tolerances and cohort bias limits while refusing CPU fallbacks masquerading as GPU passes and publishing coverage gaps",
            "all_executed_paths_within_policy_no_fallback_spoofing_and_gaps_published",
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
        required_evidence: vec![EQUIVALENCE_EVIDENCE_KEY.to_string()],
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

    fn route(id: &str, req: ExecutionPathKind, act: ExecutionPathKind) -> ExecutionRouteRecord {
        ExecutionRouteRecord {
            route_id: id.to_string(),
            requested_path: req,
            actual_path: act,
            accelerator_available: false,
            remote_worker_available: false,
            fallback_occurred: req != act,
            fallback_reason: (req != act).then(|| "fallback_invoked".to_string()),
            kernel_id: None,
            model_tier: Some("full_engine".to_string()),
            precision: if act == ExecutionPathKind::GpuWgpuF32 {
                "f32_gpu".to_string()
            } else {
                "f64".to_string()
            },
            batch_size: Some(64),
            worker_count: Some(1),
            thread_count: Some(1),
            shuffled_order: id.contains("shuffled"),
        }
    }

    fn obs(
        contract: &str,
        scenario: u32,
        month: u32,
        metric: &str,
        val: f64,
    ) -> EquivalenceObservation {
        EquivalenceObservation {
            key: EquivalenceObservationKey {
                contract_id: contract.to_string(),
                block_id: "BLK_UL".to_string(),
                basis: "statutory".to_string(),
                scenario_index: scenario,
                month,
                metric_id: metric.to_string(),
            },
            classification: Some("curve_set_A".to_string()),
            value: val,
        }
    }

    #[test]
    fn clean_sequential_vs_shuffled_parallel_passes_bit_identical_and_publishes_gpu_gap() {
        let policy = NumericalPolicy::default_policy();
        let base_r = route(
            "cpu_seq",
            ExecutionPathKind::CpuSequential,
            ExecutionPathKind::CpuSequential,
        );
        let par_r = route(
            "cpu_par_shuffled",
            ExecutionPathKind::CpuRayonParallel,
            ExecutionPathKind::CpuRayonParallel,
        );
        let base_obs = vec![
            obs("P001", 3, 1, "account_value", 10_500.25),
            obs("P002", 8, 1, "statutory_reserve", 4_250.75),
        ];
        let shuffled_obs = vec![base_obs[1].clone(), base_obs[0].clone()];

        let report = evaluate_execution_equivalence(
            &base_r,
            &base_obs,
            &[(
                &par_r,
                &shuffled_obs,
                EquivalenceComparisonMode::BitIdenticalF64,
            )],
            &[
                ExecutionPathKind::CpuRayonParallel,
                ExecutionPathKind::GpuWgpuF32,
            ],
            &policy,
        )
        .expect("evaluate");

        assert!(report.all_passed());
        assert_eq!(report.comparisons.len(), 1);
        assert!(report.comparisons[0].coverage.exact_bijection);
        assert_eq!(report.coverage_gaps.len(), 1);
        assert_eq!(report.coverage_gaps[0].path, ExecutionPathKind::GpuWgpuF32);
        assert_eq!(report.coverage_gaps[0].status, "not_evaluated_unavailable");
    }

    #[test]
    fn dropped_duplicated_and_classification_mismatched_keys_fail_eqv02_before_numeric_comparison()
    {
        let policy = NumericalPolicy::default_policy();
        let base_r = route(
            "cpu_seq",
            ExecutionPathKind::CpuSequential,
            ExecutionPathKind::CpuSequential,
        );
        let par_r = route(
            "cpu_par",
            ExecutionPathKind::CpuRayonParallel,
            ExecutionPathKind::CpuRayonParallel,
        );
        let base_obs = vec![
            obs("P001", 21, 1, "account_value", 100.0),
            obs("P002", 3, 1, "account_value", 200.0),
        ];

        // Dropped P002
        let dropped = vec![obs("P001", 21, 1, "account_value", 100.0)];
        let cmp_drop = compare_execution_paths(
            "cpu_seq",
            &base_obs,
            &par_r,
            &dropped,
            EquivalenceComparisonMode::BitIdenticalF64,
            &policy,
        )
        .unwrap();
        assert!(!cmp_drop.coverage.exact_bijection);
        assert_eq!(cmp_drop.matched_evaluated, 0);
        assert_eq!(cmp_drop.first_divergence.unwrap().key.contract_id, "P002");

        // Duplicated P001
        let dup = vec![
            obs("P001", 21, 1, "account_value", 100.0),
            obs("P001", 21, 1, "account_value", 100.0),
        ];
        let cmp_dup = compare_execution_paths(
            "cpu_seq",
            &base_obs,
            &par_r,
            &dup,
            EquivalenceComparisonMode::BitIdenticalF64,
            &policy,
        )
        .unwrap();
        assert!(!cmp_dup.coverage.duplicate_keys_candidate.is_empty());
        assert_eq!(cmp_dup.matched_evaluated, 0);

        // Wrong classification (e.g. wrong hedge curve binding)
        let mut wrong_cls = base_obs.clone();
        wrong_cls[0].classification = Some("curve_set_B".to_string());
        let rep_cls = evaluate_execution_equivalence(
            &base_r,
            &base_obs,
            &[(
                &par_r,
                &wrong_cls,
                EquivalenceComparisonMode::BitIdenticalF64,
            )],
            &[],
            &policy,
        )
        .unwrap();
        assert!(!rep_cls.eqv02_passed);
        assert!(!rep_cls.all_passed());
        assert_eq!(rep_cls.comparisons[0].matched_evaluated, 0);
    }

    #[test]
    fn injected_single_value_divergence_pinpoints_deterministic_first_divergence_regardless_of_slice_order()
     {
        let policy = NumericalPolicy::default_policy();
        let base_r = route(
            "cpu_seq",
            ExecutionPathKind::CpuSequential,
            ExecutionPathKind::CpuSequential,
        );
        let cand_r = route(
            "cpu_b",
            ExecutionPathKind::CpuRayonParallel,
            ExecutionPathKind::CpuRayonParallel,
        );
        let base_obs = vec![
            obs("P001", 3, 1, "statutory_reserve", 1000.0),
            obs("P002", 8, 1, "statutory_reserve", 2000.0),
            obs("P003", 21, 1, "statutory_reserve", 3000.0),
        ];
        // Both P002 and P003 perturbed, presented reversed: canonical first divergence MUST be P002.
        let mut cand_obs = vec![
            base_obs[2].clone(),
            base_obs[1].clone(),
            base_obs[0].clone(),
        ];
        cand_obs[0].value += 0.5;
        cand_obs[1].value += 0.25;

        let report = evaluate_execution_equivalence(
            &base_r,
            &base_obs,
            &[(
                &cand_r,
                &cand_obs,
                EquivalenceComparisonMode::BitIdenticalF64,
            )],
            &[],
            &policy,
        )
        .unwrap();
        assert!(report.eqv02_passed);
        assert!(!report.eqv03_passed);
        let fd = report.first_divergence.expect("first divergence recorded");
        assert_eq!(fd.key.contract_id, "P002");
        assert_eq!(fd.key.scenario_index, 8);
    }

    #[test]
    fn cpu_fallback_for_requested_gpu_route_is_refused_and_never_counts_as_gpu_pass() {
        let policy = NumericalPolicy::default_policy();
        let base_r = route(
            "cpu_seq",
            ExecutionPathKind::CpuSequential,
            ExecutionPathKind::CpuSequential,
        );
        // Requested GPU, actually executed CPU fallback -> even 0-ULP identical values MUST fail!
        let mut spoofed_gpu = route(
            "gpu_req",
            ExecutionPathKind::GpuWgpuF32,
            ExecutionPathKind::CpuSequential,
        );
        spoofed_gpu.accelerator_available = false;
        let observations = vec![obs("P001", 1, 1, "gpu_f32_reserve", 5000.0)];

        let report = evaluate_execution_equivalence(
            &base_r,
            &observations,
            &[(
                &spoofed_gpu,
                &observations,
                EquivalenceComparisonMode::NumericalPolicyMetric,
            )],
            &[ExecutionPathKind::GpuWgpuF32],
            &policy,
        )
        .unwrap();
        assert!(!report.eqv03_passed);
        assert!(report.comparisons[0].fallback_refused);
        assert!(!report.comparisons[0].passed);
        assert_eq!(report.coverage_gaps[0].status, "fallback_refused");
    }

    #[test]
    fn numerical_policy_metric_mode_passes_within_tolerance_and_rejects_nonfinite_and_unknown_metric()
     {
        let policy = NumericalPolicy::default_policy();
        let base_r = route(
            "cpu_seq",
            ExecutionPathKind::CpuSequential,
            ExecutionPathKind::CpuSequential,
        );
        let mut gpu_r = route(
            "gpu_ok",
            ExecutionPathKind::GpuWgpuF32,
            ExecutionPathKind::GpuWgpuF32,
        );
        gpu_r.accelerator_available = true;
        gpu_r.kernel_id = Some("va_indexed".to_string());
        gpu_r.model_tier = Some("simplified_kernel".to_string());

        let b_ok = vec![obs("P001", 1, 1, "gpu_f32_reserve", 1000.0)];
        let c_ok = vec![obs("P001", 1, 1, "gpu_f32_reserve", 1000.05)];
        let pass = evaluate_execution_equivalence(
            &base_r,
            &b_ok,
            &[(
                &gpu_r,
                &c_ok,
                EquivalenceComparisonMode::NumericalPolicyMetric,
            )],
            &[ExecutionPathKind::GpuWgpuF32],
            &policy,
        )
        .unwrap();
        assert!(pass.all_passed());
        assert!(pass.coverage_gaps.is_empty());

        let c_nan = vec![obs("P001", 1, 1, "gpu_f32_reserve", f64::NAN)];
        let fail_nan = evaluate_execution_equivalence(
            &base_r,
            &b_ok,
            &[(
                &gpu_r,
                &c_nan,
                EquivalenceComparisonMode::NumericalPolicyMetric,
            )],
            &[],
            &policy,
        )
        .unwrap();
        assert!(!fail_nan.eqv03_passed);

        let b_unk = vec![obs("P001", 1, 1, "unknown_metric", 1.0)];
        let err = evaluate_execution_equivalence(
            &base_r,
            &b_unk,
            &[(
                &gpu_r,
                &b_unk,
                EquivalenceComparisonMode::NumericalPolicyMetric,
            )],
            &[],
            &policy,
        )
        .expect_err("unknown metric rejected");
        assert!(err.contains("unknown_metric"));
    }

    #[test]
    fn missing_equivalence_evidence_forces_not_evaluated_and_blocked() {
        let cat = ControlCatalog::try_new("2026.12.7-test", equivalence_control_definitions())
            .expect("valid catalog");
        let mut inputs = BTreeMap::new();
        for def in &cat.controls {
            inputs.insert(
                def.control_id.clone(),
                ControlCheckInput::Evaluate(ControlOutcome::Passed),
            );
        }
        let report = cat.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(report.summary.not_evaluated_required_count, 2);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &report, None),
            PublicationStatus::Blocked
        );
    }
}
