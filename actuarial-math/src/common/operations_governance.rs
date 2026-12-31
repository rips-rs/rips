//! Pure six-tier control schedule, worker-invariant SHA-256 deterministic
//! risk-based sampling, aggregate success retention with explicit gap honesty,
//! control benchmarks/budgets, and signed model release review reporting
//! (`spec/control-tier-operations/`, `#650` OPS-01..03).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::manifest::sha256_hex;

pub const OPS_EVIDENCE_KEY: &str = "operations_governance_report";
pub const OPS_FORMAT_VERSION: &str = "v1";

/// Canonical six operational control tiers (`OPS-01`, `REQ-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlTier {
    Preflight,
    InlineInvariants,
    PostRunReconciliation,
    RiskBasedSample,
    RegressionSuite,
    ModelReleaseReview,
}

impl ControlTier {
    pub const ALL: [Self; 6] = [
        Self::Preflight,
        Self::InlineInvariants,
        Self::PostRunReconciliation,
        Self::RiskBasedSample,
        Self::RegressionSuite,
        Self::ModelReleaseReview,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "tier1_preflight",
            Self::InlineInvariants => "tier2_inline_invariants",
            Self::PostRunReconciliation => "tier3_post_run_reconciliation",
            Self::RiskBasedSample => "tier4_risk_based_sample",
            Self::RegressionSuite => "tier5_regression_suite",
            Self::ModelReleaseReview => "tier6_model_release_review",
        }
    }

    /// Tiers 1–3 run on every applicable valuation run so exceptions outside
    /// any detailed sample remain discoverable (`OPS-01`).
    pub const fn is_mandatory_every_run(self) -> bool {
        matches!(
            self,
            Self::Preflight | Self::InlineInvariants | Self::PostRunReconciliation
        )
    }
}

/// Execution cadence policy for a control tier (`OPS-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TierCadence {
    EveryApplicableRun,
    ReproducibleRiskSample,
    SignificantCodeChange,
    ModelRelease,
}

/// Accountable definition of one operational control tier (`OPS-01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlTierDefinition {
    pub tier: ControlTier,
    pub cadence: TierCadence,
    pub accountable_role: String,
    pub control_families: Vec<String>,
    pub required_evidence: Vec<String>,
    pub mandatory_full_population: bool,
}

/// Canonical six-tier operational governance schedule (`REQ-101`).
pub fn canonical_six_tier_schedule() -> Vec<ControlTierDefinition> {
    vec![
        ControlTierDefinition {
            tier: ControlTier::Preflight,
            cadence: TierCadence::EveryApplicableRun,
            accountable_role: "platform_engineering".into(),
            control_families: vec![
                "CFG".into(),
                "CTL".into(),
                "ASM".into(),
                "VAL".into(),
                "NUM".into(),
            ],
            required_evidence: vec![
                "run_config_validated".into(),
                "control_inventory_frozen".into(),
                "assumption_preflight_gate".into(),
            ],
            mandatory_full_population: true,
        },
        ControlTierDefinition {
            tier: ControlTier::InlineInvariants,
            cadence: TierCadence::EveryApplicableRun,
            accountable_role: "actuarial_engineering".into(),
            control_families: vec!["QLT".into(), "POP".into(), "AV".into()],
            required_evidence: vec![
                "scenario_coverage_ledger".into(),
                "population_reconciliation".into(),
                "contract_value_reconciliation".into(),
            ],
            mandatory_full_population: true,
        },
        ControlTierDefinition {
            tier: ControlTier::PostRunReconciliation,
            cadence: TierCadence::EveryApplicableRun,
            accountable_role: "valuation_actuary".into(),
            control_families: vec![
                "REI".into(),
                "RSV".into(),
                "AST".into(),
                "ACC".into(),
                "REP".into(),
            ],
            required_evidence: vec![
                "reserve_coverage_verification".into(),
                "asset_reconciliation".into(),
                "accounting_reconciliation".into(),
                "replay_bundle_provenance".into(),
            ],
            mandatory_full_population: true,
        },
        ControlTierDefinition {
            tier: ControlTier::RiskBasedSample,
            cadence: TierCadence::ReproducibleRiskSample,
            accountable_role: "model_validation".into(),
            control_families: vec!["REF".into(), "PROP".into()],
            required_evidence: vec![
                "reference_portfolio_verification".into(),
                "property_invariants_verification".into(),
            ],
            mandatory_full_population: false,
        },
        ControlTierDefinition {
            tier: ControlTier::RegressionSuite,
            cadence: TierCadence::SignificantCodeChange,
            accountable_role: "quality_engineering".into(),
            control_families: vec!["EQV".into(), "META".into(), "CMP".into(), "MOV".into()],
            required_evidence: vec![
                "execution_equivalence_verification".into(),
                "metamorphic_validation".into(),
                "run_comparison".into(),
            ],
            mandatory_full_population: false,
        },
        ControlTierDefinition {
            tier: ControlTier::ModelReleaseReview,
            cadence: TierCadence::ModelRelease,
            accountable_role: "chief_actuary".into(),
            control_families: vec!["AUD".into(), "OPS".into()],
            required_evidence: vec!["assurance_evidence_summary".into(), OPS_EVIDENCE_KEY.into()],
            mandatory_full_population: true,
        },
    ]
}

