//! Pure valuation assurance control catalog, coverage ledgers, and publication
//! rules (`spec/result-quality-controls/`, `#628` Track 2A, `#631` CTL, `#632` QLT).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::manifest::sha256_hex;

/// Semantic version of the built-in foundation control catalog (`CTL-01`).
pub const CURRENT_CONTROL_CATALOG_VERSION: &str = "2026.12.19";

/// Calculation completeness of a single scenario or projection run (`CTL-03`, `QLT-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultQuality {
    Completed,
    CompletedWithWarnings,
    Incomplete,
    Failed,
}

impl ResultQuality {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::CompletedWithWarnings => "completed_with_warnings",
            Self::Incomplete => "incomplete",
            Self::Failed => "failed",
        }
    }

    #[inline]
    pub fn worst(self, other: Self) -> Self {
        self.max(other)
    }

    #[inline]
    pub const fn is_complete(self) -> bool {
        matches!(self, Self::Completed | Self::CompletedWithWarnings)
    }
}

impl fmt::Display for ResultQuality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Release and books-of-record aggregation eligibility (`CTL-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationStatus {
    Eligible,
    EligibleWithDisclosures,
    ResearchOnly,
    Blocked,
}

impl PublicationStatus {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eligible => "eligible",
            Self::EligibleWithDisclosures => "eligible_with_disclosures",
            Self::ResearchOnly => "research_only",
            Self::Blocked => "blocked",
        }
    }

    #[inline]
    pub const fn allows_production_release(self) -> bool {
        matches!(self, Self::Eligible | Self::EligibleWithDisclosures)
    }
}

impl fmt::Display for PublicationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Governed research-only exception metadata (`CTL-03`, `QLT-03`, `REQ-202`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchExceptionConfig {
    pub actor: String,
    pub reason: String,
    pub scope: String,
    pub approved_at: DateTime<Utc>,
    #[serde(default)]
    pub allow_incomplete_distributions: bool,
    #[serde(default)]
    pub allow_unsupported_assumptions: bool,
    #[serde(default)]
    pub allow_relaxed_numerical_policy: bool,
}

impl ResearchExceptionConfig {
    /// Validate that `actor`, `reason`, and `scope` are non-blank (`REQ-202`).
    pub fn validate(&self) -> Result<(), String> {
        if self.actor.trim().is_empty() {
            return Err("research_exception.actor must be non-empty".to_string());
        }
        if self.reason.trim().is_empty() {
            return Err("research_exception.reason must be non-empty".to_string());
        }
        let tokens: Vec<&str> = self
            .scope
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if tokens.is_empty() {
            return Err(
                "research_exception.scope must name 'all' or one or more control IDs".to_string(),
            );
        }
        Ok(())
    }

    /// Whether `control_id` falls within the authorized `scope` (`"all"` or an
    /// explicit comma-separated match).
    pub fn covers_control(&self, control_id: &str) -> bool {
        self.scope.split(',').map(str::trim).any(|tok| {
            tok.eq_ignore_ascii_case("all")
                || tok.eq_ignore_ascii_case(control_id)
                || (control_id == "QLT-03" && self.allow_incomplete_distributions)
                || (control_id == "ASM-03" && self.allow_unsupported_assumptions)
                || (control_id == "NUM-01" && self.allow_relaxed_numerical_policy)
        })
    }
}

/// Completeness disclosure attached when `research_exception.allow_incomplete_distributions`
/// permits research distribution reporting over a subset of scenarios (`QLT-03`, `REQ-402`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistributionCompletenessDisclosure {
    pub original_result_quality: ResultQuality,
    pub expected_scenarios: usize,
    pub included_scenarios: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_scenario_ids: Vec<u32>,
    pub effective_uniform_weight: f64,
    pub research_exception: ResearchExceptionConfig,
}

// ============================================================================
// Versioned Control Catalog & Five-State Evaluation (CTL-01, CTL-02)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlSeverity {
    Required,
    Advisory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlScope {
    Run,
    Scenario,
    Block,
    Policy,
    Basis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlFrequency {
    Preflight,
    PerScenario,
    EndOfRun,
    PostPersistence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "values", rename_all = "snake_case")]
pub enum ProductApplicability {
    All,
    Families(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "values", rename_all = "snake_case")]
pub enum BasisApplicability {
    All,
    AnyConfiguredInnerLoop,
    Specific(Vec<String>),
}

/// Immutable catalog definition for a single valuation control (`CTL-01`, `REQ-101`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlDefinition {
    pub control_id: String,
    pub owner_role: String,
    pub business_purpose: String,
    pub applicable_products: ProductApplicability,
    pub applicable_bases: BasisApplicability,
    pub scope: ControlScope,
    pub frequency: ControlFrequency,
    pub severity: ControlSeverity,
    pub comparison_rule: String,
    pub required_evidence: Vec<String>,
}

/// Five-state control evaluation outcome (`CTL-02`, `REQ-103`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ControlOutcome {
    Passed,
    Failed { reason: String },
    Warning { reason: String },
    NotApplicable { reason: String },
    NotEvaluated { reason: String },
}

/// Input supplied by an execution pipeline for one cataloged control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCheckInput {
    /// Control does not apply to the resolved run request (e.g. optional
    /// feature disabled); bypasses post-run evidence requirement and records
    /// [`ControlOutcome::NotApplicable`].
    Exclude { reason: String },
    /// Control applies and is due; required evidence presence is verified
    /// before recording the candidate outcome.
    Evaluate(ControlOutcome),
}

/// Evidence keys present for a run, used to enforce `CTL-02` / `CTL-03`
/// missing-evidence rules (`NotEvaluated { reason: "missing_evidence: ..." }`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceBag {
    present: BTreeMap<String, Option<String>>,
}

impl EvidenceBag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that evidence artifact `key` was produced and verified non-empty.
    pub fn insert(&mut self, key: impl Into<String>) {
        self.present.entry(key.into()).or_insert(None);
    }

    /// Record that evidence artifact `key` was produced alongside a brief
    /// audit summary string.
    pub fn insert_with_summary(&mut self, key: impl Into<String>, summary: impl Into<String>) {
        self.present.insert(key.into(), Some(summary.into()));
    }

    pub fn contains(&self, key: &str) -> bool {
        self.present.contains_key(key)
    }

    pub fn summary_for(&self, key: &str) -> Option<&str> {
        self.present.get(key).and_then(|v| v.as_deref())
    }
}

/// Per-control evaluation record persisted on [`ControlEvaluationReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlEvaluationRecord {
    pub control_id: String,
    pub owner_role: String,
    pub severity: ControlSeverity,
    pub scope: ControlScope,
    pub frequency: ControlFrequency,
    pub comparison_rule: String,
    pub required_evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_evidence: Vec<String>,
    pub outcome: ControlOutcome,
}

/// Dual-denominator control summary metrics (`CTL-02`, `REQ-104`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlSummaryMetrics {
    pub total_due: usize,
    pub passed_count: usize,
    pub failed_count: usize,
    pub warning_count: usize,
    pub not_applicable_count: usize,
    pub not_evaluated_count: usize,
    pub failed_required_count: usize,
    pub not_evaluated_required_count: usize,
    /// `total_due - not_applicable_count`.
    pub applicable_count: usize,
    /// `applicable_count - not_evaluated_count`.
    pub executed_applicable_count: usize,
    /// `passed_count / total_due` (`0.0` when `total_due == 0`).
    pub passed_of_total_ratio: f64,
    /// `executed_applicable_count / applicable_count` (`0.0` when `applicable_count == 0`).
    pub executed_of_applicable_ratio: f64,
}

