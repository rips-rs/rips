//! Pure valuation assurance family rollups, 7-axis control exception
//! normalization/filtering, evidence-store availability gating, and immutable
//! corrective rerun linkage (`spec/assurance-portal/`, `#649` AUD-01..03).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlEvaluationReport, ControlFrequency,
    ControlOutcome, ControlScope, ControlSeverity, ControlSummaryMetrics, ProductApplicability,
    PublicationStatus, ResultQuality,
};
use super::manifest::sha256_hex;

pub const ASSURANCE_EVIDENCE_KEY: &str = "assurance_evidence_summary";
pub const ASSURANCE_FORMAT_VERSION: &str = "v1";
pub const MAX_STORED_ASSURANCE_EXCEPTIONS: usize = 512;

/// Canonical control family grouping derived deterministically from a control ID prefix (`AUD-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlFamily {
    Cfg,
    Ctl,
    Qlt,
    Asm,
    Val,
    Num,
    Pop,
    Av,
    Rei,
    Rsv,
    Ast,
    Acc,
    Ref,
    Eqv,
    Prop,
    Meta,
    Rep,
    Cmp,
    Mov,
    Aud,
    Other,
}

impl ControlFamily {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cfg => "cfg",
            Self::Ctl => "ctl",
            Self::Qlt => "qlt",
            Self::Asm => "asm",
            Self::Val => "val",
            Self::Num => "num",
            Self::Pop => "pop",
            Self::Av => "av",
            Self::Rei => "rei",
            Self::Rsv => "rsv",
            Self::Ast => "ast",
            Self::Acc => "acc",
            Self::Ref => "ref",
            Self::Eqv => "eqv",
            Self::Prop => "prop",
            Self::Meta => "meta",
            Self::Rep => "rep",
            Self::Cmp => "cmp",
            Self::Mov => "mov",
            Self::Aud => "aud",
            Self::Other => "other",
        }
    }

    pub fn from_control_id(control_id: &str) -> Self {
        let prefix = control_id
            .split('-')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        match prefix.as_str() {
            "CFG" => Self::Cfg,
            "CTL" => Self::Ctl,
            "QLT" => Self::Qlt,
            "ASM" => Self::Asm,
            "VAL" => Self::Val,
            "NUM" => Self::Num,
            "POP" => Self::Pop,
            "AV" => Self::Av,
            "REI" => Self::Rei,
            "RSV" => Self::Rsv,
            "AST" => Self::Ast,
            "ACC" => Self::Acc,
            "REF" => Self::Ref,
            "EQV" => Self::Eqv,
            "PROP" => Self::Prop,
            "META" => Self::Meta,
            "REP" => Self::Rep,
            "CMP" => Self::Cmp,
            "MOV" => Self::Mov,
            "AUD" => Self::Aud,
            _ => Self::Other,
        }
    }

    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cfg" => Ok(Self::Cfg),
            "ctl" => Ok(Self::Ctl),
            "qlt" => Ok(Self::Qlt),
            "asm" => Ok(Self::Asm),
            "val" => Ok(Self::Val),
            "num" => Ok(Self::Num),
            "pop" => Ok(Self::Pop),
            "av" => Ok(Self::Av),
            "rei" => Ok(Self::Rei),
            "rsv" => Ok(Self::Rsv),
            "ast" => Ok(Self::Ast),
            "acc" => Ok(Self::Acc),
            "ref" => Ok(Self::Ref),
            "eqv" => Ok(Self::Eqv),
            "prop" => Ok(Self::Prop),
            "meta" => Ok(Self::Meta),
            "rep" => Ok(Self::Rep),
            "cmp" => Ok(Self::Cmp),
            "mov" => Ok(Self::Mov),
            "aud" => Ok(Self::Aud),
            "other" => Ok(Self::Other),
            other => Err(format!("unknown control family '{other}'")),
        }
    }

    /// Default sampling population associated with a control family (`AUD-01`, `REQ-101`).
    pub const fn default_sampling_scope(self) -> SamplingScope {
        match self {
            Self::Ref => SamplingScope::ReferenceSuite,
            Self::Prop => SamplingScope::SeededPropertySample,
            Self::Ast | Self::Acc => SamplingScope::BlockUniverse,
            Self::Pop | Self::Av | Self::Rei | Self::Rsv => SamplingScope::ContractUniverse,
            Self::Cmp => SamplingScope::ComparisonPair,
            Self::Mov => SamplingScope::MovementBridge,
            Self::Aud => SamplingScope::AssuranceExport,
            _ => SamplingScope::FullPortfolio,
        }
    }
}