/// High-risk stratum rule prioritized during deterministic sampling (`OPS-02`, `REQ-201`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskStratumRule {
    pub stratum_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_reserve_threshold: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_risk_tag: Option<String>,
    pub quota: usize,
}

impl RiskStratumRule {
    pub fn matches(&self, c: &SamplingCandidate) -> bool {
        let res_ok = self
            .min_reserve_threshold
            .is_none_or(|t| c.reserve.is_finite() && c.reserve >= t);
        let tag_ok = self
            .required_risk_tag
            .as_deref()
            .is_none_or(|tag| c.risk_tags.iter().any(|t| t == tag));
        res_ok && tag_ok
    }
}

/// Candidate entity considered for reproducible risk-based Tier 4 sampling (`OPS-02`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingCandidate {
    pub policy_id: String,
    pub block_id: String,
    pub reserve: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk_tags: Vec<String>,
}

/// Deterministic sampling configuration recorded on the governance report (`OPS-02`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingPopulationSpec {
    pub population_id: String,
    pub seed: u64,
    pub target_sample_size: usize,
    pub inclusion_rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub high_risk_strata: Vec<RiskStratumRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskStratumSelectionSummary {
    pub stratum_name: String,
    pub population_count: usize,
    pub selected_count: usize,
}

/// Reproducible deterministic sample selection plan (`OPS-02`, `REQ-201`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeterministicSamplePlan {
    pub population_id: String,
    pub population_size: usize,
    pub seed: u64,
    pub target_sample_size: usize,
    pub inclusion_rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub high_risk_strata: Vec<RiskStratumSelectionSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_ids: Vec<String>,
}