impl ControlEvaluationReport {
    /// Validate internal structural and arithmetic consistency without binding to a catalog version.
    pub fn validate_internal(&self) -> Result<(), String> {
        if self.catalog_version.trim().is_empty() || self.catalog_hash.trim().is_empty() {
            return Err(
                "control_report catalog_version and catalog_hash must be non-empty".to_string(),
            );
        }
        if self.evaluations.is_empty() {
            return Err("control_report.evaluations must be non-empty".to_string());
        }
        let (mut seen, mut passed, mut failed, mut warn, mut na, mut ne) =
            (BTreeSet::new(), 0usize, 0usize, 0usize, 0usize, 0usize);
        let (mut failed_req, mut ne_req, mut adv_failed) = (0usize, 0usize, 0usize);
        for ev in &self.evaluations {
            if ev.control_id.trim().is_empty() || !seen.insert(ev.control_id.as_str()) {
                return Err(format!(
                    "control_report invalid or duplicate control_id '{}'",
                    ev.control_id
                ));
            }
            if !ev.missing_evidence.is_empty()
                && !matches!(ev.outcome, ControlOutcome::NotEvaluated { .. })
            {
                return Err(format!(
                    "control '{}' records missing_evidence without not_evaluated outcome",
                    ev.control_id
                ));
            }
            match &ev.outcome {
                ControlOutcome::Passed => passed += 1,
                ControlOutcome::Failed { reason } => {
                    if reason.trim().is_empty() {
                        return Err(format!(
                            "control '{}' failed reason is blank",
                            ev.control_id
                        ));
                    }
                    failed += 1;
                    if ev.severity == ControlSeverity::Required {
                        failed_req += 1;
                    } else {
                        adv_failed += 1;
                    }
                }
                ControlOutcome::Warning { reason } => {
                    if ev.severity == ControlSeverity::Required {
                        return Err(format!(
                            "required control '{}' cannot have warning outcome",
                            ev.control_id
                        ));
                    }
                    if reason.trim().is_empty() {
                        return Err(format!(
                            "control '{}' warning reason is blank",
                            ev.control_id
                        ));
                    }
                    warn += 1;
                }
                ControlOutcome::NotApplicable { reason } => {
                    if reason.trim().is_empty() {
                        return Err(format!(
                            "control '{}' not_applicable reason is blank",
                            ev.control_id
                        ));
                    }
                    na += 1;
                }
                ControlOutcome::NotEvaluated { reason } => {
                    if reason.trim().is_empty() {
                        return Err(format!(
                            "control '{}' not_evaluated reason is blank",
                            ev.control_id
                        ));
                    }
                    ne += 1;
                    if ev.severity == ControlSeverity::Required {
                        ne_req += 1;
                    }
                }
            }
        }
        if self.advisory_disclosures.len() != warn + adv_failed
            || self
                .advisory_disclosures
                .iter()
                .any(|d| d.trim().is_empty())
        {
            return Err(format!(
                "control_report.advisory_disclosures ({}) inconsistent with warnings+advisory_failed ({})",
                self.advisory_disclosures.len(),
                warn + adv_failed
            ));
        }
        let total = self.evaluations.len();
        let applicable = total.saturating_sub(na);
        let exec_app = applicable.saturating_sub(ne);
        let s = &self.summary;
        let counts = [
            ("total_due", s.total_due, total),
            ("passed_count", s.passed_count, passed),
            ("failed_count", s.failed_count, failed),
            ("warning_count", s.warning_count, warn),
            ("not_applicable_count", s.not_applicable_count, na),
            ("not_evaluated_count", s.not_evaluated_count, ne),
            ("failed_required_count", s.failed_required_count, failed_req),
            (
                "not_evaluated_required_count",
                s.not_evaluated_required_count,
                ne_req,
            ),
            ("applicable_count", s.applicable_count, applicable),
            (
                "executed_applicable_count",
                s.executed_applicable_count,
                exec_app,
            ),
        ];
        for (name, got, exp) in counts {
            if got != exp {
                return Err(format!(
                    "control_report.summary.{name}: got {got}, expected {exp}"
                ));
            }
        }
        let p_ratio = if total > 0 {
            passed as f64 / total as f64
        } else {
            0.0
        };
        let e_ratio = if applicable > 0 {
            exec_app as f64 / applicable as f64
        } else {
            0.0
        };
        for (name, got, exp) in [
            ("passed_of_total_ratio", s.passed_of_total_ratio, p_ratio),
            (
                "executed_of_applicable_ratio",
                s.executed_of_applicable_ratio,
                e_ratio,
            ),
        ] {
            if !got.is_finite() || (got - exp).abs() > 1e-9 {
                return Err(format!(
                    "control_report.summary.{name}: got {got}, expected {exp}"
                ));
            }
        }
        Ok(())
    }

    /// Validate that this report matches `catalog`'s exact version, hash, and control definitions.
    pub fn validate_against_catalog(&self, catalog: &ControlCatalog) -> Result<(), String> {
        if self.catalog_version != catalog.catalog_version
            || self.catalog_hash != catalog.catalog_hash
            || self.evaluations.len() != catalog.controls.len()
        {
            return Err(format!(
                "control_report does not match catalog {} ({})",
                catalog.catalog_version, catalog.catalog_hash
            ));
        }
        let by_id: BTreeMap<&str, &ControlEvaluationRecord> = self
            .evaluations
            .iter()
            .map(|ev| (ev.control_id.as_str(), ev))
            .collect();
        if by_id.len() != self.evaluations.len() {
            return Err("control_report.evaluations contains duplicate control_id".to_string());
        }
        for def in &catalog.controls {
            let ev = by_id
                .get(def.control_id.as_str())
                .ok_or_else(|| format!("control_report missing control '{}'", def.control_id))?;
            if ev.owner_role != def.owner_role
                || ev.severity != def.severity
                || ev.scope != def.scope
                || ev.frequency != def.frequency
                || ev.comparison_rule != def.comparison_rule
                || ev.required_evidence != def.required_evidence
            {
                return Err(format!(
                    "control '{}' metadata does not match catalog",
                    def.control_id
                ));
            }
        }
        Ok(())
    }
}

/// Complete control evaluation ledger frozen under a specific catalog version
/// (`CTL-01..03`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlEvaluationReport {
    pub catalog_version: String,
    pub catalog_hash: String,
    pub summary: ControlSummaryMetrics,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisory_disclosures: Vec<String>,
    pub evaluations: Vec<ControlEvaluationRecord>,
}

/// Versioned catalog of valuation assurance controls (`CTL-01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlCatalog {
    pub catalog_version: String,
    pub catalog_hash: String,
    pub controls: Vec<ControlDefinition>,
}