/// Explicit sampling scope label attached to each family summary (`AUD-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplingScope {
    FullPortfolio,
    BlockUniverse,
    ContractUniverse,
    ReferenceSuite,
    SeededPropertySample,
    ComparisonPair,
    MovementBridge,
    AssuranceExport,
}

impl SamplingScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FullPortfolio => "full_portfolio",
            Self::BlockUniverse => "block_universe",
            Self::ContractUniverse => "contract_universe",
            Self::ReferenceSuite => "reference_suite",
            Self::SeededPropertySample => "seeded_property_sample",
            Self::ComparisonPair => "comparison_pair",
            Self::MovementBridge => "movement_bridge",
            Self::AssuranceExport => "assurance_export",
        }
    }
}

/// Per-control-family rollup separating checks, observations, and affected policies (`AUD-01`, `REQ-101`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlFamilySummary {
    pub family: ControlFamily,
    pub sampling_scope: SamplingScope,
    pub expected_count: usize,
    pub passed_count: usize,
    pub warning_count: usize,
    pub failed_count: usize,
    pub not_applicable_count: usize,
    pub not_evaluated_count: usize,
    pub applicable_count: usize,
    pub executed_applicable_count: usize,
    pub checks_count: usize,
    pub observations_count: usize,
    pub affected_policy_count: usize,
    pub passed_of_total_ratio: f64,
    pub executed_of_applicable_ratio: f64,
}

/// Severity classification on normalized exception rows (`AUD-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssuranceExceptionSeverity {
    Critical,
    Error,
    RequiredFailure,
    MissingEvidence,
    Warning,
}

impl AssuranceExceptionSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Error => "error",
            Self::RequiredFailure => "required_failure",
            Self::MissingEvidence => "missing_evidence",
            Self::Warning => "warning",
        }
    }

    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "critical" => Ok(Self::Critical),
            "error" => Ok(Self::Error),
            "required_failure" | "failed" => Ok(Self::RequiredFailure),
            "missing_evidence" | "not_evaluated" => Ok(Self::MissingEvidence),
            "warning" | "warn" => Ok(Self::Warning),
            other => Err(format!("unknown exception severity '{other}'")),
        }
    }
}

/// Normalized exception finding preserved immutably across runs and downloadable exports (`AUD-02`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssuranceExceptionRecord {
    pub exception_id: String,
    pub family: ControlFamily,
    pub control_id: String,
    pub severity: AssuranceExceptionSeverity,
    pub comparison_rule: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_month: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_difference: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abs_difference: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<f64>,
    pub source_evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_reference: Option<String>,
}

/// Multi-axis exception filter matching severity, control, basis, block, scenario, contract, and period (`AUD-02`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssuranceFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<AssuranceExceptionSeverity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<ControlFamily>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_month: Option<u32>,
}

impl AssuranceFilter {
    pub fn matches(&self, rec: &AssuranceExceptionRecord) -> bool {
        if let Some(sev) = self.severity
            && rec.severity != sev
        {
            return false;
        }
        if let Some(fam) = self.family
            && rec.family != fam
        {
            return false;
        }
        if let Some(ref cid) = self.control_id
            && !rec.control_id.eq_ignore_ascii_case(cid.trim())
        {
            return false;
        }
        if let Some(ref basis) = self.basis
            && rec.basis.as_deref() != Some(basis.trim())
        {
            return false;
        }
        if let Some(ref blk) = self.block_id
            && rec.block_id.as_deref() != Some(blk.trim())
        {
            return false;
        }
        if let Some(scen) = self.scenario_index
            && rec.scenario_index != Some(scen)
        {
            return false;
        }
        if let Some(ref pid) = self.policy_id
            && rec.policy_id.as_deref() != Some(pid.trim())
        {
            return false;
        }
        if let Some(month) = self.period_month
            && rec.period_month != Some(month)
        {
            return false;
        }
        true
    }
}

/// Filter `exceptions` using AND-combined criteria without dropping matching repeats (`AUD-02`).
pub fn filter_assurance_exceptions<'a>(
    exceptions: &'a [AssuranceExceptionRecord],
    filter: &AssuranceFilter,
) -> Vec<&'a AssuranceExceptionRecord> {
    exceptions.iter().filter(|r| filter.matches(r)).collect()
}

/// Backing store classification for evidence health probes (`AUD-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStoreKind {
    ManifestStore,
    ReplayBundleStore,
    TraceStore,
    LedgerStore,
    Custom,
}