/// Deterministically select a risk-stratified sample keyed solely by
/// `(seed, population_id, stratum, policy_id)` so candidate ordering and
/// worker counts never alter selection (`OPS-02`, `REQ-302`).
pub fn select_deterministic_risk_sample(
    spec: &SamplingPopulationSpec,
    candidates: &[SamplingCandidate],
) -> DeterministicSamplePlan {
    let mut by_id: BTreeMap<String, SamplingCandidate> = BTreeMap::new();
    for c in candidates {
        by_id
            .entry(c.policy_id.clone())
            .or_insert_with(|| c.clone());
    }
    let sorted: Vec<SamplingCandidate> = by_id.into_values().collect();
    let cap = spec.target_sample_size.min(sorted.len());

    let mut chosen: BTreeSet<String> = BTreeSet::new();
    let mut strata_summaries = Vec::with_capacity(spec.high_risk_strata.len());

    for rule in &spec.high_risk_strata {
        let mut eligible: Vec<(String, &str)> = sorted
            .iter()
            .filter(|c| rule.matches(c))
            .map(|c| {
                let key = format!(
                    "{}:{}:{}:{}",
                    spec.seed, spec.population_id, rule.stratum_name, c.policy_id
                );
                (sha256_hex(key.as_bytes()), c.policy_id.as_str())
            })
            .collect();
        let pop_count = eligible.len();
        eligible.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

        let mut picked = 0usize;
        for (_, pid) in eligible {
            if chosen.len() >= cap || picked >= rule.quota {
                break;
            }
            if chosen.insert(pid.to_string()) {
                picked += 1;
            }
        }
        strata_summaries.push(RiskStratumSelectionSummary {
            stratum_name: rule.stratum_name.clone(),
            population_count: pop_count,
            selected_count: picked,
        });
    }

    if chosen.len() < cap {
        let mut base_ranked: Vec<(String, &str)> = sorted
            .iter()
            .filter(|c| !chosen.contains(&c.policy_id))
            .map(|c| {
                let key = format!("{}:{}:base:{}", spec.seed, spec.population_id, c.policy_id);
                (sha256_hex(key.as_bytes()), c.policy_id.as_str())
            })
            .collect();
        base_ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        for (_, pid) in base_ranked {
            if chosen.len() >= cap {
                break;
            }
            chosen.insert(pid.to_string());
        }
    }

    DeterministicSamplePlan {
        population_id: spec.population_id.clone(),
        population_size: sorted.len(),
        seed: spec.seed,
        target_sample_size: spec.target_sample_size,
        inclusion_rules: spec.inclusion_rules.clone(),
        high_risk_strata: strata_summaries,
        selected_ids: chosen.into_iter().collect(),
    }
}

/// Classification of evidence loss or retention truncation (`OPS-02`, `REQ-201`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceGapKind {
    ExceptionTruncated,
    StorageWriteFailure,
    MandatoryTierOmitted,
    SamplingPopulationMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceGapRecord {
    pub kind: EvidenceGapKind,
    pub affected_scope: String,
    pub expected_count: usize,
    pub retained_count: usize,
    pub detail: String,
}

/// Production-scale evidence retention rollup (`OPS-02`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRetentionSummary {
    pub total_success_count: usize,
    pub max_abs_residual: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_case_success_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained_success_sample_ids: Vec<String>,
    pub total_exception_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserved_exception_ids: Vec<String>,
    pub out_of_sample_exceptions_caught: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_gaps: Vec<EvidenceGapRecord>,
}

/// Benchmark scale tier (`OPS-03`, `REQ-301`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchmarkProfileKind {
    SmallRepresentative,
    ProductionScale,
    StressReview,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerformanceBudget {
    pub max_elapsed_ms: u64,
    pub max_memory_mib: f64,
    pub max_evidence_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlBenchmarkMeasurement {
    pub profile: BenchmarkProfileKind,
    pub policy_count: usize,
    pub projection_months: u32,
    pub worker_count: usize,
    pub controls_enabled: bool,
    pub coverage_lowered_for_budget: bool,
    pub elapsed_ms: u64,
    pub peak_memory_mib: f64,
    pub evidence_bytes: u64,
    pub retained_observation_count: usize,
    pub budget: PerformanceBudget,
    pub budget_exceeded: bool,
    pub affected_scope: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerDisposition {
    Approved,
    ApprovedWithConditions,
    Rejected,
    Pending,
}

impl ReviewerDisposition {
    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "approved" => Ok(Self::Approved),
            "approved_with_conditions" => Ok(Self::ApprovedWithConditions),
            "rejected" => Ok(Self::Rejected),
            "pending" => Ok(Self::Pending),
            other => Err(format!("unknown reviewer disposition '{other}'")),
        }
    }
}

/// Signed release governance summary (`OPS-03`, `REQ-301`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelReleaseReport {
    pub release_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_release_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_exceptions: Vec<String>,
    pub reviewer_role: String,
    pub reviewer_actor: String,
    pub disposition: ReviewerDisposition,
    pub reviewed_at_utc: String,
    pub rationale: String,
}