impl ControlCatalog {
    /// Construct a versioned catalog and compute its deterministic SHA-256
    /// `catalog_hash`. Panics only if `controls` contains duplicate IDs or empty
    /// `required_evidence` in a built-in definition; use [`Self::try_new`] for
    /// fallible construction.
    pub fn try_new(
        catalog_version: impl Into<String>,
        controls: Vec<ControlDefinition>,
    ) -> Result<Self, String> {
        let catalog_version = catalog_version.into();
        if catalog_version.trim().is_empty() {
            return Err("catalog_version must be non-empty".to_string());
        }
        let mut seen = BTreeSet::new();
        for def in &controls {
            if def.control_id.trim().is_empty() {
                return Err("control_id must be non-empty".to_string());
            }
            if !seen.insert(def.control_id.clone()) {
                return Err(format!(
                    "duplicate control_id '{}' in catalog",
                    def.control_id
                ));
            }
            if def.required_evidence.is_empty() {
                return Err(format!(
                    "control '{}' must declare at least one required_evidence key",
                    def.control_id
                ));
            }
        }

        #[derive(Serialize)]
        struct HashPayload<'a> {
            catalog_version: &'a str,
            controls: &'a [ControlDefinition],
        }
        let canonical = serde_json::to_vec(&HashPayload {
            catalog_version: &catalog_version,
            controls: &controls,
        })
        .map_err(|e| format!("serialize control catalog for hashing: {e}"))?;
        let catalog_hash = sha256_hex(&canonical);
        Ok(Self {
            catalog_version,
            catalog_hash,
            controls,
        })
    }

    /// Canonical built-in foundation control catalog (`v2026.12.19`, 61 controls).
    pub fn current() -> Self {
        use ControlFrequency::{EndOfRun, PerScenario, Preflight};
        use ControlScope::{Block, Run, Scenario};
        use ControlSeverity::{Advisory, Required};

        type BuiltinRow = (
            &'static str,
            &'static str,
            &'static str,
            ControlScope,
            ControlFrequency,
            ControlSeverity,
            &'static str,
            &'static [&'static str],
        );
        const BUILTINS: &[BuiltinRow] = &[
            (
                "CFG-01",
                "platform_engineering",
                "Preserve partial configuration defaults and explicit zero values across submission paths",
                Run,
                Preflight,
                Required,
                "partial_config_default_and_explicit_zero_parity",
                &["run_config_validated"],
            ),
            (
                "CFG-02",
                "model_governance",
                "Reject unknown configuration keys, unwired toggles, and out-of-range inputs before execution",
                Run,
                Preflight,
                Required,
                "zero_unknown_or_unwired_config_settings",
                &["run_config_validated"],
            ),
            (
                "EQV-02",
                "valuation_actuary",
                "Match completed scenario outcomes and discount curves by explicit scenario_index without positional zip",
                Scenario,
                PerScenario,
                Required,
                "explicit_scenario_index_bijection",
                &["scenario_coverage_ledger"],
            ),
            (
                "REI-03",
                "valuation_actuary",
                "Separate per-scenario closing reserve credits from expected financial outcomes and execution totals",
                Block,
                EndOfRun,
                Required,
                "disambiguated_reinsurance_stock_vs_execution_summaries",
                &[
                    "reinsurance_provenance",
                    super::reinsurance_reconciliation::REINSURANCE_RECONCILIATION_EVIDENCE_KEY,
                ],
            ),
            (
                "QLT-01",
                "valuation_actuary",
                "Verify exact pre-frozen policy and scenario coverage with zero missing, duplicate, or unexpected IDs",
                Run,
                EndOfRun,
                Required,
                "missing_ids == 0 && duplicate_ids == 0 && unexpected_ids == 0",
                &["policy_coverage_ledger", "scenario_coverage_ledger"],
            ),
            (
                "QLT-02",
                "valuation_actuary",
                "Require zero Error or Critical calculation diagnostics and zero rate-threshold breaches",
                Run,
                EndOfRun,
                Required,
                "error_count == 0 && critical_count == 0 && threshold_breaches == 0",
                &["diagnostic_rollup", "threshold_evaluation"],
            ),
            (
                "QLT-02W",
                "valuation_actuary",
                "Disclose Warning-severity runtime fallbacks and setup review triggers on completed runs",
                Run,
                EndOfRun,
                Advisory,
                "warning_count == 0 (otherwise Warning disclosure)",
                &["diagnostic_rollup"],
            ),
            (
                "QLT-03",
                "alm_risk",
                "Block production tail distributions, model-risk, and hedge-effectiveness reports when scenarios are incomplete",
                Run,
                EndOfRun,
                Required,
                "all_distribution_scenarios_complete",
                &["scenario_completeness_gate"],
            ),
            (
                "CTL-03",
                "model_governance",
                "Enforce production publication gate across required control outcomes, evidence completeness, and research overrides",
                Run,
                EndOfRun,
                Required,
                "failed_required == 0 && not_evaluated_required == 0",
                &["control_inventory_frozen"],
            ),
        ];

        let mut controls: Vec<ControlDefinition> = BUILTINS
            .iter()
            .map(
                |&(id, owner, purpose, scope, frequency, severity, rule, evidence)| {
                    ControlDefinition {
                        control_id: id.to_string(),
                        owner_role: owner.to_string(),
                        business_purpose: purpose.to_string(),
                        applicable_products: ProductApplicability::All,
                        applicable_bases: BasisApplicability::All,
                        scope,
                        frequency,
                        severity,
                        comparison_rule: rule.to_string(),
                        required_evidence: evidence.iter().map(|s| (*s).to_string()).collect(),
                    }
                },
            )
            .collect();
        controls.extend(super::assumptions::assumption_control_definitions());
        controls.extend(super::valuation::valuation_control_definitions());
        controls.extend(super::numerical::numerical_control_definitions());
        controls.extend(super::population::population_control_definitions());
        controls.extend(super::reference_portfolio::reference_control_definitions());
        controls.extend(super::execution_equivalence::equivalence_control_definitions());
        controls.extend(super::contract_value::contract_value_control_definitions());
        controls.extend(super::reinsurance_reconciliation::reinsurance_control_definitions());
        controls.extend(super::reserve_coverage::reserve_coverage_control_definitions());
        controls.extend(super::asset_reconciliation::asset_reconciliation_control_definitions());
        controls.extend(super::accounting_reconciliation::accounting_control_definitions());
        controls.extend(super::property_invariants::property_control_definitions());
        controls.extend(super::metamorphic::metamorphic_control_definitions());
        controls.extend(super::replay::replay_control_definitions());
        controls.extend(super::comparison::comparison_control_definitions());
        controls.extend(super::reserve_movement::movement_control_definitions());
        controls.extend(super::assurance_report::assurance_control_definitions());
        controls.extend(super::operations_governance::operations_control_definitions());

        Self::try_new(CURRENT_CONTROL_CATALOG_VERSION, controls)
            .expect("built-in ControlCatalog::current() must be valid")
    }

    /// Evaluate every control in this catalog against `inputs` and `evidence`,
    /// preserving unevaluated checks in the inventory and forcing
    /// [`ControlOutcome::NotEvaluated`] whenever `required_evidence` is missing
    /// (`CTL-02`, `CTL-03`, `REQ-103`, `REQ-104`).
    pub fn evaluate(
        &self,
        inputs: &BTreeMap<String, ControlCheckInput>,
        evidence: &EvidenceBag,
    ) -> ControlEvaluationReport {
        let mut evaluations = Vec::with_capacity(self.controls.len());
        let mut passed_count = 0usize;
        let mut failed_count = 0usize;
        let mut warning_count = 0usize;
        let mut not_applicable_count = 0usize;
        let mut not_evaluated_count = 0usize;
        let mut failed_required_count = 0usize;
        let mut not_evaluated_required_count = 0usize;
        let mut advisory_disclosures = Vec::new();

        for def in &self.controls {
            let missing_for_def = || -> Vec<String> {
                def.required_evidence
                    .iter()
                    .filter(|k| !evidence.contains(k.as_str()))
                    .cloned()
                    .collect()
            };
            let (missing_evidence, outcome) = match inputs.get(&def.control_id) {
                Some(ControlCheckInput::Exclude { reason }) => (
                    Vec::new(),
                    ControlOutcome::NotApplicable {
                        reason: reason.clone(),
                    },
                ),
                Some(ControlCheckInput::Evaluate(candidate)) => {
                    let missing = missing_for_def();
                    if !missing.is_empty() {
                        let reason = match candidate {
                            ControlOutcome::NotEvaluated { reason: detail }
                                if !detail.trim().is_empty() =>
                            {
                                format!("missing_evidence: {} ({detail})", missing.join(", "))
                            }
                            _ => format!("missing_evidence: {}", missing.join(", ")),
                        };
                        (missing, ControlOutcome::NotEvaluated { reason })
                    } else {
                        (Vec::new(), candidate.clone())
                    }
                }
                None => {
                    let missing = missing_for_def();
                    let reason = if !missing.is_empty() {
                        format!("missing_evidence: {}", missing.join(", "))
                    } else {
                        "control was due in catalog inventory but no evaluation was recorded".into()
                    };
                    (missing, ControlOutcome::NotEvaluated { reason })
                }
            };

            match &outcome {
                ControlOutcome::Passed => passed_count += 1,
                ControlOutcome::Failed { reason } => {
                    failed_count += 1;
                    if def.severity == ControlSeverity::Required {
                        failed_required_count += 1;
                    } else {
                        advisory_disclosures
                            .push(format!("{} (advisory failed): {reason}", def.control_id));
                    }
                }
                ControlOutcome::Warning { reason } => {
                    warning_count += 1;
                    advisory_disclosures.push(format!("{}: {reason}", def.control_id));
                }
                ControlOutcome::NotApplicable { .. } => not_applicable_count += 1,
                ControlOutcome::NotEvaluated { .. } => {
                    not_evaluated_count += 1;
                    if def.severity == ControlSeverity::Required {
                        not_evaluated_required_count += 1;
                    }
                }
            }

            evaluations.push(ControlEvaluationRecord {
                control_id: def.control_id.clone(),
                owner_role: def.owner_role.clone(),
                severity: def.severity,
                scope: def.scope,
                frequency: def.frequency,
                comparison_rule: def.comparison_rule.clone(),
                required_evidence: def.required_evidence.clone(),
                missing_evidence,
                outcome,
            });
        }

        let total_due = self.controls.len();
        let applicable_count = total_due.saturating_sub(not_applicable_count);
        let executed_applicable_count = applicable_count.saturating_sub(not_evaluated_count);
        let passed_of_total_ratio = if total_due > 0 {
            passed_count as f64 / total_due as f64
        } else {
            0.0
        };
        let executed_of_applicable_ratio = if applicable_count > 0 {
            executed_applicable_count as f64 / applicable_count as f64
        } else {
            0.0
        };

        ControlEvaluationReport {
            catalog_version: self.catalog_version.clone(),
            catalog_hash: self.catalog_hash.clone(),
            summary: ControlSummaryMetrics {
                total_due,
                passed_count,
                failed_count,
                warning_count,
                not_applicable_count,
                not_evaluated_count,
                failed_required_count,
                not_evaluated_required_count,
                applicable_count,
                executed_applicable_count,
                passed_of_total_ratio,
                executed_of_applicable_ratio,
            },
            advisory_disclosures,
            evaluations,
        }
    }
}