impl EvidenceStoreKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManifestStore => "manifest_store",
            Self::ReplayBundleStore => "replay_store",
            Self::TraceStore => "trace_store",
            Self::LedgerStore => "ledger_store",
            Self::Custom => "custom",
        }
    }

    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "manifest" | "manifest_store" => Ok(Self::ManifestStore),
            "replay" | "replay_store" | "replay_bundle_store" => Ok(Self::ReplayBundleStore),
            "trace" | "trace_store" | "clickhouse" => Ok(Self::TraceStore),
            "ledger" | "ledger_store" | "postgres" => Ok(Self::LedgerStore),
            "custom" => Ok(Self::Custom),
            other => Err(format!("unknown evidence store kind '{other}'")),
        }
    }
}

/// Explicit availability status of an evidence store (`AUD-03`, `REQ-301`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreAvailability {
    Available,
    Unavailable,
    RetrievalFailed,
    MissingRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceStoreStatus {
    pub store: EvidenceStoreKind,
    pub store_name: String,
    pub required: bool,
    pub status: StoreAvailability,
    pub detail: String,
}

impl EvidenceStoreStatus {
    pub const fn is_healthy(&self) -> bool {
        !self.required || matches!(self.status, StoreAvailability::Available)
    }
}

/// Append-only link connecting an immutable failing run and a corrective rerun (`AUD-03`, `REQ-301`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorrectiveRerunLink {
    pub original_run_id: String,
    pub corrective_run_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_control_ids: Vec<String>,
    pub rationale: String,
    pub linked_at_utc: String,
}

/// Input arguments for assembling and gating an immutable [`AssuranceEvidenceSummary`].
pub struct AssuranceSummaryInput<'a> {
    pub assurance_id: String,
    pub run_id: String,
    pub manifest_sha256: String,
    pub job_status: String,
    pub result_quality: ResultQuality,
    pub publication_status: PublicationStatus,
    pub control_report: &'a ControlEvaluationReport,
    pub family_observations: &'a BTreeMap<ControlFamily, usize>,
    pub exceptions: Vec<AssuranceExceptionRecord>,
    pub evidence_stores: Vec<EvidenceStoreStatus>,
    pub corrective_links: Vec<CorrectiveRerunLink>,
    pub replay_bundle_digest: Option<String>,
}

/// Immutable, digest-signed run assurance evidence summary (`AUD-01..03`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssuranceEvidenceSummary {
    pub format_version: String,
    pub assurance_id: String,
    pub run_id: String,
    pub manifest_sha256: String,
    pub job_status: String,
    pub result_quality: ResultQuality,
    pub publication_status: PublicationStatus,
    pub catalog_version: String,
    pub catalog_hash: String,
    pub portfolio_totals: ControlSummaryMetrics,
    pub checks_count: usize,
    pub observations_count: usize,
    pub affected_policy_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub family_summaries: Vec<ControlFamilySummary>,
    pub total_exception_count: usize,
    pub truncated_exception_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<AssuranceExceptionRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_stores: Vec<EvidenceStoreStatus>,
    pub has_unavailable_required_store: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corrective_links: Vec<CorrectiveRerunLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_bundle_digest: Option<String>,
    pub summary_digest: String,
    pub aud01_passed: bool,
    pub aud02_passed: bool,
    pub aud03_passed: bool,
    pub detail: String,
}

#[derive(Serialize)]
struct AssuranceDigestPayload<'a> {
    format_version: &'a str,
    assurance_id: &'a str,
    run_id: &'a str,
    manifest_sha256: &'a str,
    job_status: &'a str,
    result_quality: ResultQuality,
    publication_status: PublicationStatus,
    catalog_version: &'a str,
    catalog_hash: &'a str,
    checks_count: usize,
    observations_count: usize,
    affected_policy_count: usize,
    family_summaries: &'a [ControlFamilySummary],
    total_exception_count: usize,
    exceptions: &'a [AssuranceExceptionRecord],
    evidence_stores: &'a [EvidenceStoreStatus],
    corrective_links: &'a [CorrectiveRerunLink],
    replay_bundle_digest: &'a Option<String>,
}

impl AssuranceEvidenceSummary {
    pub const fn all_passed(&self) -> bool {
        self.aud01_passed && self.aud02_passed && self.aud03_passed
    }