pub struct OperationsGovernanceInput {
    pub ops_id: String,
    pub require_release_review: bool,
    pub tier_schedule: Vec<ControlTierDefinition>,
    pub tiers_executed: Vec<ControlTier>,
    pub sample_plan: DeterministicSamplePlan,
    pub worker_counts_verified: Vec<usize>,
    pub worker_selection_invariant: bool,
    pub retention: EvidenceRetentionSummary,
    pub benchmarks: Vec<ControlBenchmarkMeasurement>,
    pub release_report: Option<ModelReleaseReport>,
}

/// Immutable operational control-tier, sampling, and benchmark report (`OPS-01..03`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationsGovernanceReport {
    pub format_version: String,
    pub ops_id: String,
    pub require_release_review: bool,
    pub tier_schedule: Vec<ControlTierDefinition>,
    pub tiers_executed: Vec<ControlTier>,
    pub sample_plan: DeterministicSamplePlan,
    pub worker_counts_verified: Vec<usize>,
    pub worker_selection_invariant: bool,
    pub retention: EvidenceRetentionSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub benchmarks: Vec<ControlBenchmarkMeasurement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_report: Option<ModelReleaseReport>,
    pub ops01_passed: bool,
    pub ops02_passed: bool,
    pub ops03_passed: bool,
    pub report_digest: String,
    pub detail: String,
}

impl OperationsGovernanceReport {
    pub const fn all_passed(&self) -> bool {
        self.ops01_passed && self.ops02_passed && self.ops03_passed
    }

    pub fn compute_digest(&self) -> String {
        #[derive(Serialize)]
        struct DigestPayload<'a> {
            format_version: &'a str,
            ops_id: &'a str,
            require_release_review: bool,
            tier_schedule: &'a [ControlTierDefinition],
            tiers_executed: &'a [ControlTier],
            sample_plan: &'a DeterministicSamplePlan,
            worker_counts_verified: &'a [usize],
            worker_selection_invariant: bool,
            retention: &'a EvidenceRetentionSummary,
            benchmarks: &'a [ControlBenchmarkMeasurement],
            release_report: &'a Option<ModelReleaseReport>,
            ops01_passed: bool,
            ops02_passed: bool,
            ops03_passed: bool,
        }
        let bytes = serde_json::to_vec(&DigestPayload {
            format_version: &self.format_version,
            ops_id: &self.ops_id,
            require_release_review: self.require_release_review,
            tier_schedule: &self.tier_schedule,
            tiers_executed: &self.tiers_executed,
            sample_plan: &self.sample_plan,
            worker_counts_verified: &self.worker_counts_verified,
            worker_selection_invariant: self.worker_selection_invariant,
            retention: &self.retention,
            benchmarks: &self.benchmarks,
            release_report: &self.release_report,
            ops01_passed: self.ops01_passed,
            ops02_passed: self.ops02_passed,
            ops03_passed: self.ops03_passed,
        })
        .unwrap_or_default();
        sha256_hex(&bytes)
    }

    pub fn verify_digest(&self) -> bool {
        !self.report_digest.is_empty() && self.compute_digest() == self.report_digest
    }
}