/// Derive [`PublicationStatus`] orthogonally from [`ResultQuality`],
/// [`ControlEvaluationReport`], and optional [`ResearchExceptionConfig`]
/// (`CTL-03`, `REQ-201`, `REQ-202`).
pub fn derive_publication_status(
    result_quality: ResultQuality,
    report: &ControlEvaluationReport,
    research_exception: Option<&ResearchExceptionConfig>,
) -> PublicationStatus {
    if result_quality == ResultQuality::Failed {
        return PublicationStatus::Blocked;
    }

    if let Some(exc) = research_exception {
        if exc.validate().is_err() {
            return PublicationStatus::Blocked;
        }
        // Every failed or unevaluated required control must be explicitly within
        // the approved research exception scope; otherwise the run remains Blocked.
        let unapproved_required_failure = report.evaluations.iter().any(|ev| {
            ev.severity == ControlSeverity::Required
                && matches!(
                    ev.outcome,
                    ControlOutcome::Failed { .. } | ControlOutcome::NotEvaluated { .. }
                )
                && !exc.covers_control(&ev.control_id)
        });
        if unapproved_required_failure {
            return PublicationStatus::Blocked;
        }
        // Research runs can NEVER receive a production pass (Eligible / EligibleWithDisclosures).
        return PublicationStatus::ResearchOnly;
    }

    if result_quality == ResultQuality::Incomplete
        || report.summary.failed_required_count > 0
        || report.summary.not_evaluated_required_count > 0
    {
        return PublicationStatus::Blocked;
    }

    if result_quality == ResultQuality::CompletedWithWarnings
        || !report.advisory_disclosures.is_empty()
        || report.summary.warning_count > 0
    {
        return PublicationStatus::EligibleWithDisclosures;
    }

    PublicationStatus::Eligible
}

// ============================================================================
// Pre-Frozen ID Coverage Ledger (QLT-01, REQ-301)
// ============================================================================

#[derive(Debug, Clone, Default)]
struct IdAttemptHistory {
    succeeded_completions: usize,
    failed_attempts: usize,
    seen_attempt_seqs: BTreeSet<u32>,
}

/// Serializable terminal coverage report for a pre-frozen set of policy or
/// scenario identifiers (`QLT-01`, `REQ-301`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageSummary<Id: Ord> {
    pub expected_count: usize,
    pub completed_unique_count: usize,
    pub total_attempts_received: usize,
    pub retry_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retried_ids: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_ids: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duplicate_ids: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unexpected_ids: Vec<Id>,
}

impl<Id: Ord> CoverageSummary<Id> {
    /// True iff every expected ID completed once with zero missing, duplicate,
    /// or unexpected IDs. (Retries of failed attempts that subsequently
    /// succeeded once satisfy the bijection.)
    pub fn is_exact_bijection(&self) -> bool {
        self.completed_unique_count == self.expected_count
            && self.missing_ids.is_empty()
            && self.duplicate_ids.is_empty()
            && self.unexpected_ids.is_empty()
    }
}

impl<Id: Ord + fmt::Display> CoverageSummary<Id> {
    /// Validate internal terminal invariants for a coverage ledger produced by [`IdCoverageLedger::finalize`].
    pub fn validate_terminal(&self, label: &str) -> Result<(), String> {
        let mut all_seen = BTreeMap::new();
        for (name, ids) in [
            ("retried_ids", &self.retried_ids),
            ("missing_ids", &self.missing_ids),
            ("duplicate_ids", &self.duplicate_ids),
            ("unexpected_ids", &self.unexpected_ids),
        ] {
            for id in ids {
                if let Some(prev) = all_seen.insert(id, name) {
                    return Err(format!("{label}: ID '{id}' repeated in {prev} and {name}"));
                }
            }
        }
        let accounted = self
            .completed_unique_count
            .checked_add(self.missing_ids.len())
            .ok_or_else(|| format!("{label} count overflow"))?;
        if accounted != self.expected_count {
            return Err(format!(
                "{label}: completed ({}) + missing ({}) != expected ({})",
                self.completed_unique_count,
                self.missing_ids.len(),
                self.expected_count
            ));
        }
        let completed_subsets = self
            .retried_ids
            .len()
            .checked_add(self.duplicate_ids.len())
            .ok_or_else(|| format!("{label} count overflow"))?;
        if self.retry_count != self.retried_ids.len()
            || completed_subsets > self.completed_unique_count
        {
            return Err(format!("{label}: invalid retry/duplicate counts"));
        }
        let min_attempts = self
            .completed_unique_count
            .checked_add(self.retry_count)
            .and_then(|v| v.checked_add(self.duplicate_ids.len()))
            .and_then(|v| v.checked_add(self.unexpected_ids.len()))
            .ok_or_else(|| format!("{label} count overflow"))?;
        if self.total_attempts_received < min_attempts {
            return Err(format!(
                "{label}: total_attempts_received ({}) < min implied ({min_attempts})",
                self.total_attempts_received
            ));
        }
        Ok(())
    }
}