    pub fn compute_digest(&self) -> String {
        let payload = AssuranceDigestPayload {
            format_version: &self.format_version,
            assurance_id: &self.assurance_id,
            run_id: &self.run_id,
            manifest_sha256: &self.manifest_sha256,
            job_status: &self.job_status,
            result_quality: self.result_quality,
            publication_status: self.publication_status,
            catalog_version: &self.catalog_version,
            catalog_hash: &self.catalog_hash,
            checks_count: self.checks_count,
            observations_count: self.observations_count,
            affected_policy_count: self.affected_policy_count,
            family_summaries: &self.family_summaries,
            total_exception_count: self.total_exception_count,
            exceptions: &self.exceptions,
            evidence_stores: &self.evidence_stores,
            corrective_links: &self.corrective_links,
            replay_bundle_digest: &self.replay_bundle_digest,
        };
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        sha256_hex(&bytes)
    }

    pub fn verify_digest(&self) -> bool {
        !self.summary_digest.is_empty() && self.compute_digest() == self.summary_digest
    }
}

fn check_opt_finite(v: Option<f64>) -> bool {
    v.is_none_or(f64::is_finite)
}

/// Assemble and verify an immutable [`AssuranceEvidenceSummary`] (`AUD-01..03`).
pub fn evaluate_assurance_summary(input: AssuranceSummaryInput<'_>) -> AssuranceEvidenceSummary {
    let mut aud01_ok = true;
    let mut aud02_ok = true;
    let mut aud03_ok = true;
    let mut errors: Vec<String> = Vec::new();

    if input.assurance_id.trim().is_empty()
        || input.run_id.trim().is_empty()
        || input.job_status.trim().is_empty()
    {
        aud01_ok = false;
        errors.push("assurance_id, run_id, and job_status must be non-empty".to_string());
    }
    if input.manifest_sha256.trim().is_empty() {
        aud03_ok = false;
        errors.push("manifest_sha256 must be non-empty to tie export to immutable run".to_string());
    }

    let mut exceptions = input.exceptions;
    exceptions.sort_by(|a, b| {
        a.family
            .cmp(&b.family)
            .then_with(|| a.control_id.cmp(&b.control_id))
            .then_with(|| a.severity.cmp(&b.severity))
            .then_with(|| a.block_id.cmp(&b.block_id))
            .then_with(|| a.basis.cmp(&b.basis))
            .then_with(|| a.scenario_index.cmp(&b.scenario_index))
            .then_with(|| a.period_month.cmp(&b.period_month))
            .then_with(|| a.policy_id.cmp(&b.policy_id))
            .then_with(|| a.exception_id.cmp(&b.exception_id))
    });

    let mut family_exception_counts: BTreeMap<ControlFamily, usize> = BTreeMap::new();
    let mut family_policies: BTreeMap<ControlFamily, BTreeSet<String>> = BTreeMap::new();
    let mut all_policies: BTreeSet<String> = BTreeSet::new();

    for exc in &exceptions {
        *family_exception_counts.entry(exc.family).or_insert(0) += 1;
        if let Some(ref pid) = exc.policy_id {
            let trimmed = pid.trim();
            if !trimmed.is_empty() {
                family_policies
                    .entry(exc.family)
                    .or_default()
                    .insert(trimmed.to_string());
                all_policies.insert(trimmed.to_string());
            }
        }
        if exc.control_id.trim().is_empty()
            || exc.comparison_rule.trim().is_empty()
            || exc.source_evidence.trim().is_empty()
        {
            aud02_ok = false;
            errors.push(format!(
                "exception '{}' missing control_id, comparison_rule, or source_evidence",
                exc.exception_id
            ));
        }
        if !check_opt_finite(exc.expected)
            || !check_opt_finite(exc.actual)
            || !check_opt_finite(exc.signed_difference)
            || !check_opt_finite(exc.abs_difference)
            || !check_opt_finite(exc.tolerance)
        {
            aud02_ok = false;
            errors.push(format!(
                "exception '{}' contains non-finite numeric measurement",
                exc.exception_id
            ));
        }
    }

    #[derive(Default)]
    struct FamAcc {
        expected: usize,
        passed: usize,
        warning: usize,
        failed: usize,
        na: usize,
        not_eval: usize,
    }
    let mut by_family: BTreeMap<ControlFamily, FamAcc> = BTreeMap::new();
    for eval in &input.control_report.evaluations {
        let fam = ControlFamily::from_control_id(&eval.control_id);
        let acc = by_family.entry(fam).or_default();
        acc.expected += 1;
        match &eval.outcome {
            ControlOutcome::Passed => acc.passed += 1,
            ControlOutcome::Warning { .. } => acc.warning += 1,
            ControlOutcome::Failed { .. } => acc.failed += 1,
            ControlOutcome::NotApplicable { .. } => acc.na += 1,
            ControlOutcome::NotEvaluated { .. } => acc.not_eval += 1,
        }
    }

    let mut sum_expected = 0usize;
    let mut sum_passed = 0usize;
    let mut sum_warning = 0usize;
    let mut sum_failed = 0usize;
    let mut sum_na = 0usize;
    let mut sum_not_eval = 0usize;
    let mut total_observations = 0usize;
    let mut family_summaries = Vec::with_capacity(by_family.len());

    for (fam, acc) in by_family {
        sum_expected += acc.expected;
        sum_passed += acc.passed;
        sum_warning += acc.warning;
        sum_failed += acc.failed;
        sum_na += acc.na;
        sum_not_eval += acc.not_eval;

        let applicable = acc.expected.saturating_sub(acc.na);
        let executed_applicable = applicable.saturating_sub(acc.not_eval);
        let explicit_obs = input.family_observations.get(&fam).copied().unwrap_or(0);
        let exc_obs = family_exception_counts.get(&fam).copied().unwrap_or(0);
        let observations_count = explicit_obs.max(exc_obs).max(applicable);
        total_observations += observations_count;
        let affected_policy_count = family_policies.get(&fam).map_or(0, BTreeSet::len);

        family_summaries.push(ControlFamilySummary {
            family: fam,
            sampling_scope: fam.default_sampling_scope(),
            expected_count: acc.expected,
            passed_count: acc.passed,
            warning_count: acc.warning,
            failed_count: acc.failed,
            not_applicable_count: acc.na,
            not_evaluated_count: acc.not_eval,
            applicable_count: applicable,
            executed_applicable_count: executed_applicable,
            checks_count: acc.expected,
            observations_count,
            affected_policy_count,
            passed_of_total_ratio: if acc.expected > 0 {
                acc.passed as f64 / acc.expected as f64
            } else {
                0.0
            },
            executed_of_applicable_ratio: if applicable > 0 {
                executed_applicable as f64 / applicable as f64
            } else {
                0.0
            },
        });
    }

    let reported_sum = &input.control_report.summary;
    if sum_expected != reported_sum.total_due
        || sum_passed != reported_sum.passed_count
        || sum_warning != reported_sum.warning_count
        || sum_failed != reported_sum.failed_count
        || sum_na != reported_sum.not_applicable_count
        || sum_not_eval != reported_sum.not_evaluated_count
    {
        aud01_ok = false;
        errors.push("family rollup counts do not match control_report.summary totals".to_string());
    }

    for link in &input.corrective_links {
        if link.original_run_id.trim().is_empty()
            || link.corrective_run_id.trim().is_empty()
            || link.original_run_id == link.corrective_run_id
            || link.rationale.trim().is_empty()
        {
            aud03_ok = false;
            errors.push(
                "invalid corrective rerun link (empty id, self-link, or empty rationale)"
                    .to_string(),
            );
        }
    }

    let mut unavailable_stores = Vec::new();
    for st in &input.evidence_stores {
        if !st.is_healthy() {
            unavailable_stores.push(format!("{}:{}", st.store_name, st.detail));
        }
    }
    let has_unavailable_required_store = !unavailable_stores.is_empty();
    let mut effective_pub = input.publication_status;
    if has_unavailable_required_store {
        aud03_ok = false;
        effective_pub = PublicationStatus::Blocked;
        errors.push(format!(
            "required evidence store unavailable/failed: {}",
            unavailable_stores.join("; ")
        ));
    }

    let total_exception_count = exceptions.len();
    let truncated_exception_count =
        total_exception_count.saturating_sub(MAX_STORED_ASSURANCE_EXCEPTIONS);
    if exceptions.len() > MAX_STORED_ASSURANCE_EXCEPTIONS {
        exceptions.truncate(MAX_STORED_ASSURANCE_EXCEPTIONS);
    }

    let detail = if errors.is_empty() {
        format!(
            "assurance summary verified across {} control families ({} checks, {} exceptions, stores healthy)",
            family_summaries.len(),
            sum_expected,
            total_exception_count
        )
    } else {
        errors.join("; ")
    };

    let mut summary = AssuranceEvidenceSummary {
        format_version: ASSURANCE_FORMAT_VERSION.to_string(),
        assurance_id: input.assurance_id,
        run_id: input.run_id,
        manifest_sha256: input.manifest_sha256,
        job_status: input.job_status,
        result_quality: input.result_quality,
        publication_status: effective_pub,
        catalog_version: input.control_report.catalog_version.clone(),
        catalog_hash: input.control_report.catalog_hash.clone(),
        portfolio_totals: reported_sum.clone(),
        checks_count: sum_expected,
        observations_count: total_observations,
        affected_policy_count: all_policies.len(),
        family_summaries,
        total_exception_count,
        truncated_exception_count,
        exceptions,
        evidence_stores: input.evidence_stores,
        has_unavailable_required_store,
        corrective_links: input.corrective_links,
        replay_bundle_digest: input.replay_bundle_digest,
        summary_digest: String::new(),
        aud01_passed: aud01_ok,
        aud02_passed: aud02_ok,
        aud03_passed: aud03_ok,
        detail,
    };
    summary.summary_digest = summary.compute_digest();
    summary
}