/// Evaluate operational tier scheduling (`OPS-01`), deterministic sampling &
/// evidence retention (`OPS-02`), and control benchmarks / release review (`OPS-03`).
pub fn evaluate_operations_governance(
    input: OperationsGovernanceInput,
) -> OperationsGovernanceReport {
    let mut ops01_ok = true;
    let mut ops02_ok = true;
    let mut ops03_ok = true;
    let mut errors = Vec::new();

    if input.ops_id.trim().is_empty() {
        ops01_ok = false;
        errors.push("ops_id must be non-empty".to_string());
    }

    let declared_tiers: BTreeSet<ControlTier> =
        input.tier_schedule.iter().map(|t| t.tier).collect();
    for tier in ControlTier::ALL {
        if !declared_tiers.contains(&tier) {
            ops01_ok = false;
            errors.push(format!(
                "missing canonical control tier '{}'",
                tier.as_str()
            ));
        }
    }
    for def in &input.tier_schedule {
        if def.accountable_role.trim().is_empty()
            || def.control_families.is_empty()
            || def.required_evidence.is_empty()
        {
            ops01_ok = false;
            errors.push(format!(
                "tier '{}' missing accountable_role, control_families, or required_evidence",
                def.tier.as_str()
            ));
        }
    }
    let exec_set: BTreeSet<ControlTier> = input.tiers_executed.iter().copied().collect();
    for tier in ControlTier::ALL
        .into_iter()
        .filter(|t| t.is_mandatory_every_run())
    {
        if !exec_set.contains(&tier) {
            ops01_ok = false;
            errors.push(format!(
                "mandatory every-run tier '{}' omitted from tiers_executed",
                tier.as_str()
            ));
        }
    }

    if input.sample_plan.population_id.trim().is_empty()
        || input.sample_plan.inclusion_rules.is_empty()
    {
        ops02_ok = false;
        errors.push("sample_plan requires non-empty population_id and inclusion_rules".to_string());
    }
    if !input.worker_selection_invariant {
        ops02_ok = false;
        errors.push("deterministic sample selection diverged across worker counts".to_string());
    }
    if !input.retention.max_abs_residual.is_finite() {
        ops02_ok = false;
        errors.push("retention.max_abs_residual must be finite".to_string());
    }
    if input.retention.preserved_exception_ids.len() != input.retention.total_exception_count {
        ops02_ok = false;
        errors.push(format!(
            "preserved exception count {} != total_exception_count {}",
            input.retention.preserved_exception_ids.len(),
            input.retention.total_exception_count
        ));
    }
    if !input.retention.evidence_gaps.is_empty() {
        ops02_ok = false;
        for gap in &input.retention.evidence_gaps {
            errors.push(format!(
                "evidence gap {:?} on '{}' (retained {}/{}): {}",
                gap.kind, gap.affected_scope, gap.retained_count, gap.expected_count, gap.detail
            ));
        }
    }

    let mut benchmarks = input.benchmarks;
    let mut seen_profiles: BTreeSet<BenchmarkProfileKind> = BTreeSet::new();
    for b in &mut benchmarks {
        seen_profiles.insert(b.profile);
        if !b.controls_enabled {
            ops03_ok = false;
            errors.push(format!(
                "benchmark '{:?}' ran with controls_enabled=false",
                b.profile
            ));
        }
        if b.coverage_lowered_for_budget {
            ops03_ok = false;
            errors.push(format!(
                "benchmark '{:?}' silently lowered control coverage for budget",
                b.profile
            ));
        }
        let over = !b.peak_memory_mib.is_finite()
            || !b.budget.max_memory_mib.is_finite()
            || b.elapsed_ms > b.budget.max_elapsed_ms
            || b.peak_memory_mib > b.budget.max_memory_mib
            || b.evidence_bytes > b.budget.max_evidence_bytes;
        if over || b.budget_exceeded {
            b.budget_exceeded = true;
            ops03_ok = false;
            errors.push(format!(
                "benchmark '{:?}' exceeded budget on '{}' (elapsed={}ms/{}ms, mem={:.2}/{:.2}MiB, bytes={}/{}, retained={})",
                b.profile,
                b.affected_scope,
                b.elapsed_ms,
                b.budget.max_elapsed_ms,
                b.peak_memory_mib,
                b.budget.max_memory_mib,
                b.evidence_bytes,
                b.budget.max_evidence_bytes,
                b.retained_observation_count
            ));
        }
    }

    if input.require_release_review {
        for req_prof in [
            BenchmarkProfileKind::SmallRepresentative,
            BenchmarkProfileKind::ProductionScale,
        ] {
            if !seen_profiles.contains(&req_prof) {
                ops03_ok = false;
                errors.push(format!(
                    "missing required release benchmark profile '{req_prof:?}'"
                ));
            }
        }
        match &input.release_report {
            None => {
                ops03_ok = false;
                errors.push("missing required ModelReleaseReport for release review".to_string());
            }
            Some(rep) => {
                if rep.release_id.trim().is_empty()
                    || rep.reviewer_actor.trim().is_empty()
                    || rep.rationale.trim().is_empty()
                {
                    ops03_ok = false;
                    errors.push(
                        "ModelReleaseReport missing release_id, reviewer_actor, or rationale"
                            .to_string(),
                    );
                }
                if rep.disposition != ReviewerDisposition::Approved {
                    ops03_ok = false;
                    errors.push(format!(
                        "ModelReleaseReport disposition is {:?} (expected Approved)",
                        rep.disposition
                    ));
                }
                if !rep.unresolved_exceptions.is_empty() {
                    ops03_ok = false;
                    errors.push(format!(
                        "ModelReleaseReport lists {} unresolved exceptions",
                        rep.unresolved_exceptions.len()
                    ));
                }
            }
        }
    }

    let detail = if errors.is_empty() {
        format!(
            "all 6 control tiers verified; sample={} policies across workers {:?}; {} benchmarks within budget",
            input.sample_plan.selected_ids.len(),
            input.worker_counts_verified,
            benchmarks.len()
        )
    } else {
        errors.join("; ")
    };

    let mut report = OperationsGovernanceReport {
        format_version: OPS_FORMAT_VERSION.to_string(),
        ops_id: input.ops_id,
        require_release_review: input.require_release_review,
        tier_schedule: input.tier_schedule,
        tiers_executed: input.tiers_executed,
        sample_plan: input.sample_plan,
        worker_counts_verified: input.worker_counts_verified,
        worker_selection_invariant: input.worker_selection_invariant,
        retention: input.retention,
        benchmarks,
        release_report: input.release_report,
        ops01_passed: ops01_ok,
        ops02_passed: ops02_ok,
        ops03_passed: ops03_ok,
        report_digest: String::new(),
        detail,
    };
    report.report_digest = report.compute_digest();
    report
}