/// Run- and per-block policy coverage inventory (`QLT-01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyCoverageSummary {
    pub run: CoverageSummary<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_block: BTreeMap<String, CoverageSummary<String>>,
}

impl PolicyCoverageSummary {
    /// Validate `run` and every `by_block` ledger, plus exact sum and disjoint ID-set equality.
    pub fn validate_terminal(&self) -> Result<(), String> {
        self.run.validate_terminal("policy_coverage.run")?;
        if self.by_block.is_empty() {
            return Ok(());
        }
        let (mut exp, mut comp, mut att, mut retry) = (0usize, 0usize, 0usize, 0usize);
        let mut sets: [BTreeSet<&str>; 4] = Default::default();
        for (bid, blk) in &self.by_block {
            if bid.trim().is_empty() {
                return Err("policy_coverage.by_block contains empty block_id".to_string());
            }
            blk.validate_terminal(&format!("policy_coverage.by_block.{bid}"))?;
            exp = exp
                .checked_add(blk.expected_count)
                .ok_or("policy_coverage overflow")?;
            comp = comp
                .checked_add(blk.completed_unique_count)
                .ok_or("policy_coverage overflow")?;
            att = att
                .checked_add(blk.total_attempts_received)
                .ok_or("policy_coverage overflow")?;
            retry = retry
                .checked_add(blk.retry_count)
                .ok_or("policy_coverage overflow")?;
            for (target, src) in sets.iter_mut().zip([
                &blk.retried_ids,
                &blk.missing_ids,
                &blk.duplicate_ids,
                &blk.unexpected_ids,
            ]) {
                for id in src {
                    if !target.insert(id.as_str()) {
                        return Err(format!(
                            "policy_coverage.by_block.{bid} duplicates ID '{id}' across blocks"
                        ));
                    }
                }
            }
        }
        for (name, got, want) in [
            ("expected_count", exp, self.run.expected_count),
            (
                "completed_unique_count",
                comp,
                self.run.completed_unique_count,
            ),
            (
                "total_attempts_received",
                att,
                self.run.total_attempts_received,
            ),
            ("retry_count", retry, self.run.retry_count),
        ] {
            if got != want {
                return Err(format!(
                    "policy_coverage.by_block {name} sum ({got}) != run ({want})"
                ));
            }
        }
        for ((name, blk_set), run_vec) in [
            ("retried_ids", &sets[0]),
            ("missing_ids", &sets[1]),
            ("duplicate_ids", &sets[2]),
            ("unexpected_ids", &sets[3]),
        ]
        .into_iter()
        .zip([
            &self.run.retried_ids,
            &self.run.missing_ids,
            &self.run.duplicate_ids,
            &self.run.unexpected_ids,
        ]) {
            let run_set: BTreeSet<&str> = run_vec.iter().map(String::as_str).collect();
            if *blk_set != run_set {
                return Err(format!(
                    "policy_coverage.by_block union of {name} != run.{name}"
                ));
            }
        }
        Ok(())
    }
}

/// Non-short-circuiting coverage ledger frozen prior to execution (`QLT-01`).
#[derive(Debug, Clone)]
pub struct IdCoverageLedger<Id: Ord + Clone> {
    expected_order: Vec<Id>,
    expected_set: BTreeSet<Id>,
    histories: BTreeMap<Id, IdAttemptHistory>,
    unexpected_ids: BTreeSet<Id>,
    total_attempts_received: usize,
}

impl<Id: Ord + Clone + fmt::Debug> IdCoverageLedger<Id> {
    /// Freeze the expected identifier set prior to execution, rejecting duplicates.
    pub fn freeze<I>(expected_ids: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = Id>,
    {
        let mut expected_order = Vec::new();
        let mut expected_set = BTreeSet::new();
        for id in expected_ids {
            if !expected_set.insert(id.clone()) {
                return Err(format!("duplicate expected ID {id:?} in pre-run inventory"));
            }
            expected_order.push(id);
        }
        Ok(Self {
            expected_order,
            expected_set,
            histories: BTreeMap::new(),
            unexpected_ids: BTreeSet::new(),
            total_attempts_received: 0,
        })
    }

    pub fn expected_order(&self) -> &[Id] {
        &self.expected_order
    }

    pub fn record_completed(&mut self, id: Id) {
        self.record_attempt(id, None, true);
    }

    /// Record an execution attempt `(id, attempt_seq, succeeded)`, deduplicating
    /// identical succeeded `attempt_seq` redeliveries while flagging distinct
    /// duplicate completions and tracking retries after failed attempts.
    pub fn record_attempt(&mut self, id: Id, attempt_seq: Option<u32>, succeeded: bool) {
        self.total_attempts_received += 1;
        if !self.expected_set.contains(&id) {
            self.unexpected_ids.insert(id);
            return;
        }
        let hist = self.histories.entry(id).or_default();
        if !succeeded {
            if let Some(seq) = attempt_seq {
                hist.seen_attempt_seqs.insert(seq);
            }
            hist.failed_attempts += 1;
            return;
        }
        if let Some(seq) = attempt_seq
            && !hist.seen_attempt_seqs.insert(seq)
            && hist.succeeded_completions > 0
        {
            // Exact idempotent redelivery of an already-recorded succeeded attempt seq.
            return;
        }
        hist.succeeded_completions += 1;
    }

    /// Produce the full terminal [`CoverageSummary`] across all expected and
    /// observed IDs.
    pub fn finalize(&self) -> CoverageSummary<Id> {
        let mut completed_unique_count = 0usize;
        let mut retried_ids = Vec::new();
        let mut missing_ids = Vec::new();
        let mut duplicate_ids = Vec::new();

        for id in &self.expected_order {
            match self.histories.get(id) {
                Some(hist) if hist.succeeded_completions > 0 => {
                    completed_unique_count += 1;
                    if hist.succeeded_completions > 1 {
                        duplicate_ids.push(id.clone());
                    } else if hist.failed_attempts > 0 {
                        retried_ids.push(id.clone());
                    }
                }
                _ => {
                    missing_ids.push(id.clone());
                }
            }
        }

        CoverageSummary {
            expected_count: self.expected_order.len(),
            completed_unique_count,
            total_attempts_received: self.total_attempts_received,
            retry_count: retried_ids.len(),
            retried_ids,
            missing_ids,
            duplicate_ids,
            unexpected_ids: self.unexpected_ids.iter().cloned().collect(),
        }
    }
}

// ============================================================================
// Severity-Preserving Diagnostic Rollup (QLT-02, REQ-401)
// ============================================================================

/// Per-category diagnostic summary preserving severity counts, affected blocks,
/// distinct affected `(policy_id, scenario_index)` pairs, and first example
/// message (`QLT-02`, `REQ-401`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryDiagnosticSummary {
    pub warning_count: usize,
    pub error_count: usize,
    pub critical_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_blocks: Vec<String>,
    #[serde(default)]
    pub affected_policy_scenario_pairs: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_example: Option<String>,
}

/// Run- or scenario-level diagnostic rollup preserving `Warning`, `Error`, and
/// `Critical` counts alongside per-category scope (`QLT-02`, `REQ-401`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticRollup {
    #[serde(default)]
    pub info_count: usize,
    pub warning_count: usize,
    pub error_count: usize,
    pub critical_count: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub categories: BTreeMap<String, CategoryDiagnosticSummary>,
}