/// Control catalog definitions `AUD-01..03` for `ControlCatalog v2026.12.18` (`#649`).
pub fn assurance_control_definitions() -> Vec<ControlDefinition> {
    let rows: [(&str, &str, &str); 3] = [
        (
            "AUD-01",
            "Display job status, result quality, publication decision, catalog version/hash, and family counts separating checks, observations, and affected policies with explicit sampling scopes and denominators",
            "family_totals == control_report.summary && sampling_scope_and_denominators_labeled",
        ),
        (
            "AUD-02",
            "Support 7-axis filtering across exceptions exposing rule, expected, actual, signed/abs diffs, tolerance, source evidence, and replay reference under access restrictions",
            "all_exceptions_complete_and_finite && multi_axis_filterable && access_controls_enforced",
        ),
        (
            "AUD-03",
            "Export downloadable immutable evidence summary tied to manifest digest, link corrective reruns without mutating original findings, surface unavailable stores, and block clean pass on retrieval failure",
            "manifest_sha256_bound && summary_digest_valid && required_evidence_stores_available",
        ),
    ];

    rows.into_iter()
        .map(
            |(control_id, business_purpose, comparison_rule)| ControlDefinition {
                control_id: control_id.to_string(),
                owner_role: "valuation_assurance".to_string(),
                business_purpose: business_purpose.to_string(),
                applicable_products: ProductApplicability::All,
                applicable_bases: BasisApplicability::All,
                scope: ControlScope::Run,
                frequency: ControlFrequency::PostPersistence,
                severity: ControlSeverity::Required,
                comparison_rule: comparison_rule.to_string(),
                required_evidence: vec![ASSURANCE_EVIDENCE_KEY.to_string()],
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{
        ControlCatalog, ControlCheckInput, ControlEvaluationRecord, EvidenceBag,
        derive_publication_status,
    };

    fn sample_report(rsv_outcome: ControlOutcome) -> ControlEvaluationReport {
        ControlEvaluationReport {
            catalog_version: "2026.12.18".to_string(),
            catalog_hash: "hash18".to_string(),
            summary: ControlSummaryMetrics {
                total_due: 3,
                passed_count: if matches!(rsv_outcome, ControlOutcome::Passed) {
                    3
                } else {
                    2
                },
                failed_count: if matches!(rsv_outcome, ControlOutcome::Failed { .. }) {
                    1
                } else {
                    0
                },
                warning_count: 0,
                not_applicable_count: 0,
                not_evaluated_count: 0,
                failed_required_count: if matches!(rsv_outcome, ControlOutcome::Failed { .. }) {
                    1
                } else {
                    0
                },
                not_evaluated_required_count: 0,
                applicable_count: 3,
                executed_applicable_count: 3,
                passed_of_total_ratio: if matches!(rsv_outcome, ControlOutcome::Passed) {
                    1.0
                } else {
                    2.0 / 3.0
                },
                executed_of_applicable_ratio: 1.0,
            },
            advisory_disclosures: Vec::new(),
            evaluations: vec![
                ControlEvaluationRecord {
                    control_id: "QLT-01".into(),
                    owner_role: "valuation_actuary".into(),
                    severity: ControlSeverity::Required,
                    scope: ControlScope::Run,
                    frequency: ControlFrequency::EndOfRun,
                    comparison_rule: "qlt".into(),
                    required_evidence: vec!["ev".into()],
                    missing_evidence: Vec::new(),
                    outcome: ControlOutcome::Passed,
                },
                ControlEvaluationRecord {
                    control_id: "RSV-02".into(),
                    owner_role: "valuation_actuary".into(),
                    severity: ControlSeverity::Required,
                    scope: ControlScope::Block,
                    frequency: ControlFrequency::EndOfRun,
                    comparison_rule: "rsv_02_rule".into(),
                    required_evidence: vec!["ev".into()],
                    missing_evidence: Vec::new(),
                    outcome: rsv_outcome,
                },
                ControlEvaluationRecord {
                    control_id: "AUD-01".into(),
                    owner_role: "valuation_assurance".into(),
                    severity: ControlSeverity::Required,
                    scope: ControlScope::Run,
                    frequency: ControlFrequency::PostPersistence,
                    comparison_rule: "aud".into(),
                    required_evidence: vec![ASSURANCE_EVIDENCE_KEY.into()],
                    missing_evidence: Vec::new(),
                    outcome: ControlOutcome::Passed,
                },
            ],
        }
    }

    #[test]
    fn clean_summary_matches_totals_and_separates_cardinalities() {
        let rep = sample_report(ControlOutcome::Passed);
        let obs = BTreeMap::from([(ControlFamily::Rsv, 40usize), (ControlFamily::Qlt, 12usize)]);
        let summary = evaluate_assurance_summary(AssuranceSummaryInput {
            assurance_id: "aud-clean".into(),
            run_id: "run-clean".into(),
            manifest_sha256: "abc123def".into(),
            job_status: "completed".into(),
            result_quality: ResultQuality::Completed,
            publication_status: PublicationStatus::Eligible,
            control_report: &rep,
            family_observations: &obs,
            exceptions: Vec::new(),
            evidence_stores: vec![EvidenceStoreStatus {
                store: EvidenceStoreKind::ManifestStore,
                store_name: "runs_dir".into(),
                required: true,
                status: StoreAvailability::Available,
                detail: "ok".into(),
            }],
            corrective_links: Vec::new(),
            replay_bundle_digest: Some("bundle-sha".into()),
        });

        assert!(summary.all_passed());
        assert!(summary.verify_digest());
        assert_eq!(summary.checks_count, 3);
        assert_eq!(summary.observations_count, 53); // 12 + 40 + 1
        assert_eq!(summary.affected_policy_count, 0);
        let rsv = summary
            .family_summaries
            .iter()
            .find(|f| f.family == ControlFamily::Rsv)
            .unwrap();
        assert_eq!(rsv.sampling_scope, SamplingScope::ContractUniverse);
        assert_eq!(rsv.checks_count, 1);
        assert_eq!(rsv.observations_count, 40);
        assert_eq!(rsv.passed_of_total_ratio, 1.0);
    }

    #[test]
    fn two_missing_reserves_filter_cleanly_across_all_axes() {
        let rep = sample_report(ControlOutcome::Failed {
            reason: "2 missing reserves".into(),
        });
        let excs = vec![
            AssuranceExceptionRecord {
                exception_id: "exc-1".into(),
                family: ControlFamily::Rsv,
                control_id: "RSV-02".into(),
                severity: AssuranceExceptionSeverity::RequiredFailure,
                comparison_rule: "expected_reserve == produced_reserve".into(),
                message: "missing policy reserve for P101".into(),
                basis: Some("statutory".into()),
                block_id: Some("UL_STD".into()),
                scenario_index: Some(0),
                policy_id: Some("P101".into()),
                period_month: Some(6),
                expected: Some(12500.0),
                actual: Some(0.0),
                signed_difference: Some(-12500.0),
                abs_difference: Some(12500.0),
                tolerance: Some(0.01),
                source_evidence: "reserve_coverage_verification".into(),
                replay_reference: Some("run-fail:policy=P101".into()),
            },
            AssuranceExceptionRecord {
                exception_id: "exc-2".into(),
                family: ControlFamily::Rsv,
                control_id: "RSV-02".into(),
                severity: AssuranceExceptionSeverity::RequiredFailure,
                comparison_rule: "expected_reserve == produced_reserve".into(),
                message: "missing policy reserve for P202".into(),
                basis: Some("gaap".into()),
                block_id: Some("TERM_A".into()),
                scenario_index: Some(2),
                policy_id: Some("P202".into()),
                period_month: Some(12),
                expected: Some(8400.0),
                actual: Some(0.0),
                signed_difference: Some(-8400.0),
                abs_difference: Some(8400.0),
                tolerance: Some(0.01),
                source_evidence: "reserve_coverage_verification".into(),
                replay_reference: Some("run-fail:policy=P202".into()),
            },
        ];
        let summary = evaluate_assurance_summary(AssuranceSummaryInput {
            assurance_id: "aud-fail".into(),
            run_id: "run-fail".into(),
            manifest_sha256: "deadbeef".into(),
            job_status: "completed".into(),
            result_quality: ResultQuality::Incomplete,
            publication_status: PublicationStatus::Blocked,
            control_report: &rep,
            family_observations: &BTreeMap::new(),
            exceptions: excs,
            evidence_stores: Vec::new(),
            corrective_links: Vec::new(),
            replay_bundle_digest: Some("bundle-1".into()),
        });

        assert!(summary.all_passed());
        assert_eq!(summary.affected_policy_count, 2);
        let f1 = AssuranceFilter {
            control_id: Some("RSV-02".into()),
            policy_id: Some("P101".into()),
            basis: Some("statutory".into()),
            period_month: Some(6),
            ..Default::default()
        };
        let got1 = filter_assurance_exceptions(&summary.exceptions, &f1);
        assert_eq!(got1.len(), 1);
        assert_eq!(got1[0].block_id.as_deref(), Some("UL_STD"));

        let f2 = AssuranceFilter {
            scenario_index: Some(2),
            block_id: Some("TERM_A".into()),
            ..Default::default()
        };
        let got2 = filter_assurance_exceptions(&summary.exceptions, &f2);
        assert_eq!(got2.len(), 1);
        assert_eq!(got2[0].policy_id.as_deref(), Some("P202"));
    }

    #[test]
    fn unavailable_store_blocks_clean_pass_and_tamper_fails_digest() {
        let rep = sample_report(ControlOutcome::Passed);
        let mut summary = evaluate_assurance_summary(AssuranceSummaryInput {
            assurance_id: "aud-unavail".into(),
            run_id: "run-1".into(),
            manifest_sha256: "sha1".into(),
            job_status: "completed".into(),
            result_quality: ResultQuality::Completed,
            publication_status: PublicationStatus::Eligible,
            control_report: &rep,
            family_observations: &BTreeMap::new(),
            exceptions: Vec::new(),
            evidence_stores: vec![EvidenceStoreStatus {
                store: EvidenceStoreKind::ReplayBundleStore,
                store_name: "replay_store".into(),
                required: true,
                status: StoreAvailability::Unavailable,
                detail: "blob store unreachable".into(),
            }],
            corrective_links: vec![CorrectiveRerunLink {
                original_run_id: "run-1".into(),
                corrective_run_id: "run-2".into(),
                linked_control_ids: vec!["RSV-02".into()],
                rationale: "re-ran with fixed curve".into(),
                linked_at_utc: "2026-12-15T12:00:00Z".into(),
            }],
            replay_bundle_digest: None,
        });

        assert!(summary.has_unavailable_required_store);
        assert_eq!(summary.publication_status, PublicationStatus::Blocked);
        assert!(!summary.aud03_passed);
        assert!(!summary.all_passed());
        assert!(summary.verify_digest());

        summary.run_id = "tampered".into();
        assert!(!summary.verify_digest());
    }

    #[test]
    fn nonfinite_and_missing_evidence_are_refused() {
        let rep = sample_report(ControlOutcome::Passed);
        let summary = evaluate_assurance_summary(AssuranceSummaryInput {
            assurance_id: "aud-nan".into(),
            run_id: "run-nan".into(),
            manifest_sha256: "sha1".into(),
            job_status: "completed".into(),
            result_quality: ResultQuality::Completed,
            publication_status: PublicationStatus::Eligible,
            control_report: &rep,
            family_observations: &BTreeMap::new(),
            exceptions: vec![AssuranceExceptionRecord {
                exception_id: "e1".into(),
                family: ControlFamily::Num,
                control_id: "NUM-01".into(),
                severity: AssuranceExceptionSeverity::Error,
                comparison_rule: "".into(),
                message: "nan".into(),
                basis: None,
                block_id: None,
                scenario_index: None,
                policy_id: None,
                period_month: None,
                expected: Some(f64::NAN),
                actual: None,
                signed_difference: None,
                abs_difference: None,
                tolerance: None,
                source_evidence: "num".into(),
                replay_reference: None,
            }],
            evidence_stores: Vec::new(),
            corrective_links: Vec::new(),
            replay_bundle_digest: None,
        });
        assert!(!summary.aud02_passed);

        let aud_cat =
            ControlCatalog::try_new("2026.12.18-test", assurance_control_definitions()).unwrap();
        assert_eq!(aud_cat.controls.len(), 3);
        let inputs: BTreeMap<String, ControlCheckInput> = aud_cat
            .controls
            .iter()
            .map(|c| {
                (
                    c.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        let report = aud_cat.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &report, None),
            PublicationStatus::Blocked
        );

        // ControlCatalog::current() activates AUD-01..03 in v2026.12.18 and OPS-01..03 in v2026.12.19 (61 controls).
        assert_eq!(ControlCatalog::current().catalog_version, "2026.12.19");
        assert_eq!(ControlCatalog::current().controls.len(), 61);
    }
}