/// Control catalog definitions `OPS-01..03` for `ControlCatalog v2026.12.19` (`#650`).
pub fn operations_control_definitions() -> Vec<ControlDefinition> {
    let rows: [(&str, &str, &str); 3] = [
        (
            "OPS-01",
            "Define six operational control tiers naming cadence, accountable role, families, and required evidence while running preflight, inline invariants, and post-run reconciliation on every applicable run",
            "all_six_tiers_defined && mandatory_tiers_1_to_3_executed",
        ),
        (
            "OPS-02",
            "Execute worker-invariant deterministic risk-based sampling, aggregate successful observations, preserve 100% of exception identities/evidence, and report any truncation or storage failure as an evidence gap",
            "worker_invariant_sample && exceptions_100pct_preserved && evidence_gaps_empty",
        ),
        (
            "OPS-03",
            "Benchmark small and production-scale portfolios with controls enabled against agreed budgets without lowering coverage and require a signed ModelReleaseReport for clean release",
            "benchmarks_present_and_within_budget && !coverage_lowered && approved_release_report",
        ),
    ];

    rows.into_iter()
        .map(
            |(control_id, business_purpose, comparison_rule)| ControlDefinition {
                control_id: control_id.to_string(),
                owner_role: "model_validation".to_string(),
                business_purpose: business_purpose.to_string(),
                applicable_products: ProductApplicability::All,
                applicable_bases: BasisApplicability::All,
                scope: ControlScope::Run,
                frequency: ControlFrequency::PostPersistence,
                severity: ControlSeverity::Required,
                comparison_rule: comparison_rule.to_string(),
                required_evidence: vec![OPS_EVIDENCE_KEY.to_string()],
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };

    fn sample_spec() -> SamplingPopulationSpec {
        SamplingPopulationSpec {
            population_id: "q4_ul_pop".into(),
            seed: 20261215,
            target_sample_size: 4,
            inclusion_rules: vec![
                "active_or_new_business".into(),
                "high_reserve_stratum".into(),
            ],
            high_risk_strata: vec![RiskStratumRule {
                stratum_name: "large_reserve".into(),
                min_reserve_threshold: Some(100_000.0),
                required_risk_tag: Some("complex_rider".into()),
                quota: 2,
            }],
        }
    }

    fn sample_candidates() -> Vec<SamplingCandidate> {
        vec![
            SamplingCandidate {
                policy_id: "P01".into(),
                block_id: "UL".into(),
                reserve: 25_000.0,
                risk_tags: vec![],
            },
            SamplingCandidate {
                policy_id: "P02".into(),
                block_id: "UL".into(),
                reserve: 150_000.0,
                risk_tags: vec!["complex_rider".into()],
            },
            SamplingCandidate {
                policy_id: "P03".into(),
                block_id: "UL".into(),
                reserve: 40_000.0,
                risk_tags: vec![],
            },
            SamplingCandidate {
                policy_id: "P04".into(),
                block_id: "UL".into(),
                reserve: 200_000.0,
                risk_tags: vec!["complex_rider".into()],
            },
            SamplingCandidate {
                policy_id: "P05".into(),
                block_id: "UL".into(),
                reserve: 180_000.0,
                risk_tags: vec!["complex_rider".into()],
            },
            SamplingCandidate {
                policy_id: "P06".into(),
                block_id: "UL".into(),
                reserve: 12_000.0,
                risk_tags: vec![],
            },
        ]
    }

    fn ok_benchmark(profile: BenchmarkProfileKind, policies: usize) -> ControlBenchmarkMeasurement {
        ControlBenchmarkMeasurement {
            profile,
            policy_count: policies,
            projection_months: 12,
            worker_count: 4,
            controls_enabled: true,
            coverage_lowered_for_budget: false,
            elapsed_ms: 120,
            peak_memory_mib: 48.0,
            evidence_bytes: 8_192,
            retained_observation_count: policies,
            budget: PerformanceBudget {
                max_elapsed_ms: 5_000,
                max_memory_mib: 512.0,
                max_evidence_bytes: 1_048_576,
            },
            budget_exceeded: false,
            affected_scope: "full_portfolio".into(),
        }
    }

    fn ok_release_report() -> ModelReleaseReport {
        ModelReleaseReport {
            release_id: "rel-2026q4".into(),
            baseline_release_id: Some("rel-2026q3".into()),
            changes: vec!["v2026.12.19 control tiers".into()],
            omissions: Vec::new(),
            unresolved_exceptions: Vec::new(),
            reviewer_role: "chief_actuary".into(),
            reviewer_actor: "chief@carrier.example".into(),
            disposition: ReviewerDisposition::Approved,
            reviewed_at_utc: "2026-12-15T18:30:00Z".into(),
            rationale: "all tiers and production benchmarks verified".into(),
        }
    }

    #[test]
    fn sampling_is_invariant_across_input_order_and_includes_strata() {
        let spec = sample_spec();
        let c1 = sample_candidates();
        let mut c2 = c1.clone();
        c2.reverse();
        c2.rotate_left(2);

        let plan1 = select_deterministic_risk_sample(&spec, &c1);
        let plan2 = select_deterministic_risk_sample(&spec, &c2);
        assert_eq!(plan1, plan2);
        assert_eq!(plan1.selected_ids.len(), 4);
        assert_eq!(plan1.high_risk_strata[0].population_count, 3);
        assert_eq!(plan1.high_risk_strata[0].selected_count, 2);
    }

    #[test]
    fn clean_governance_passes_all_checks_and_verifies_digest() {
        let plan = select_deterministic_risk_sample(&sample_spec(), &sample_candidates());
        let mut report = evaluate_operations_governance(OperationsGovernanceInput {
            ops_id: "ops-clean".into(),
            require_release_review: true,
            tier_schedule: canonical_six_tier_schedule(),
            tiers_executed: vec![
                ControlTier::Preflight,
                ControlTier::InlineInvariants,
                ControlTier::PostRunReconciliation,
                ControlTier::RiskBasedSample,
            ],
            sample_plan: plan,
            worker_counts_verified: vec![1, 4],
            worker_selection_invariant: true,
            retention: EvidenceRetentionSummary {
                total_success_count: 1000,
                max_abs_residual: 1e-9,
                worst_case_success_id: Some("P03".into()),
                retained_success_sample_ids: vec!["P03".into()],
                total_exception_count: 1,
                preserved_exception_ids: vec!["EXC-OUT-OF-SAMPLE".into()],
                out_of_sample_exceptions_caught: 1,
                evidence_gaps: Vec::new(),
            },
            benchmarks: vec![
                ok_benchmark(BenchmarkProfileKind::SmallRepresentative, 100),
                ok_benchmark(BenchmarkProfileKind::ProductionScale, 10_000),
            ],
            release_report: Some(ok_release_report()),
        });

        assert!(report.all_passed());
        assert!(report.verify_digest());
        report.ops_id = "tampered".into();
        assert!(!report.verify_digest());
    }

    #[test]
    fn storage_gap_missing_benchmark_and_budget_breach_block_clean_review() {
        let plan = select_deterministic_risk_sample(&sample_spec(), &sample_candidates());
        let mut over = ok_benchmark(BenchmarkProfileKind::SmallRepresentative, 100);
        over.elapsed_ms = 9_999;

        let rep = evaluate_operations_governance(OperationsGovernanceInput {
            ops_id: "ops-fail".into(),
            require_release_review: true,
            tier_schedule: canonical_six_tier_schedule(),
            tiers_executed: vec![
                ControlTier::Preflight,
                ControlTier::InlineInvariants,
                ControlTier::PostRunReconciliation,
            ],
            sample_plan: plan,
            worker_counts_verified: vec![1, 4],
            worker_selection_invariant: true,
            retention: EvidenceRetentionSummary {
                total_success_count: 500,
                max_abs_residual: 0.0,
                worst_case_success_id: None,
                retained_success_sample_ids: Vec::new(),
                total_exception_count: 1,
                preserved_exception_ids: vec!["E1".into()],
                out_of_sample_exceptions_caught: 0,
                evidence_gaps: vec![EvidenceGapRecord {
                    kind: EvidenceGapKind::StorageWriteFailure,
                    affected_scope: "clickhouse_traces".into(),
                    expected_count: 500,
                    retained_count: 420,
                    detail: "lost 80 telemetry writes".into(),
                }],
            },
            // ProductionScale intentionally omitted AND SmallRepresentative exceeds budget.
            benchmarks: vec![over],
            release_report: Some(ok_release_report()),
        });

        assert!(rep.ops01_passed);
        assert!(!rep.ops02_passed);
        assert!(!rep.ops03_passed);
        assert!(rep.benchmarks[0].budget_exceeded);
        assert!(rep.detail.contains("clickhouse_traces"));
        assert!(rep.detail.contains("ProductionScale"));
    }

    #[test]
    fn missing_ops_evidence_blocks_and_catalog_stays_v2026_12_18_until_pr3() {
        let ops_cat =
            ControlCatalog::try_new("2026.12.19-test", operations_control_definitions()).unwrap();
        assert_eq!(ops_cat.controls.len(), 3);
        let inputs: BTreeMap<String, ControlCheckInput> = ops_cat
            .controls
            .iter()
            .map(|c| {
                (
                    c.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        let report = ops_cat.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &report, None),
            PublicationStatus::Blocked
        );

        assert_eq!(ControlCatalog::current().catalog_version, "2026.12.19");
        assert_eq!(ControlCatalog::current().controls.len(), 61);
    }
}