impl DiagnosticRollup {
    pub fn has_errors(&self) -> bool {
        self.error_count > 0 || self.critical_count > 0
    }

    pub fn has_warnings(&self) -> bool {
        self.warning_count > 0
    }

    /// Validate that populated `categories` sums match top-level warning, error, and critical counts.
    pub fn validate_terminal(&self) -> Result<(), String> {
        if self.categories.is_empty() {
            return Ok(());
        }
        let (mut w, mut e, mut c) = (0usize, 0usize, 0usize);
        for (cat, s) in &self.categories {
            if cat.trim().is_empty() {
                return Err("diagnostic_rollup.categories contains empty key".to_string());
            }
            w = w
                .checked_add(s.warning_count)
                .ok_or("diagnostic_rollup overflow")?;
            e = e
                .checked_add(s.error_count)
                .ok_or("diagnostic_rollup overflow")?;
            c = c
                .checked_add(s.critical_count)
                .ok_or("diagnostic_rollup overflow")?;
        }
        if (w, e, c) != (self.warning_count, self.error_count, self.critical_count) {
            return Err(format!(
                "diagnostic_rollup totals ({},{},{}) != category sums ({w},{e},{c})",
                self.warning_count, self.error_count, self.critical_count
            ));
        }
        Ok(())
    }

