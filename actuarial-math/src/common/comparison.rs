//! Manifest-first valuation run comparison, stable-ID hierarchical diffing,
//! confounding detection, and `#640` bridge driver handoff (`spec/run-comparison/`, `#648` CMP-01..03).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::manifest::RunManifest;
use super::numerical::{DeterministicPointOutcome, NumericalPolicy, compare_deterministic_value};

pub const COMPARISON_EVIDENCE_KEY: &str = "run_comparison";
pub const COMPARISON_FORMAT_VERSION: &str = "v1";
pub const MAX_STORED_COMPARISON_DELTAS: usize = 512;
const ZERO_BASE_EPS: f64 = 1e-15;

#[inline]
fn finite_or_zero(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

/// High-level category of an input, assumption, rule, or execution change between runs (`CMP-01`, `CMP-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeDriverCategory {
    Population,
    ProjectionDates,
    MortalityAssumption,
    LapseAssumption,
    CreditOrEconomicScenario,
    ValuationRuleEdition,
    ProductOrPricingDefinition,
    AccountMapping,
    ReinvestmentOrHedging,
    Reinsurance,
    ExecutionPathOrDevice,
    NumericalOrControlPolicy,
    RandomSeed,
    EngineBuild,
    OtherConfig,
}

impl ChangeDriverCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Population => "population",
            Self::ProjectionDates => "projection_dates",
            Self::MortalityAssumption => "mortality_assumption",
            Self::LapseAssumption => "lapse_assumption",
            Self::CreditOrEconomicScenario => "credit_or_economic_scenario",
            Self::ValuationRuleEdition => "valuation_rule_edition",
            Self::ProductOrPricingDefinition => "product_or_pricing_definition",
            Self::AccountMapping => "account_mapping",
            Self::ReinvestmentOrHedging => "reinvestment_or_hedging",
            Self::Reinsurance => "reinsurance",
            Self::ExecutionPathOrDevice => "execution_path_or_device",
            Self::NumericalOrControlPolicy => "numerical_or_control_policy",
            Self::RandomSeed => "random_seed",
            Self::EngineBuild => "engine_build",
            Self::OtherConfig => "other_config",
        }
    }

    pub fn parse_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "population" => Ok(Self::Population),
            "projection_dates" => Ok(Self::ProjectionDates),
            "mortality" | "mortality_assumption" => Ok(Self::MortalityAssumption),
            "lapse" | "lapse_assumption" => Ok(Self::LapseAssumption),
            "scenario" | "credit_or_economic_scenario" => Ok(Self::CreditOrEconomicScenario),
            "edition" | "valuation_rule" | "valuation_rule_edition" => {
                Ok(Self::ValuationRuleEdition)
            }
            "product" | "product_or_pricing_definition" => Ok(Self::ProductOrPricingDefinition),
            "mapping" | "account_mapping" => Ok(Self::AccountMapping),
            "reinvestment" | "hedging" | "reinvestment_or_hedging" => {
                Ok(Self::ReinvestmentOrHedging)
            }
            "reinsurance" => Ok(Self::Reinsurance),
            "execution" | "device" | "execution_path_or_device" => Ok(Self::ExecutionPathOrDevice),
            "numerical_policy" | "numerical_or_control_policy" => {
                Ok(Self::NumericalOrControlPolicy)
            }
            "seed" | "random_seed" => Ok(Self::RandomSeed),
            "engine_build" => Ok(Self::EngineBuild),
            "other_config" => Ok(Self::OtherConfig),
            other => Err(format!("unknown ChangeDriverCategory '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonScopeLevel {
    Portfolio,
    Block,
    Basis,
    Scenario,
    Policy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityMatchStatus {
    Common,
    Added,
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlignmentAxis {
    Currency,
    IdentifierScheme,
    Weighting,
    ValuationScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionClassification {
    Identical,
    SingleFactorIsolated,
    Confounded,
    UnexplainedDivergence,
    IncompleteEvidence,
}

/// Defined percentage change or explicit zero-base marker (never NaN/Inf or misleading 0% on 0 -> nonzero).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PctChange {
    Defined { ratio: f64 },
    UndefinedZeroBase,
}

pub fn compute_pct_change(baseline: f64, candidate: f64) -> Option<PctChange> {
    if !baseline.is_finite() || !candidate.is_finite() {
        return None;
    }
    if baseline.abs() <= ZERO_BASE_EPS {
        Some(PctChange::UndefinedZeroBase)
    } else {
        Some(PctChange::Defined {
            ratio: (candidate - baseline) / baseline.abs(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlignmentDeclaration {
    pub axis: AlignmentAxis,
    pub baseline_label: String,
    pub candidate_label: String,
    pub mapping_rule: String,
    pub approved_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonScopeMetadata {
    pub currency: String,
    pub identifier_scheme: String,
    pub weighting: String,
    pub valuation_scope: String,
}

impl Default for ComparisonScopeMetadata {
    fn default() -> Self {
        Self {
            currency: "USD".to_string(),
            identifier_scheme: "policy_id".to_string(),
            weighting: "equal_weight".to_string(),
            valuation_scope: "full_portfolio".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFieldChange {
    pub field: String,
    pub category: ChangeDriverCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_value: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CohortRuleDelta {
    pub cohort_key: String,
    pub basis: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_edition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_edition: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDiff {
    pub baseline_run_id: String,
    pub candidate_run_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<ManifestFieldChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_categories: Vec<ChangeDriverCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_cohorts: Vec<CohortRuleDelta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unaligned_axes: Vec<AlignmentAxis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_alignments: Vec<AlignmentDeclaration>,
    pub execution_path_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_or_completeness_gap: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedObservationKey {
    pub level: ComparisonScopeLevel,
    pub scope_id: String,
    pub metric_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_index: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObservedMetricSeries {
    pub key: ScopedObservationKey,
    pub value: f64,
    pub monthly_values: Vec<(u32, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricDeltaRecord {
    pub key: ScopedObservationKey,
    pub match_status: EntityMatchStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_value: Option<f64>,
    pub signed_delta: f64,
    pub abs_delta: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pct_change: Option<PctChange>,
    pub within_tolerance: bool,
    pub material_change: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_differing_month: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StableIdDiffSummary {
    pub level: ComparisonScopeLevel,
    pub common_count: usize,
    pub added_count: usize,
    pub removed_count: usize,
    pub gross_added_value: f64,
    pub gross_removed_value: f64,
    pub material_common_diff_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_differing_month: Option<u32>,
}

/// Non-double-counted contribution record ready for `#640` reserve movement bridges.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeDriverContribution {
    pub contribution_key: String,
    pub driver_category: ChangeDriverCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_month: Option<u32>,
    pub block_id: String,
    pub basis: String,
    pub scenario_index: u32,
    pub signed_delta: f64,
    pub isolated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_order_index: Option<u32>,
}

pub struct RunComparisonInput<'a> {
    pub compare_id: String,
    pub baseline: &'a RunManifest,
    pub candidate: &'a RunManifest,
    pub baseline_scope: ComparisonScopeMetadata,
    pub candidate_scope: ComparisonScopeMetadata,
    pub alignments: &'a [AlignmentDeclaration],
    pub policy: &'a NumericalPolicy,
    pub baseline_series: &'a [ObservedMetricSeries],
    pub candidate_series: &'a [ObservedMetricSeries],
    pub claimed_single_driver: Option<ChangeDriverCategory>,
    pub isolated_rerun_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunComparisonReport {
    pub format_version: String,
    pub compare_id: String,
    pub baseline_run_id: String,
    pub candidate_run_id: String,
    pub manifest_diff: ManifestDiff,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_single_driver: Option<ChangeDriverCategory>,
    pub isolated_rerun_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolated_rerun_id: Option<String>,
    pub classification: AttributionClassification,
    pub nonfinite_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summaries_by_level: Vec<StableIdDiffSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deltas: Vec<MetricDeltaRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergence: Option<MetricDeltaRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bridge_contributions: Vec<BridgeDriverContribution>,
    pub numerical_policy_hash: String,
    pub cmp01_passed: bool,
    pub cmp02_passed: bool,
    pub cmp03_passed: bool,
    pub detail: String,
}

impl RunComparisonReport {
    pub fn all_passed(&self) -> bool {
        self.cmp01_passed && self.cmp02_passed && self.cmp03_passed
    }
}

fn push_change_if_diff(
    changes: &mut Vec<ManifestFieldChange>,
    field: &str,
    category: ChangeDriverCategory,
    b: Option<String>,
    c: Option<String>,
    detail: &str,
) {
    if b != c {
        changes.push(ManifestFieldChange {
            field: field.to_string(),
            category,
            baseline_value: b,
            candidate_value: c,
            detail: detail.to_string(),
        });
    }
}

fn map_digest(m: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    for (k, v) in m {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

fn classify_rate_table_key(key: &str) -> ChangeDriverCategory {
    let lower = key.to_ascii_lowercase();
    if lower.contains("mortality") || lower.contains("qx") || lower.contains("improvement") {
        ChangeDriverCategory::MortalityAssumption
    } else if lower.contains("lapse") || lower.contains("surrender") {
        ChangeDriverCategory::LapseAssumption
    } else if lower.contains("scenario") || lower.contains("yield") || lower.contains("credit") {
        ChangeDriverCategory::CreditOrEconomicScenario
    } else {
        ChangeDriverCategory::OtherConfig
    }
}

fn check_axis_alignment(
    axis: AlignmentAxis,
    b: &str,
    c: &str,
    alignments: &[AlignmentDeclaration],
    unaligned: &mut Vec<AlignmentAxis>,
    applied: &mut Vec<AlignmentDeclaration>,
) {
    if b == c {
        return;
    }
    if let Some(decl) = alignments.iter().find(|a| {
        a.axis == axis
            && a.baseline_label == b
            && a.candidate_label == c
            && !a.mapping_rule.trim().is_empty()
            && !a.approved_by.trim().is_empty()
    }) {
        applied.push(decl.clone());
    } else {
        unaligned.push(axis);
    }
}

/// Compare baseline and candidate `RunManifest`s before comparing output numbers (`CMP-01`).
pub fn compare_run_manifests(
    baseline: &RunManifest,
    candidate: &RunManifest,
    baseline_meta: &ComparisonScopeMetadata,
    candidate_meta: &ComparisonScopeMetadata,
    alignments: &[AlignmentDeclaration],
) -> ManifestDiff {
    let mut changes = Vec::new();
    let mut unaligned_axes = Vec::new();
    let mut applied_alignments = Vec::new();

    check_axis_alignment(
        AlignmentAxis::Currency,
        &baseline_meta.currency,
        &candidate_meta.currency,
        alignments,
        &mut unaligned_axes,
        &mut applied_alignments,
    );
    check_axis_alignment(
        AlignmentAxis::IdentifierScheme,
        &baseline_meta.identifier_scheme,
        &candidate_meta.identifier_scheme,
        alignments,
        &mut unaligned_axes,
        &mut applied_alignments,
    );
    check_axis_alignment(
        AlignmentAxis::Weighting,
        &baseline_meta.weighting,
        &candidate_meta.weighting,
        alignments,
        &mut unaligned_axes,
        &mut applied_alignments,
    );
    check_axis_alignment(
        AlignmentAxis::ValuationScope,
        &baseline_meta.valuation_scope,
        &candidate_meta.valuation_scope,
        alignments,
        &mut unaligned_axes,
        &mut applied_alignments,
    );

    if baseline.total_policies != candidate.total_policies
        || baseline.successful_policies != candidate.successful_policies
        || baseline.failed_policies != candidate.failed_policies
        || baseline.blocks_processed != candidate.blocks_processed
    {
        changes.push(ManifestFieldChange {
            field: "population_counts".into(),
            category: ChangeDriverCategory::Population,
            baseline_value: Some(format!(
                "total={} ok={} fail={} blocks={}",
                baseline.total_policies,
                baseline.successful_policies,
                baseline.failed_policies,
                baseline.blocks_processed
            )),
            candidate_value: Some(format!(
                "total={} ok={} fail={} blocks={}",
                candidate.total_policies,
                candidate.successful_policies,
                candidate.failed_policies,
                candidate.blocks_processed
            )),
            detail: "population or block counts changed".into(),
        });
    }

    push_change_if_diff(
        &mut changes,
        "projection_start_date",
        ChangeDriverCategory::ProjectionDates,
        Some(baseline.projection_start_date.to_string()),
        Some(candidate.projection_start_date.to_string()),
        "projection start date changed",
    );

    push_change_if_diff(
        &mut changes,
        "product_hashes",
        ChangeDriverCategory::ProductOrPricingDefinition,
        Some(map_digest(&baseline.product_hashes)),
        Some(map_digest(&candidate.product_hashes)),
        "product definition hash map changed",
    );

    // Rate table hashes partitioned by mortality vs lapse vs scenario vs other.
    let all_rt: BTreeSet<&String> = baseline
        .rate_table_hashes
        .keys()
        .chain(candidate.rate_table_hashes.keys())
        .collect();
    for k in all_rt {
        let bv = baseline.rate_table_hashes.get(k).cloned();
        let cv = candidate.rate_table_hashes.get(k).cloned();
        if bv != cv {
            changes.push(ManifestFieldChange {
                field: format!("rate_table:{k}"),
                category: classify_rate_table_key(k),
                baseline_value: bv,
                candidate_value: cv,
                detail: format!("rate table '{k}' changed"),
            });
        }
    }

    if baseline.assumption_hashes != candidate.assumption_hashes
        || baseline.lineage_fingerprints != candidate.lineage_fingerprints
    {
        changes.push(ManifestFieldChange {
            field: "assumptions_and_lineage".into(),
            category: ChangeDriverCategory::OtherConfig,
            baseline_value: Some(map_digest(&baseline.assumption_hashes)),
            candidate_value: Some(map_digest(&candidate.assumption_hashes)),
            detail: "assumption bundle or lineage fingerprints changed".into(),
        });
    }

    // Valuation rules & cohort highlights.
    let mut affected_cohorts = Vec::new();
    let cohort_keys: BTreeSet<&String> = baseline
        .resolved_valuation_rules
        .keys()
        .chain(candidate.resolved_valuation_rules.keys())
        .collect();
    for ck in cohort_keys {
        let b_bases = baseline.resolved_valuation_rules.get(ck);
        let c_bases = candidate.resolved_valuation_rules.get(ck);
        let mut bases = BTreeSet::new();
        if let Some(m) = b_bases {
            bases.extend(m.keys());
        }
        if let Some(m) = c_bases {
            bases.extend(m.keys());
        }
        for basis in bases {
            let br = b_bases.and_then(|m| m.get(basis));
            let cr = c_bases.and_then(|m| m.get(basis));
            if br != cr {
                affected_cohorts.push(CohortRuleDelta {
                    cohort_key: ck.clone(),
                    basis: basis.clone(),
                    baseline_rule: br.map(|r| r.rule_id.clone()),
                    candidate_rule: cr.map(|r| r.rule_id.clone()),
                    baseline_edition: br.map(|r| r.edition.clone()),
                    candidate_edition: cr.map(|r| r.edition.clone()),
                });
            }
        }
    }
    if !affected_cohorts.is_empty() {
        changes.push(ManifestFieldChange {
            field: "resolved_valuation_rules".into(),
            category: ChangeDriverCategory::ValuationRuleEdition,
            baseline_value: Some(format!(
                "{} cohort entries",
                baseline.resolved_valuation_rules.len()
            )),
            candidate_value: Some(format!(
                "{} cohort entries",
                candidate.resolved_valuation_rules.len()
            )),
            detail: format!(
                "{} valuation cohort rule/edition delta(s)",
                affected_cohorts.len()
            ),
        });
    }

    push_change_if_diff(
        &mut changes,
        "account_mapping_hash",
        ChangeDriverCategory::AccountMapping,
        baseline.account_mapping_hash.clone(),
        candidate.account_mapping_hash.clone(),
        "account mapping or chart hash changed",
    );

    if baseline.reinvestment_modes != candidate.reinvestment_modes
        || baseline.dynamic_hedging != candidate.dynamic_hedging
        || baseline.krd_optimization != candidate.krd_optimization
    {
        changes.push(ManifestFieldChange {
            field: "reinvestment_and_hedging".into(),
            category: ChangeDriverCategory::ReinvestmentOrHedging,
            baseline_value: Some(map_digest(&baseline.reinvestment_modes)),
            candidate_value: Some(map_digest(&candidate.reinvestment_modes)),
            detail: "reinvestment or dynamic hedging configuration changed".into(),
        });
    }

    if baseline.reinsurance != candidate.reinsurance {
        changes.push(ManifestFieldChange {
            field: "reinsurance".into(),
            category: ChangeDriverCategory::Reinsurance,
            baseline_value: baseline.reinsurance.as_ref().map(|r| r.config_hash.clone()),
            candidate_value: candidate
                .reinsurance
                .as_ref()
                .map(|r| r.config_hash.clone()),
            detail: "reinsurance treaty config changed".into(),
        });
    }

    let b_exec = format!(
        "gpu={:?}|rw={:?}|cte={:?}|rec={:?}|krd={:?}",
        baseline
            .gpu_dispatch
            .as_ref()
            .map(|g| (&g.attached, &g.backend, &g.device)),
        baseline.remote_workers,
        baseline.cte_aggregation_grouping,
        baseline.reconciliation_mode,
        baseline.krd_method
    );
    let c_exec = format!(
        "gpu={:?}|rw={:?}|cte={:?}|rec={:?}|krd={:?}",
        candidate
            .gpu_dispatch
            .as_ref()
            .map(|g| (&g.attached, &g.backend, &g.device)),
        candidate.remote_workers,
        candidate.cte_aggregation_grouping,
        candidate.reconciliation_mode,
        candidate.krd_method
    );
    let execution_path_changed = b_exec != c_exec;
    push_change_if_diff(
        &mut changes,
        "execution_path",
        ChangeDriverCategory::ExecutionPathOrDevice,
        Some(b_exec),
        Some(c_exec),
        "execution hardware, worker, or aggregation path changed",
    );

    let b_pol = (
        baseline
            .numerical_policy
            .as_ref()
            .map(|p| p.policy_hash.as_str()),
        baseline
            .control_report
            .as_ref()
            .map(|c| c.catalog_hash.as_str()),
    );
    let c_pol = (
        candidate
            .numerical_policy
            .as_ref()
            .map(|p| p.policy_hash.as_str()),
        candidate
            .control_report
            .as_ref()
            .map(|c| c.catalog_hash.as_str()),
    );
    if b_pol != c_pol {
        changes.push(ManifestFieldChange {
            field: "numerical_or_control_policy".into(),
            category: ChangeDriverCategory::NumericalOrControlPolicy,
            baseline_value: Some(format!("{b_pol:?}")),
            candidate_value: Some(format!("{c_pol:?}")),
            detail: "numerical policy or control catalog version/hash changed".into(),
        });
    }

    let b_seed = baseline
        .replay_provenance
        .as_ref()
        .map(|p| &p.nested_dependencies.seed_derivation_formula);
    let c_seed = candidate
        .replay_provenance
        .as_ref()
        .map(|p| &p.nested_dependencies.seed_derivation_formula);
    if b_seed != c_seed {
        changes.push(ManifestFieldChange {
            field: "random_seed_formula".into(),
            category: ChangeDriverCategory::RandomSeed,
            baseline_value: b_seed.cloned(),
            candidate_value: c_seed.cloned(),
            detail: "RNG seed derivation or stream spec changed".into(),
        });
    }

    push_change_if_diff(
        &mut changes,
        "engine_build",
        ChangeDriverCategory::EngineBuild,
        baseline.engine_build.as_ref().map(|b| b.git_sha.clone()),
        candidate.engine_build.as_ref().map(|b| b.git_sha.clone()),
        "engine build git SHA changed",
    );

    let mut cat_set = BTreeSet::new();
    for ch in &changes {
        cat_set.insert(ch.category);
    }

    let quality_or_completeness_gap = [("baseline", baseline), ("candidate", candidate)]
        .into_iter()
        .find_map(|(side, m)| {
            if m.status != "completed" {
                Some(format!("{side} run status is '{}'", m.status))
            } else if m.result_quality.is_some_and(|q| {
                matches!(
                    q,
                    super::controls::ResultQuality::Incomplete
                        | super::controls::ResultQuality::Failed
                )
            }) {
                Some(format!("{side} result_quality is {:?}", m.result_quality))
            } else {
                None
            }
        });

    ManifestDiff {
        baseline_run_id: baseline.run_id.clone(),
        candidate_run_id: candidate.run_id.clone(),
        changes,
        changed_categories: cat_set.into_iter().collect(),
        affected_cohorts,
        unaligned_axes,
        applied_alignments,
        execution_path_changed,
        quality_or_completeness_gap,
    }
}

fn find_first_differing_month(
    base_months: &[(u32, f64)],
    cand_months: &[(u32, f64)],
    rule: &super::numerical::DeterministicRule,
    nonfinite_count: &mut usize,
) -> Option<u32> {
    let mut b_map: BTreeMap<u32, f64> = BTreeMap::new();
    for &(m, v) in base_months {
        b_map.insert(m, v);
    }
    let mut c_map: BTreeMap<u32, f64> = BTreeMap::new();
    for &(m, v) in cand_months {
        c_map.insert(m, v);
    }
    let all_months: BTreeSet<u32> = b_map.keys().chain(c_map.keys()).copied().collect();
    for m in all_months {
        match (b_map.get(&m), c_map.get(&m)) {
            (Some(&bv), Some(&cv)) => match compare_deterministic_value(rule, bv, cv) {
                DeterministicPointOutcome::Passed { .. } => {}
                DeterministicPointOutcome::FailedNonFinite { .. } => {
                    *nonfinite_count += 1;
                    return Some(m);
                }
                DeterministicPointOutcome::FailedTolerance { .. } => return Some(m),
            },
            _ => return Some(m),
        }
    }
    None
}

fn bridge_key(
    category: ChangeDriverCategory,
    period_month: Option<u32>,
    block_id: &str,
    basis: &str,
    scenario_index: u32,
) -> String {
    let raw = format!(
        "{}|{}|{}|{}|{}",
        category.as_str(),
        match period_month {
            Some(m) => m.to_string(),
            None => "all".to_string(),
        },
        block_id,
        basis,
        scenario_index
    );
    hex::encode(Sha256::digest(raw.as_bytes()))
}

/// Execute full manifest-first, stable-ID, `#642`-materiality run comparison (`CMP-01..03`).
pub fn evaluate_run_comparison(input: RunComparisonInput<'_>) -> RunComparisonReport {
    let manifest_diff = compare_run_manifests(
        input.baseline,
        input.candidate,
        &input.baseline_scope,
        &input.candidate_scope,
        input.alignments,
    );

    let mut base_map: BTreeMap<ScopedObservationKey, &ObservedMetricSeries> = BTreeMap::new();
    for s in input.baseline_series {
        base_map.insert(s.key.clone(), s);
    }
    let mut cand_map: BTreeMap<ScopedObservationKey, &ObservedMetricSeries> = BTreeMap::new();
    for s in input.candidate_series {
        cand_map.insert(s.key.clone(), s);
    }
    let all_keys: BTreeSet<ScopedObservationKey> =
        base_map.keys().chain(cand_map.keys()).cloned().collect();

    let mut deltas = Vec::new();
    let mut nonfinite_count = 0usize;
    let mut level_acc: BTreeMap<ComparisonScopeLevel, StableIdDiffSummary> = BTreeMap::new();

    for key in all_keys {
        let b_opt = base_map.get(&key).copied();
        let c_opt = cand_map.get(&key).copied();
        let summary = level_acc
            .entry(key.level)
            .or_insert_with(|| StableIdDiffSummary {
                level: key.level,
                common_count: 0,
                added_count: 0,
                removed_count: 0,
                gross_added_value: 0.0,
                gross_removed_value: 0.0,
                material_common_diff_count: 0,
                first_differing_month: None,
            });

        let rec = match (b_opt, c_opt) {
            (Some(b), Some(c)) => {
                summary.common_count += 1;
                let rule_opt = input
                    .policy
                    .metric(&key.metric_id)
                    .ok()
                    .and_then(|p| p.deterministic.as_ref());
                let (within_tol, nonfinite) = match rule_opt {
                    Some(rule) => match compare_deterministic_value(rule, b.value, c.value) {
                        DeterministicPointOutcome::Passed { .. } => (true, false),
                        DeterministicPointOutcome::FailedNonFinite { .. } => (false, true),
                        DeterministicPointOutcome::FailedTolerance { .. } => (false, false),
                    },
                    None => {
                        if !b.value.is_finite() || !c.value.is_finite() {
                            (false, true)
                        } else {
                            ((b.value - c.value).abs() <= ZERO_BASE_EPS, false)
                        }
                    }
                };
                if nonfinite {
                    nonfinite_count += 1;
                }
                let first_month = match rule_opt {
                    Some(rule) => find_first_differing_month(
                        &b.monthly_values,
                        &c.monthly_values,
                        rule,
                        &mut nonfinite_count,
                    ),
                    None => None,
                };
                let material_change = !within_tol;
                if material_change {
                    summary.material_common_diff_count += 1;
                    if let Some(fm) = first_month {
                        summary.first_differing_month =
                            Some(summary.first_differing_month.map_or(fm, |cur| cur.min(fm)));
                    }
                }
                let raw_diff = c.value - b.value;
                MetricDeltaRecord {
                    key,
                    match_status: EntityMatchStatus::Common,
                    baseline_value: b.value.is_finite().then_some(b.value),
                    candidate_value: c.value.is_finite().then_some(c.value),
                    signed_delta: finite_or_zero(raw_diff),
                    abs_delta: finite_or_zero(raw_diff.abs()),
                    pct_change: compute_pct_change(b.value, c.value),
                    within_tolerance: within_tol,
                    material_change,
                    first_differing_month: first_month,
                }
            }
            (None, Some(c)) => {
                summary.added_count += 1;
                if !c.value.is_finite() {
                    nonfinite_count += 1;
                }
                summary.gross_added_value += finite_or_zero(c.value);
                MetricDeltaRecord {
                    key,
                    match_status: EntityMatchStatus::Added,
                    baseline_value: None,
                    candidate_value: c.value.is_finite().then_some(c.value),
                    signed_delta: finite_or_zero(c.value),
                    abs_delta: finite_or_zero(c.value.abs()),
                    pct_change: Some(PctChange::UndefinedZeroBase),
                    within_tolerance: false,
                    material_change: true,
                    first_differing_month: c.monthly_values.first().map(|&(m, _)| m),
                }
            }
            (Some(b), None) => {
                summary.removed_count += 1;
                if !b.value.is_finite() {
                    nonfinite_count += 1;
                }
                summary.gross_removed_value += finite_or_zero(b.value);
                MetricDeltaRecord {
                    key,
                    match_status: EntityMatchStatus::Removed,
                    baseline_value: b.value.is_finite().then_some(b.value),
                    candidate_value: None,
                    signed_delta: finite_or_zero(-b.value),
                    abs_delta: finite_or_zero(b.value.abs()),
                    pct_change: Some(PctChange::UndefinedZeroBase),
                    within_tolerance: false,
                    material_change: true,
                    first_differing_month: b.monthly_values.first().map(|&(m, _)| m),
                }
            }
            (None, None) => unreachable!(),
        };
        deltas.push(rec);
    }

    let first_divergence = deltas
        .iter()
        .find(|d| d.material_change || d.match_status != EntityMatchStatus::Common)
        .cloned();
    let any_material_output_diff = first_divergence.is_some();

    let classification = if manifest_diff.quality_or_completeness_gap.is_some()
        || !manifest_diff.unaligned_axes.is_empty()
    {
        AttributionClassification::IncompleteEvidence
    } else if input.isolated_rerun_id.is_some() && input.claimed_single_driver.is_some() {
        if any_material_output_diff || !manifest_diff.changed_categories.is_empty() {
            AttributionClassification::SingleFactorIsolated
        } else {
            AttributionClassification::Identical
        }
    } else if manifest_diff.changed_categories.is_empty() {
        if any_material_output_diff {
            AttributionClassification::UnexplainedDivergence
        } else {
            AttributionClassification::Identical
        }
    } else if manifest_diff.changed_categories.len() == 1 {
        if let Some(claimed) = input.claimed_single_driver
            && claimed != manifest_diff.changed_categories[0]
        {
            AttributionClassification::Confounded
        } else {
            AttributionClassification::SingleFactorIsolated
        }
    } else {
        AttributionClassification::Confounded
    };

    // Build deterministic `#640` bridge handoff records when cleanly isolated or for Block/Basis deltas.
    let mut bridge_contributions = Vec::new();
    let isolated_driver_opt = match classification {
        AttributionClassification::SingleFactorIsolated => input
            .claimed_single_driver
            .or_else(|| manifest_diff.changed_categories.first().copied()),
        _ => None,
    };
    if let Some(driver_cat) = isolated_driver_opt {
        for (idx, d) in deltas
            .iter()
            .filter(|d| {
                matches!(
                    d.key.level,
                    ComparisonScopeLevel::Block | ComparisonScopeLevel::Basis
                )
            })
            .enumerate()
        {
            let basis = d.key.basis.clone().unwrap_or_else(|| "all".to_string());
            let scen = d.key.scenario_index.unwrap_or(0);
            bridge_contributions.push(BridgeDriverContribution {
                contribution_key: bridge_key(
                    driver_cat,
                    d.first_differing_month,
                    &d.key.scope_id,
                    &basis,
                    scen,
                ),
                driver_category: driver_cat,
                period_month: d.first_differing_month,
                block_id: d.key.scope_id.clone(),
                basis,
                scenario_index: scen,
                signed_delta: d.signed_delta,
                isolated: true,
                isolation_order_index: Some(idx as u32),
            });
        }
    }

    let cmp01_passed = manifest_diff.unaligned_axes.is_empty()
        && manifest_diff.quality_or_completeness_gap.is_none();
    let cmp02_passed = nonfinite_count == 0;
    let single_claim_rejected = input.claimed_single_driver.is_some()
        && classification != AttributionClassification::SingleFactorIsolated
        && classification != AttributionClassification::Identical;
    let cmp03_passed = cmp01_passed
        && cmp02_passed
        && classification != AttributionClassification::UnexplainedDivergence
        && !single_claim_rejected;

    let detail = match classification {
        AttributionClassification::Identical => {
            "baseline and candidate manifests and outputs match with zero unexplained differences"
                .into()
        }
        AttributionClassification::SingleFactorIsolated => {
            format!(
                "isolated driver {:?}; {} cohort rule change(s)",
                isolated_driver_opt,
                manifest_diff.affected_cohorts.len()
            )
        }
        AttributionClassification::Confounded => format!(
            "confounded comparison across {:?}; single-cause attribution refused",
            manifest_diff.changed_categories
        ),
        AttributionClassification::UnexplainedDivergence => format!(
            "identical manifest inputs/settings produced material divergence starting at {:?}",
            first_divergence
                .as_ref()
                .map(|d| (&d.key.scope_id, d.first_differing_month))
        ),
        AttributionClassification::IncompleteEvidence => format!(
            "incomplete comparison evidence or unaligned axes: gap={:?}, unaligned={:?}",
            manifest_diff.quality_or_completeness_gap, manifest_diff.unaligned_axes
        ),
    };

    deltas.truncate(MAX_STORED_COMPARISON_DELTAS);

    RunComparisonReport {
        format_version: COMPARISON_FORMAT_VERSION.to_string(),
        compare_id: input.compare_id,
        baseline_run_id: input.baseline.run_id.clone(),
        candidate_run_id: input.candidate.run_id.clone(),
        manifest_diff,
        claimed_single_driver: input.claimed_single_driver,
        isolated_rerun_used: input.isolated_rerun_id.is_some(),
        isolated_rerun_id: input.isolated_rerun_id,
        classification,
        nonfinite_count,
        summaries_by_level: level_acc.into_values().collect(),
        deltas,
        first_divergence,
        bridge_contributions,
        numerical_policy_hash: input.policy.policy_hash.clone(),
        cmp01_passed,
        cmp02_passed,
        cmp03_passed,
        detail,
    }
}

pub fn comparison_control_definitions() -> Vec<ControlDefinition> {
    [
        (
            "CMP-01",
            "Compare baseline and candidate manifests across populations, dates, assumptions, valuation rules, mappings, execution paths, controls, seeds, and quality, enforcing explicit alignment",
            ControlFrequency::EndOfRun,
            "manifest_diff_and_scope_alignment",
        ),
        (
            "CMP-02",
            "Match entities by stable IDs, separate added/removed/common records without netting, apply explicit zero-base percentages, and evaluate #642 materiality and first differing month",
            ControlFrequency::EndOfRun,
            "stable_id_diff_and_numerical_materiality",
        ),
        (
            "CMP-03",
            "Isolate single-factor drivers via controlled reruns, reject confounded single-cause claims and unexplained divergences, preserve source run IDs, and emit #640 bridge handoffs",
            ControlFrequency::PostPersistence,
            "driver_isolation_and_bridge_handoff",
        ),
    ]
    .into_iter()
    .map(|(id, purpose, frequency, rule)| ControlDefinition {
        control_id: id.into(),
        owner_role: "valuation_governance".into(),
        business_purpose: purpose.into(),
        applicable_products: ProductApplicability::All,
        applicable_bases: BasisApplicability::All,
        scope: ControlScope::Run,
        frequency,
        severity: ControlSeverity::Required,
        comparison_rule: rule.into(),
        required_evidence: vec![COMPARISON_EVIDENCE_KEY.into()],
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;
    use crate::common::controls::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };
    use crate::common::valuation::{BusinessScope, ResolvedValuationRule};

    fn sample_manifest(id: &str) -> RunManifest {
        let mut m = RunManifest::new_completed(
            id.to_string(),
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            "data".to_string(),
        );
        m.total_policies = 2;
        m.successful_policies = 2;
        m.blocks_processed = 1;
        m.rate_table_hashes
            .insert("mortality/cso.csv".into(), "sha_m1".into());
        m.resolved_valuation_rules.insert(
            "ul_standard@c1_2027".into(),
            BTreeMap::from([(
                "statutory".into(),
                ResolvedValuationRule {
                    rule_id: "stat_vm20_2025".into(),
                    product_id: "ul_standard".into(),
                    cohort_id: Some("c1_2027".into()),
                    basis: "statutory".into(),
                    method: "vm20_ul".into(),
                    edition: "2025".into(),
                    assumption_set: "ul_stat".into(),
                    business_scope: BusinessScope::ProspectiveIssues,
                    transition_election: None,
                    matched_issue_date_range: None,
                    policy_count: 2,
                },
            )]),
        );
        m
    }

    fn series(
        level: ComparisonScopeLevel,
        scope: &str,
        metric: &str,
        v: f64,
        monthly: Vec<(u32, f64)>,
    ) -> ObservedMetricSeries {
        ObservedMetricSeries {
            key: ScopedObservationKey {
                level,
                scope_id: scope.into(),
                metric_id: metric.into(),
                basis: Some("statutory".into()),
                scenario_index: Some(0),
            },
            value: v,
            monthly_values: monthly,
        }
    }

    #[test]
    fn identical_inputs_and_results_produce_zero_unexplained_differences() {
        let b = sample_manifest("run-b");
        let c = sample_manifest("run-c");
        let pol = NumericalPolicy::default_policy();
        let obs = vec![series(
            ComparisonScopeLevel::Portfolio,
            "portfolio",
            "statutory_reserve",
            100.0,
            vec![(1, 50.0), (2, 100.0)],
        )];
        let rep = evaluate_run_comparison(RunComparisonInput {
            compare_id: "cmp-ident".into(),
            baseline: &b,
            candidate: &c,
            baseline_scope: ComparisonScopeMetadata::default(),
            candidate_scope: ComparisonScopeMetadata::default(),
            alignments: &[],
            policy: &pol,
            baseline_series: &obs,
            candidate_series: &obs,
            claimed_single_driver: None,
            isolated_rerun_id: None,
        });
        assert_eq!(rep.classification, AttributionClassification::Identical);
        assert!(rep.all_passed());
        assert!(rep.first_divergence.is_none());
    }

    #[test]
    fn edition_only_change_highlights_affected_cohorts_and_emits_bridge_contributions() {
        let b = sample_manifest("run-b");
        let mut c = sample_manifest("run-c");
        c.resolved_valuation_rules
            .get_mut("ul_standard@c1_2027")
            .unwrap()
            .get_mut("statutory")
            .unwrap()
            .edition = "2027".into();
        let pol = NumericalPolicy::default_policy();
        let b_obs = vec![series(
            ComparisonScopeLevel::Block,
            "UL_STD",
            "statutory_reserve",
            100.0,
            vec![(1, 100.0)],
        )];
        let c_obs = vec![series(
            ComparisonScopeLevel::Block,
            "UL_STD",
            "statutory_reserve",
            112.0,
            vec![(1, 112.0)],
        )];
        let rep = evaluate_run_comparison(RunComparisonInput {
            compare_id: "cmp-ed".into(),
            baseline: &b,
            candidate: &c,
            baseline_scope: ComparisonScopeMetadata::default(),
            candidate_scope: ComparisonScopeMetadata::default(),
            alignments: &[],
            policy: &pol,
            baseline_series: &b_obs,
            candidate_series: &c_obs,
            claimed_single_driver: Some(ChangeDriverCategory::ValuationRuleEdition),
            isolated_rerun_id: None,
        });
        assert_eq!(
            rep.classification,
            AttributionClassification::SingleFactorIsolated
        );
        assert!(rep.all_passed());
        assert_eq!(rep.manifest_diff.affected_cohorts.len(), 1);
        assert_eq!(
            rep.manifest_diff.affected_cohorts[0].cohort_key,
            "ul_standard@c1_2027"
        );
        assert_eq!(rep.bridge_contributions.len(), 1);
        assert!(rep.bridge_contributions[0].isolated);
        assert_eq!(rep.bridge_contributions[0].signed_delta, 12.0);
    }

    #[test]
    fn changing_edition_and_mortality_flags_confounded_and_blocks_single_cause_claim() {
        let b = sample_manifest("run-b");
        let mut c = sample_manifest("run-c");
        c.resolved_valuation_rules
            .get_mut("ul_standard@c1_2027")
            .unwrap()
            .get_mut("statutory")
            .unwrap()
            .edition = "2027".into();
        c.rate_table_hashes
            .insert("mortality/cso.csv".into(), "sha_m2".into());
        let pol = NumericalPolicy::default_policy();
        let b_obs = vec![series(
            ComparisonScopeLevel::Block,
            "UL_STD",
            "statutory_reserve",
            100.0,
            vec![(1, 100.0)],
        )];
        let c_obs = vec![series(
            ComparisonScopeLevel::Block,
            "UL_STD",
            "statutory_reserve",
            120.0,
            vec![(1, 120.0)],
        )];
        let rep = evaluate_run_comparison(RunComparisonInput {
            compare_id: "cmp-conf".into(),
            baseline: &b,
            candidate: &c,
            baseline_scope: ComparisonScopeMetadata::default(),
            candidate_scope: ComparisonScopeMetadata::default(),
            alignments: &[],
            policy: &pol,
            baseline_series: &b_obs,
            candidate_series: &c_obs,
            claimed_single_driver: Some(ChangeDriverCategory::ValuationRuleEdition),
            isolated_rerun_id: None,
        });
        assert_eq!(rep.classification, AttributionClassification::Confounded);
        assert!(!rep.cmp03_passed);
        assert!(rep.bridge_contributions.is_empty());
        assert_eq!(
            rep.manifest_diff.changed_categories,
            vec![
                ChangeDriverCategory::MortalityAssumption,
                ChangeDriverCategory::ValuationRuleEdition
            ]
        );
    }

    #[test]
    fn equal_value_addition_and_removal_stay_visible_and_zero_base_is_undefined() {
        let b = sample_manifest("run-b");
        let c = sample_manifest("run-c");
        let pol = NumericalPolicy::default_policy();
        let b_obs = vec![
            series(
                ComparisonScopeLevel::Portfolio,
                "portfolio",
                "statutory_reserve",
                100.0,
                vec![(1, 100.0)],
            ),
            series(
                ComparisonScopeLevel::Policy,
                "101",
                "statutory_reserve",
                100.0,
                vec![(1, 100.0)],
            ),
            series(
                ComparisonScopeLevel::Block,
                "ZERO_BLK",
                "statutory_reserve",
                0.0,
                vec![(1, 0.0)],
            ),
        ];
        let c_obs = vec![
            series(
                ComparisonScopeLevel::Portfolio,
                "portfolio",
                "statutory_reserve",
                100.0,
                vec![(1, 100.0)],
            ),
            series(
                ComparisonScopeLevel::Policy,
                "102",
                "statutory_reserve",
                100.0,
                vec![(1, 100.0)],
            ),
            series(
                ComparisonScopeLevel::Block,
                "ZERO_BLK",
                "statutory_reserve",
                25.0,
                vec![(1, 25.0)],
            ),
        ];
        let rep = evaluate_run_comparison(RunComparisonInput {
            compare_id: "cmp-addrem".into(),
            baseline: &b,
            candidate: &c,
            baseline_scope: ComparisonScopeMetadata::default(),
            candidate_scope: ComparisonScopeMetadata::default(),
            alignments: &[],
            policy: &pol,
            baseline_series: &b_obs,
            candidate_series: &c_obs,
            claimed_single_driver: None,
            isolated_rerun_id: None,
        });
        let pol_sum = rep
            .summaries_by_level
            .iter()
            .find(|s| s.level == ComparisonScopeLevel::Policy)
            .unwrap();
        assert_eq!(pol_sum.added_count, 1);
        assert_eq!(pol_sum.removed_count, 1);
        assert_eq!(pol_sum.gross_added_value, 100.0);
        assert_eq!(pol_sum.gross_removed_value, 100.0);

        let zero_blk = rep
            .deltas
            .iter()
            .find(|d| d.key.scope_id == "ZERO_BLK")
            .unwrap();
        assert_eq!(zero_blk.pct_change, Some(PctChange::UndefinedZeroBase));
        // Equal outputs at Portfolio didn't mask ZERO_BLK or add/remove policy deltas.
        assert_eq!(
            rep.classification,
            AttributionClassification::UnexplainedDivergence
        );
        assert!(!rep.cmp03_passed);
    }

    #[test]
    fn alignment_requirement_nonfinite_rejection_and_missing_evidence_block() {
        let b = sample_manifest("run-b");
        let mut c = sample_manifest("run-c");
        c.run_comparison = None;
        let pol = NumericalPolicy::default_policy();
        let b_obs = vec![series(
            ComparisonScopeLevel::Portfolio,
            "portfolio",
            "statutory_reserve",
            100.0,
            vec![(1, 100.0)],
        )];
        let nan_obs = vec![series(
            ComparisonScopeLevel::Portfolio,
            "portfolio",
            "statutory_reserve",
            f64::NAN,
            vec![(1, f64::NAN)],
        )];

        let unaligned = evaluate_run_comparison(RunComparisonInput {
            compare_id: "cmp-align".into(),
            baseline: &b,
            candidate: &c,
            baseline_scope: ComparisonScopeMetadata::default(),
            candidate_scope: ComparisonScopeMetadata {
                currency: "CAD".into(),
                ..Default::default()
            },
            alignments: &[],
            policy: &pol,
            baseline_series: &b_obs,
            candidate_series: &nan_obs,
            claimed_single_driver: None,
            isolated_rerun_id: None,
        });
        assert!(!unaligned.cmp01_passed);
        assert!(!unaligned.cmp02_passed);
        assert_eq!(unaligned.nonfinite_count, 2);
        assert_eq!(
            unaligned.manifest_diff.unaligned_axes,
            vec![AlignmentAxis::Currency]
        );

        let cat =
            ControlCatalog::try_new("2026.12.16-test", comparison_control_definitions()).unwrap();
        let inputs: BTreeMap<_, _> = cat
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
        let ps = derive_publication_status(ResultQuality::Completed, &report, None);
        assert_eq!(ps, PublicationStatus::Blocked);
        assert_eq!(report.summary.not_evaluated_count, 3);
    }
}