    /// Derive [`ResultQuality`] from this diagnostic rollup, threshold breach
    /// count, and coverage bijection flag (`QLT-02`).
    pub fn derive_result_quality(
        &self,
        threshold_breach_count: usize,
        coverage_complete: bool,
    ) -> ResultQuality {
        if self.has_errors() || threshold_breach_count > 0 || !coverage_complete {
            ResultQuality::Incomplete
        } else if self.has_warnings() {
            ResultQuality::CompletedWithWarnings
        } else {
            ResultQuality::Completed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_custom_def(id: &str, severity: ControlSeverity, evidence: &[&str]) -> ControlDefinition {
        ControlDefinition {
            control_id: id.to_string(),
            owner_role: "valuation_actuary".to_string(),
            business_purpose: format!("Purpose for {id}"),
            applicable_products: ProductApplicability::All,
            applicable_bases: BasisApplicability::All,
            scope: ControlScope::Run,
            frequency: ControlFrequency::EndOfRun,
            severity,
            comparison_rule: format!("rule_{id}"),
            required_evidence: evidence.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    /// `#631` CTL Acceptance #1 (`REQ-501`):
    /// With 10 checks due, 8 passes, 1 justified exclusion (`NotApplicable`), and
    /// 1 missing evidence (`NotEvaluated`), show 80% passed of total (`8/10`),
    /// `8` of `9` applicable executed, keep the unevaluated check in the inventory,
    /// and block release (`PublicationStatus::Blocked`).
    #[test]
    fn ctl_acceptance_1_ten_due_eight_passed_one_excluded_one_missing_evidence_blocks_release() {
        let defs: Vec<ControlDefinition> = (1..=10)
            .map(|i| {
                let ev = if i == 10 {
                    "missing_evidence_artifact"
                } else {
                    "present_evidence"
                };
                mk_custom_def(&format!("CTL-{i:02}"), ControlSeverity::Required, &[ev])
            })
            .collect();
        let catalog = ControlCatalog::try_new("2026.12.1", defs).expect("valid catalog");

        let mut evidence = EvidenceBag::new();
        evidence.insert("present_evidence");

        let mut inputs = BTreeMap::new();
        for i in 1..=8 {
            inputs.insert(
                format!("CTL-{i:02}"),
                ControlCheckInput::Evaluate(ControlOutcome::Passed),
            );
        }
        // Check 9: justified exclusion.
        inputs.insert(
            "CTL-09".to_string(),
            ControlCheckInput::Exclude {
                reason: "reinsurance_config not enabled for this run".to_string(),
            },
        );
        // Check 10: caller attempted Passed, MUST be forced to NotEvaluated because
        // `missing_evidence_artifact` is absent from `evidence`!
        inputs.insert(
            "CTL-10".to_string(),
            ControlCheckInput::Evaluate(ControlOutcome::Passed),
        );

        let report = catalog.evaluate(&inputs, &evidence);
        assert_eq!(report.evaluations.len(), 10);
        assert_eq!(report.summary.total_due, 10);
        assert_eq!(report.summary.passed_count, 8);
        assert_eq!(report.summary.not_applicable_count, 1);
        assert_eq!(report.summary.not_evaluated_count, 1);
        assert_eq!(report.summary.not_evaluated_required_count, 1);
        assert_eq!(report.summary.applicable_count, 9);
        assert_eq!(report.summary.executed_applicable_count, 8);
        assert!(
            (report.summary.passed_of_total_ratio - 0.80).abs() < 1e-12,
            "expected 80% passed of total, got {}",
            report.summary.passed_of_total_ratio
        );
        assert!(
            (report.summary.executed_of_applicable_ratio - (8.0 / 9.0)).abs() < 1e-12,
            "expected 8/9 applicable executed, got {}",
            report.summary.executed_of_applicable_ratio
        );

        let ctl10 = report
            .evaluations
            .iter()
            .find(|e| e.control_id == "CTL-10")
            .expect("unevaluated check must remain in inventory");
        assert_eq!(
            ctl10.missing_evidence,
            vec!["missing_evidence_artifact".to_string()]
        );
        assert_eq!(
            ctl10.outcome,
            ControlOutcome::NotEvaluated {
                reason: "missing_evidence: missing_evidence_artifact".to_string()
            }
        );

        let pub_status = derive_publication_status(ResultQuality::Completed, &report, None);
        assert_eq!(pub_status, PublicationStatus::Blocked);
        assert!(!pub_status.allows_production_release());
    }

    #[test]
    fn evaluate_preserves_not_evaluated_detail_on_missing_evidence_and_ignores_passed() {
        let cat = ControlCatalog::try_new(
            "2026.12.1",
            vec![
                mk_custom_def("POP-01", ControlSeverity::Required, &["pop_ev"]),
                mk_custom_def("AST-01", ControlSeverity::Required, &["ast_ev"]),
            ],
        )
        .unwrap();
        let det = "family 'population' scenario_index [3]: missing report";
        let inputs = BTreeMap::from([
            (
                "POP-01".into(),
                ControlCheckInput::Evaluate(ControlOutcome::NotEvaluated { reason: det.into() }),
            ),
            (
                "AST-01".into(),
                ControlCheckInput::Evaluate(ControlOutcome::Passed),
            ),
        ]);
        let rep = cat.evaluate(&inputs, &EvidenceBag::new());
        rep.validate_internal().unwrap();
        let pop = rep
            .evaluations
            .iter()
            .find(|e| e.control_id == "POP-01")
            .unwrap();
        assert_eq!(pop.missing_evidence, vec!["pop_ev"]);
        assert_eq!(
            pop.outcome,
            ControlOutcome::NotEvaluated {
                reason: format!("missing_evidence: pop_ev ({det})"),
            }
        );
        let ast = rep
            .evaluations
            .iter()
            .find(|e| e.control_id == "AST-01")
            .unwrap();
        assert_eq!(ast.missing_evidence, vec!["ast_ev"]);
        assert_eq!(
            ast.outcome,
            ControlOutcome::NotEvaluated {
                reason: "missing_evidence: ast_ev".into(),
            }
        );
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &rep, None),
            PublicationStatus::Blocked
        );
    }

    /// `#631` CTL Acceptance #2 (`REQ-502` pure layer):
    /// Catalog version and SHA-256 hash are frozen on each `ControlEvaluationReport`
    /// so an initial attempt under `2026.12.1` and a retry/rerun under `2026.12.2`
    /// preserve distinct, independently verifiable catalog snapshots.
    #[test]
    fn ctl_acceptance_2_catalog_version_and_hash_freeze_independently_across_attempts() {
        let cat_v1 = ControlCatalog::try_new(
            "2026.12.1",
            vec![mk_custom_def("QLT-01", ControlSeverity::Required, &["ev1"])],
        )
        .unwrap();
        let cat_v2 = ControlCatalog::try_new(
            "2026.12.2",
            vec![
                mk_custom_def("QLT-01", ControlSeverity::Required, &["ev1"]),
                mk_custom_def("ASM-01", ControlSeverity::Required, &["ev2"]),
            ],
        )
        .unwrap();
        assert_ne!(cat_v1.catalog_version, cat_v2.catalog_version);
        assert_ne!(cat_v1.catalog_hash, cat_v2.catalog_hash);

        let mut ev_v1 = EvidenceBag::new();
        ev_v1.insert("ev1");
        let rep_attempt_1 = cat_v1.evaluate(
            &BTreeMap::from([(
                "QLT-01".to_string(),
                ControlCheckInput::Evaluate(ControlOutcome::Failed {
                    reason: "missing scenario 21".to_string(),
                }),
            )]),
            &ev_v1,
        );

        let mut ev_v2 = EvidenceBag::new();
        ev_v2.insert("ev1");
        ev_v2.insert("ev2");
        let rep_attempt_2 = cat_v2.evaluate(
            &BTreeMap::from([
                (
                    "QLT-01".to_string(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                ),
                (
                    "ASM-01".to_string(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                ),
            ]),
            &ev_v2,
        );

        // Attempt 1 remains permanently reconstructible under 2026.12.1 (Failed/Blocked),
        // while Attempt 2 is evaluated under 2026.12.2 (Passed/Eligible).
        assert_eq!(rep_attempt_1.catalog_version, "2026.12.1");
        assert_eq!(rep_attempt_1.evaluations.len(), 1);
        assert_eq!(
            derive_publication_status(ResultQuality::Incomplete, &rep_attempt_1, None),
            PublicationStatus::Blocked
        );

        assert_eq!(rep_attempt_2.catalog_version, "2026.12.2");
        assert_eq!(rep_attempt_2.evaluations.len(), 2);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &rep_attempt_2, None),
            PublicationStatus::Eligible
        );
    }

    /// `#632` QLT Acceptance #1 (`REQ-503`):
    /// For expected IDs `[3, 8, 21]`:
    /// 1. Receiving `[3, 8, 8]` must identify BOTH defects (`duplicate_ids == [8]`
    ///    AND `missing_ids == [21]`) despite `total_attempts_received == 3`.
    /// 2. A failed first attempt of `21` followed by a succeeded retry of `21`
    ///    counts `21` once (`completed_unique_count == 3`, `retry_count == 1`).
    #[test]
    fn qlt_acceptance_1_identifies_simultaneous_duplicate_and_missing_ids_and_deduplicates_retry() {
        // Case 1: expected [3, 8, 21], received [3, 8, 8].
        let mut ledger = IdCoverageLedger::freeze([3_u32, 8, 21]).unwrap();
        ledger.record_completed(3);
        ledger.record_completed(8);
        ledger.record_completed(8);
        let summary = ledger.finalize();

        assert_eq!(summary.expected_count, 3);
        assert_eq!(summary.total_attempts_received, 3);
        assert_eq!(summary.completed_unique_count, 2);
        assert_eq!(summary.duplicate_ids, vec![8]);
        assert_eq!(summary.missing_ids, vec![21]);
        assert!(summary.unexpected_ids.is_empty());
        assert!(!summary.is_exact_bijection());

        // Case 2: expected [3, 8, 21], scenario 21 fails attempt 1 then succeeds on retry attempt 2
        // (plus idempotent redelivery of attempt 2).
        let mut retry_ledger = IdCoverageLedger::freeze([3_u32, 8, 21]).unwrap();
        retry_ledger.record_attempt(21, Some(1), false);
        retry_ledger.record_attempt(3, Some(1), true);
        retry_ledger.record_attempt(8, Some(1), true);
        retry_ledger.record_attempt(21, Some(2), true);
        // Idempotent duplicate ack of the same succeeded attempt_seq = 2 is not a duplicate execution.
        retry_ledger.record_attempt(21, Some(2), true);

        let retry_summary = retry_ledger.finalize();
        assert_eq!(retry_summary.expected_count, 3);
        assert_eq!(retry_summary.completed_unique_count, 3);
        assert_eq!(retry_summary.retry_count, 1);
        assert_eq!(retry_summary.retried_ids, vec![21]);
        assert!(retry_summary.missing_ids.is_empty());
        assert!(retry_summary.duplicate_ids.is_empty());
        assert!(retry_summary.unexpected_ids.is_empty());
        assert!(retry_summary.is_exact_bijection());
    }

    /// `#631` CTL-03 & `#632` QLT-03 (`REQ-201`, `REQ-202`):
    /// Verify the orthogonal status matrix and ensure a `ResearchExceptionConfig`
    /// never converts a failed or passing run into a production pass (`Eligible` /
    /// `EligibleWithDisclosures`), and blocks unapproved out-of-scope failures.
    #[test]
    fn ctl03_research_exception_never_grants_production_pass_and_enforces_scope() {
        let catalog = ControlCatalog::current();
        let mut evidence = EvidenceBag::new();
        for key in [
            "run_config_validated",
            "scenario_coverage_ledger",
            "reinsurance_provenance",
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

        let mut clean_inputs: BTreeMap<String, ControlCheckInput> = catalog
            .controls
            .iter()
            .map(|d| {
                (
                    d.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        let clean_report = catalog.evaluate(&clean_inputs, &evidence);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &clean_report, None),
            PublicationStatus::Eligible
        );
        assert_eq!(
            derive_publication_status(ResultQuality::CompletedWithWarnings, &clean_report, None),
            PublicationStatus::EligibleWithDisclosures
        );

        let valid_exc = ResearchExceptionConfig {
            actor: "actuary@carrier.example".to_string(),
            reason: "Exploratory tail sensitivity with partial RILA equity grid".to_string(),
            scope: "QLT-02,QLT-03".to_string(),
            approved_at: DateTime::from_timestamp(1_765_555_200, 0).unwrap(),
            allow_incomplete_distributions: true,
            allow_unsupported_assumptions: false,
            allow_relaxed_numerical_policy: false,
        };
        valid_exc.validate().expect("valid research exception");

        // Even when every check passes, a run carrying a research_exception is ResearchOnly.
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &clean_report, Some(&valid_exc)),
            PublicationStatus::ResearchOnly
        );

        // When QLT-02 and QLT-03 fail within `valid_exc.scope`, quality stays `Incomplete`
        // and publication_status is `ResearchOnly` (never `Eligible`).
        clean_inputs.insert(
            "QLT-02".to_string(),
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "1 reserve error in scenario 17".to_string(),
            }),
        );
        clean_inputs.insert(
            "QLT-03".to_string(),
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "scenario 17 excluded from research tail".to_string(),
            }),
        );
        let scoped_fail_report = catalog.evaluate(&clean_inputs, &evidence);
        assert_eq!(
            derive_publication_status(
                ResultQuality::Incomplete,
                &scoped_fail_report,
                Some(&valid_exc)
            ),
            PublicationStatus::ResearchOnly
        );

        // If an unapproved required control outside `scope` fails (e.g. QLT-01),
        // publication_status degrades to `Blocked` even with `valid_exc`.
        clean_inputs.insert(
            "QLT-01".to_string(),
            ControlCheckInput::Evaluate(ControlOutcome::Failed {
                reason: "duplicate scenario_index 8".to_string(),
            }),
        );
        let out_of_scope_report = catalog.evaluate(&clean_inputs, &evidence);
        assert_eq!(
            derive_publication_status(
                ResultQuality::Incomplete,
                &out_of_scope_report,
                Some(&valid_exc)
            ),
            PublicationStatus::Blocked
        );

        // Blank actor/reason/scope is rejected by validate() and blocked.
        let bad_exc = ResearchExceptionConfig {
            actor: "   ".to_string(),
            ..valid_exc
        };
        assert!(bad_exc.validate().is_err());
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &clean_report, Some(&bad_exc)),
            PublicationStatus::Blocked
        );
    }

    #[test]
    fn current_catalog_v2026_12_19_registers_61_controls_including_ops() {
        let catalog = ControlCatalog::current();
        assert_eq!(catalog.catalog_version, "2026.12.19");
        assert_eq!(catalog.controls.len(), 61);
        for cid in [
            "REF-01", "REF-02", "REF-03", "EQV-01", "EQV-02", "EQV-03", "AV-01", "AV-02", "AV-03",
            "REI-01", "REI-02", "REI-03", "RSV-01", "RSV-02", "RSV-03", "AST-01", "AST-02",
            "AST-03", "ACC-01", "ACC-02", "ACC-03", "PROP-01", "PROP-02", "PROP-03", "META-01",
            "META-02", "META-03", "REP-01", "REP-02", "REP-03", "CMP-01", "CMP-02", "CMP-03",
            "MOV-01", "MOV-02", "MOV-03", "AUD-01", "AUD-02", "AUD-03", "OPS-01", "OPS-02",
            "OPS-03",
        ] {
            assert!(
                catalog.controls.iter().any(|c| c.control_id == cid),
                "missing {cid} in v2026.12.19"
            );
        }

        // Omitting contract_value_reconciliation forces AV-01..03 NotEvaluated -> Blocked.
        let mut inputs = BTreeMap::new();
        let mut evidence = EvidenceBag::new();
        for def in &catalog.controls {
            inputs.insert(
                def.control_id.clone(),
                ControlCheckInput::Evaluate(ControlOutcome::Passed),
            );
            for k in &def.required_evidence {
                if k != "contract_value_reconciliation" {
                    evidence.insert(k.clone());
                }
            }
        }
        let report = catalog.evaluate(&inputs, &evidence);
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &report, None),
            PublicationStatus::Blocked
        );

        // Omitting reinsurance_reconciliation forces REI-01..03 NotEvaluated -> Blocked.
        let mut rei_evidence = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::reinsurance_reconciliation::REINSURANCE_RECONCILIATION_EVIDENCE_KEY {
                    rei_evidence.insert(k.clone());
                }
            }
        }
        let rei_report = catalog.evaluate(&inputs, &rei_evidence);
        assert_eq!(rei_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &rei_report, None),
            PublicationStatus::Blocked
        );

        // Omitting reserve_coverage_verification forces RSV-01..03 NotEvaluated -> Blocked.
        let mut rsv_evidence = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::reserve_coverage::RESERVE_COVERAGE_EVIDENCE_KEY {
                    rsv_evidence.insert(k.clone());
                }
            }
        }
        let rsv_report = catalog.evaluate(&inputs, &rsv_evidence);
        assert_eq!(rsv_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &rsv_report, None),
            PublicationStatus::Blocked
        );

        // Omitting asset_reconciliation forces AST-01..03 NotEvaluated -> Blocked.
        let mut ast_evidence = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::asset_reconciliation::ASSET_RECONCILIATION_EVIDENCE_KEY {
                    ast_evidence.insert(k.clone());
                }
            }
        }
        let ast_report = catalog.evaluate(&inputs, &ast_evidence);
        assert_eq!(ast_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &ast_report, None),
            PublicationStatus::Blocked
        );

        // Omitting accounting_reconciliation forces ACC-01..03 NotEvaluated -> Blocked.
        let mut acc_evidence = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::accounting_reconciliation::ACCOUNTING_RECONCILIATION_EVIDENCE_KEY {
                    acc_evidence.insert(k.clone());
                }
            }
        }
        let acc_report = catalog.evaluate(&inputs, &acc_evidence);
        assert_eq!(acc_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &acc_report, None),
            PublicationStatus::Blocked
        );

        // Omitting property_invariants_verification forces PROP-01..03 NotEvaluated -> Blocked.
        let mut prop_evidence = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::property_invariants::PROPERTY_INVARIANTS_EVIDENCE_KEY {
                    prop_evidence.insert(k.clone());
                }
            }
        }
        let prop_report = catalog.evaluate(&inputs, &prop_evidence);
        assert_eq!(prop_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &prop_report, None),
            PublicationStatus::Blocked
        );

        // Omitting metamorphic_validation forces META-01..03 NotEvaluated -> Blocked.
        let mut meta_evidence = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::metamorphic::METAMORPHIC_VALIDATION_EVIDENCE_KEY {
                    meta_evidence.insert(k.clone());
                }
            }
        }
        let meta_report = catalog.evaluate(&inputs, &meta_evidence);
        assert_eq!(meta_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &meta_report, None),
            PublicationStatus::Blocked
        );

        // Omitting replay_verification forces REP-03 NotEvaluated -> Blocked;
        // omitting replay_bundle_provenance forces REP-01..02 NotEvaluated -> Blocked.
        let mut rep_verify_ev = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::replay::REPLAY_VERIFICATION_EVIDENCE_KEY {
                    rep_verify_ev.insert(k.clone());
                }
            }
        }
        let rep_verify_report = catalog.evaluate(&inputs, &rep_verify_ev);
        assert_eq!(rep_verify_report.summary.not_evaluated_required_count, 1);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &rep_verify_report, None),
            PublicationStatus::Blocked
        );

        // Omitting run_comparison forces CMP-01..03 NotEvaluated -> Blocked.
        let mut cmp_ev = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::comparison::COMPARISON_EVIDENCE_KEY {
                    cmp_ev.insert(k.clone());
                }
            }
        }
        let cmp_report = catalog.evaluate(&inputs, &cmp_ev);
        assert_eq!(cmp_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &cmp_report, None),
            PublicationStatus::Blocked
        );

        // Omitting reserve_movement_bridge forces MOV-01..03 NotEvaluated -> Blocked.
        let mut mov_ev = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::reserve_movement::MOVEMENT_BRIDGE_EVIDENCE_KEY {
                    mov_ev.insert(k.clone());
                }
            }
        }
        let mov_report = catalog.evaluate(&inputs, &mov_ev);
        assert_eq!(mov_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &mov_report, None),
            PublicationStatus::Blocked
        );

        // Omitting assurance_evidence_summary forces AUD-01..03 NotEvaluated -> Blocked.
        let mut aud_ev = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::assurance_report::ASSURANCE_EVIDENCE_KEY {
                    aud_ev.insert(k.clone());
                }
            }
        }
        let aud_report = catalog.evaluate(&inputs, &aud_ev);
        assert_eq!(aud_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &aud_report, None),
            PublicationStatus::Blocked
        );

        // Omitting operations_governance_report forces OPS-01..03 NotEvaluated -> Blocked.
        let mut ops_ev = EvidenceBag::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                if k != crate::common::operations_governance::OPS_EVIDENCE_KEY {
                    ops_ev.insert(k.clone());
                }
            }
        }
        let ops_report = catalog.evaluate(&inputs, &ops_ev);
        assert_eq!(ops_report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &ops_report, None),
            PublicationStatus::Blocked
        );
    }
}
