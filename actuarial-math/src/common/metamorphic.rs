//! Pure metamorphic validation relation specifications, evaluators, applicability
//! exclusions, paired provenance, and control definitions (`spec/metamorphic-validation/`,
//! `#647` META-01..03).

use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::NumericalPolicy;

/// Required evidence key for `META-01`, `META-02`, and `META-03` (`CTL-02`).
pub const METAMORPHIC_VALIDATION_EVIDENCE_KEY: &str = "metamorphic_validation";

/// Version tag for the built-in metamorphic relation specification catalog.
pub const METAMORPHIC_SPEC_VERSION: &str = "meta-spec-v1.0.0";

/// Metric ID in `NumericalPolicy` used for cash-flow scaling/comparison checks.
pub const METAMORPHIC_CASH_FLOW_METRIC_ID: &str = "cash_flow";

/// Metric ID in `NumericalPolicy` used for account/reserve balance checks.
pub const METAMORPHIC_VALUE_METRIC_ID: &str = "account_value";

/// Metric ID in `NumericalPolicy` used for exposure & decrement conservation checks.
pub const METAMORPHIC_EXPOSURE_METRIC_ID: &str = "inforce_exposure";

/// Maximum case results retained inside [`MetamorphicVerificationReport`].
pub const MAX_STORED_METAMORPHIC_CASES: usize = 256;

/// Canonical metamorphic relations across `META-01` (`R1..R5`) and `META-02` (`R6..R10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetamorphicRelationId {
    MetaR1PortfolioDuplication,
    MetaR2ExposureSplit,
    MetaR3PolicyPermutation,
    MetaR4ScenarioPermutation,
    MetaR5HorizonExtensionPrefix,
    MetaR6ZeroEconomicShock,
    MetaR7ZeroMortality,
    MetaR8ZeroVoluntaryLapse,
    MetaR9ZeroTreatyShare,
    MetaR10ScenarioReplicationMean,
}

impl MetamorphicRelationId {
    pub const ALL: [Self; 10] = [
        Self::MetaR1PortfolioDuplication,
        Self::MetaR2ExposureSplit,
        Self::MetaR3PolicyPermutation,
        Self::MetaR4ScenarioPermutation,
        Self::MetaR5HorizonExtensionPrefix,
        Self::MetaR6ZeroEconomicShock,
        Self::MetaR7ZeroMortality,
        Self::MetaR8ZeroVoluntaryLapse,
        Self::MetaR9ZeroTreatyShare,
        Self::MetaR10ScenarioReplicationMean,
    ];

    pub const fn control_id(self) -> &'static str {
        match self {
            Self::MetaR1PortfolioDuplication
            | Self::MetaR2ExposureSplit
            | Self::MetaR3PolicyPermutation
            | Self::MetaR4ScenarioPermutation
            | Self::MetaR5HorizonExtensionPrefix => "META-01",
            Self::MetaR6ZeroEconomicShock
            | Self::MetaR7ZeroMortality
            | Self::MetaR8ZeroVoluntaryLapse
            | Self::MetaR9ZeroTreatyShare
            | Self::MetaR10ScenarioReplicationMean => "META-02",
        }
    }

    pub const fn metric_id(self) -> &'static str {
        match self {
            Self::MetaR7ZeroMortality | Self::MetaR8ZeroVoluntaryLapse => {
                METAMORPHIC_EXPOSURE_METRIC_ID
            }
            Self::MetaR4ScenarioPermutation | Self::MetaR10ScenarioReplicationMean => {
                METAMORPHIC_VALUE_METRIC_ID
            }
            Self::MetaR1PortfolioDuplication
            | Self::MetaR2ExposureSplit
            | Self::MetaR3PolicyPermutation
            | Self::MetaR5HorizonExtensionPrefix
            | Self::MetaR6ZeroEconomicShock
            | Self::MetaR9ZeroTreatyShare => METAMORPHIC_CASH_FLOW_METRIC_ID,
        }
    }
}

/// Mathematical scaling property expected for a metamorphic transformation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetamorphicScalingKind {
    Identity,
    LinearFactor,
    MeanPreserving,
    PrefixUnchanged,
    ZeroTarget,
}

/// Explicit non-linearities that disqualify simple scaling or order/horizon invariance (`META-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetamorphicExclusionReason {
    NonlinearTreatyLimit,
    PortfolioCap,
    ManagementAction,
    DynamicCrediting,
    HorizonDependency,
    DiscreteTailConvention,
}

/// Machine-readable declaration of each metamorphic transformation and exclusion scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetamorphicRelationSpec {
    pub relation_id: MetamorphicRelationId,
    pub control_id: String,
    pub name: String,
    pub transformation: String,
    pub scaling_kind: MetamorphicScalingKind,
    pub checked_metric: String,
    pub eligibility_conditions: Vec<String>,
    pub excluded_regimes: Vec<MetamorphicExclusionReason>,
}

/// Whether a baseline/follow-up pair was eligible or explicitly excluded due to nonlinearity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MetamorphicApplicability {
    Applicable,
    Excluded {
        reason: MetamorphicExclusionReason,
        explanation: String,
    },
}

/// Observed baseline-vs-followup pair passed into the pure metamorphic evaluator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetamorphicPairObservation {
    pub case_id: String,
    pub relation_id: MetamorphicRelationId,
    pub seed: u64,
    pub applicability: MetamorphicApplicability,
    pub baseline_input_json: String,
    pub followup_input_json: String,
    pub metric_name: String,
    pub expected_series: Vec<(u32, f64)>,
    pub observed_series: Vec<(u32, f64)>,
    pub expected_aggregate: f64,
    pub observed_aggregate: f64,
    pub required_secondary_events_min: usize,
    pub observed_secondary_events: usize,
}

/// Deterministic first period or aggregate divergence recorded on a failing pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetamorphicDivergence {
    pub case_id: String,
    pub relation_id: MetamorphicRelationId,
    pub period_or_index: u32,
    pub metric_name: String,
    pub expected: f64,
    pub observed: f64,
    pub abs_diff: f64,
    pub rel_diff: f64,
    pub tolerance: f64,
    pub reason: String,
}

/// Per-case evaluation or explicit exclusion outcome retained for provenance (`META-03`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetamorphicCaseResult {
    pub case_id: String,
    pub relation_id: MetamorphicRelationId,
    pub control_id: String,
    pub seed: u64,
    pub applicability: MetamorphicApplicability,
    pub baseline_input_json: String,
    pub followup_input_json: String,
    pub metric_name: String,
    pub expected_aggregate: f64,
    pub observed_aggregate: f64,
    pub max_abs_diff: f64,
    pub max_rel_diff: f64,
    pub tolerance_abs: f64,
    pub tolerance_rel: f64,
    pub observed_secondary_events: usize,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergence: Option<MetamorphicDivergence>,
}

/// Complete metamorphic validation evidence stamped on `RunManifest.metamorphic_verification`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetamorphicVerificationReport {
    pub seed: u64,
    pub spec_version: String,
    pub numerical_policy_hash: String,
    pub relation_specs: Vec<MetamorphicRelationSpec>,
    pub case_results: Vec<MetamorphicCaseResult>,
    pub total_cases: usize,
    pub applicable_count: usize,
    pub excluded_count: usize,
    pub passed_count: usize,
    pub failed_count: usize,
    pub vacuous: bool,
    pub meta03_not_evaluated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergence: Option<MetamorphicDivergence>,
    pub meta01_passed: bool,
    pub meta02_passed: bool,
    pub meta03_passed: bool,
}

impl MetamorphicVerificationReport {
    pub const fn all_passed(&self) -> bool {
        self.meta01_passed
            && self.meta02_passed
            && self.meta03_passed
            && !self.vacuous
            && !self.meta03_not_evaluated
    }
}

/// Canonical catalog of declarative metamorphic relations (`META-R1..R10`).
pub fn metamorphic_relation_catalog() -> Vec<MetamorphicRelationSpec> {
    use MetamorphicExclusionReason as Ex;
    use MetamorphicRelationId as R;
    use MetamorphicScalingKind as S;

    vec![
        MetamorphicRelationSpec {
            relation_id: R::MetaR1PortfolioDuplication,
            control_id: "META-01".into(),
            name: "Portfolio duplication linearity".into(),
            transformation: "Duplicate independent portfolio k times (k=2,3)".into(),
            scaling_kind: S::LinearFactor,
            checked_metric: "aggregate_net_cash_flow_and_reserves".into(),
            eligibility_conditions: vec![
                "independent_policies == true".into(),
                "portfolio_cap == false".into(),
                "dynamic_crediting == false".into(),
            ],
            excluded_regimes: vec![
                Ex::PortfolioCap,
                Ex::NonlinearTreatyLimit,
                Ex::DynamicCrediting,
                Ex::ManagementAction,
            ],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR2ExposureSplit,
            control_id: "META-01".into(),
            name: "Independent exposure split additivity (10 -> 4 + 6)".into(),
            transformation: "Split linear policy exposure w into w_a + w_b preserving total".into(),
            scaling_kind: S::LinearFactor,
            checked_metric: "summed_monthly_and_terminal_cash_flows".into(),
            eligibility_conditions: vec![
                "portfolio_cap == false".into(),
                "nonlinear_treaty_limit == false".into(),
            ],
            excluded_regimes: vec![
                Ex::PortfolioCap,
                Ex::NonlinearTreatyLimit,
                Ex::ManagementAction,
            ],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR3PolicyPermutation,
            control_id: "META-01".into(),
            name: "Policy order permutation invariance".into(),
            transformation: "Permute independent policies before projection".into(),
            scaling_kind: S::Identity,
            checked_metric: "block_aggregate_cash_flows".into(),
            eligibility_conditions: vec!["shared_policy_queue == false".into()],
            excluded_regimes: vec![Ex::ManagementAction, Ex::PortfolioCap],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR4ScenarioPermutation,
            control_id: "META-01".into(),
            name: "Scenario permutation invariance".into(),
            transformation: "Permute equally weighted economic scenarios".into(),
            scaling_kind: S::MeanPreserving,
            checked_metric: "weighted_mean_and_upper_tail_cte".into(),
            eligibility_conditions: vec!["equal_scenario_weights == true".into()],
            excluded_regimes: vec![Ex::DiscreteTailConvention],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR5HorizonExtensionPrefix,
            control_id: "META-01".into(),
            name: "Horizon extension prefix invariance".into(),
            transformation: "Extend horizon T1 > T0 on horizon-independent product".into(),
            scaling_kind: S::PrefixUnchanged,
            checked_metric: "monthly_series_t_le_T0".into(),
            eligibility_conditions: vec!["solve_to_maturity_coupling == false".into()],
            excluded_regimes: vec![Ex::HorizonDependency, Ex::ManagementAction],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR6ZeroEconomicShock,
            control_id: "META-02".into(),
            name: "Zero economic shock identity".into(),
            transformation: "Apply zero DIRSA interest/equity shock vs baseline curve".into(),
            scaling_kind: S::Identity,
            checked_metric: "baseline_vs_zero_shock_cash_flows".into(),
            eligibility_conditions: vec!["baseline_curve_valid == true".into()],
            excluded_regimes: vec![Ex::ManagementAction],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR7ZeroMortality,
            control_id: "META-02".into(),
            name: "Zero mortality removes death decrements".into(),
            transformation: "Set mortality q_x == 0 while letting dependent AV change".into(),
            scaling_kind: S::ZeroTarget,
            checked_metric: "deaths_and_death_claims".into(),
            eligibility_conditions: vec!["q_x == 0".into()],
            excluded_regimes: vec![],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR8ZeroVoluntaryLapse,
            control_id: "META-02".into(),
            name: "Zero voluntary lapse preserves maturity".into(),
            transformation: "Set voluntary lapse == 0 while allowing contractual maturity exits"
                .into(),
            scaling_kind: S::ZeroTarget,
            checked_metric: "voluntary_lapses_with_positive_maturity".into(),
            eligibility_conditions: vec!["voluntary_lapse == 0".into()],
            excluded_regimes: vec![],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR9ZeroTreatyShare,
            control_id: "META-02".into(),
            name: "Zero treaty share preserves gross = net".into(),
            transformation: "Set ceded_percentage == 0 on active treaty pipeline".into(),
            scaling_kind: S::ZeroTarget,
            checked_metric: "ceded_flows_and_gross_minus_net".into(),
            eligibility_conditions: vec!["ceded_percentage == 0".into()],
            excluded_regimes: vec![Ex::NonlinearTreatyLimit],
        },
        MetamorphicRelationSpec {
            relation_id: R::MetaR10ScenarioReplicationMean,
            control_id: "META-02".into(),
            name: "Equal-weight scenario replication preserves mean & CTE".into(),
            transformation: "Replicate full scenario set m times under equal weights".into(),
            scaling_kind: S::MeanPreserving,
            checked_metric: "replicated_weighted_mean_and_cte".into(),
            eligibility_conditions: vec!["compatible_quantile_convention == true".into()],
            excluded_regimes: vec![Ex::DiscreteTailConvention],
        },
    ]
}

/// Compute weighted mean and continuous upper-tail CTE (`tail_alpha` in `[0.0, 1.0)`).
///
/// Sorts after verifying all inputs are finite; continuous weight splitting preserves
/// both permutation invariance (`META-R4`) and exact $m\times$ replication invariance (`META-R10`).
pub fn weighted_mean_and_cte(
    values: &[f64],
    weights: &[f64],
    tail_alpha: f64,
) -> Result<(f64, f64), String> {
    if values.is_empty() || values.len() != weights.len() {
        return Err("values and weights must be non-empty and equal length".into());
    }
    if !tail_alpha.is_finite() || !(0.0..1.0).contains(&tail_alpha) {
        return Err(format!("tail_alpha must be in [0, 1), got {tail_alpha}"));
    }
    let mut pairs = Vec::with_capacity(values.len());
    let mut total_w = 0.0_f64;
    let mut weighted_sum = 0.0_f64;
    for (&v, &w) in values.iter().zip(weights.iter()) {
        if !v.is_finite() {
            return Err("non-finite scenario metric value".into());
        }
        if !w.is_finite() || w < 0.0 {
            return Err("scenario weight must be finite and non-negative".into());
        }
        total_w += w;
        weighted_sum += v * w;
        pairs.push((v, w));
    }
    if total_w <= 0.0 {
        return Err("sum of scenario weights must be positive".into());
    }
    let mean = weighted_sum / total_w;

    pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let tail_target = total_w * (1.0 - tail_alpha);
    let mut rem = tail_target;
    let mut tail_sum = 0.0_f64;
    for (v, w) in pairs {
        if rem <= 0.0 {
            break;
        }
        let take = w.min(rem);
        tail_sum += v * take;
        rem -= take;
    }
    Ok((mean, tail_sum / tail_target))
}

fn pair_tolerance(expected: f64, observed: f64, abs_tol: f64, rel_tol: f64) -> f64 {
    abs_tol + rel_tol * expected.abs().max(observed.abs())
}

fn metric_tols(policy: &NumericalPolicy, metric_id: &str) -> Result<(f64, f64), String> {
    let metric = policy.metric(metric_id)?;
    let rule = metric
        .deterministic
        .as_ref()
        .ok_or_else(|| format!("metric '{metric_id}' lacks deterministic rule"))?;
    Ok((rule.abs_tol, rule.rel_tol))
}

fn evaluate_single_applicable_pair(
    obs: &MetamorphicPairObservation,
    abs_tol: f64,
    rel_tol: f64,
) -> (bool, f64, f64, Option<MetamorphicDivergence>) {
    let control_metric = &obs.metric_name;
    let mut max_abs_diff = 0.0_f64;
    let mut max_rel_diff = 0.0_f64;
    let mut first_div: Option<MetamorphicDivergence> = None;

    let mut record_div =
        |period: u32, exp: f64, got: f64, abs_d: f64, rel_d: f64, tol: f64, reason: String| {
            if first_div.is_none() {
                first_div = Some(MetamorphicDivergence {
                    case_id: obs.case_id.clone(),
                    relation_id: obs.relation_id,
                    period_or_index: period,
                    metric_name: control_metric.clone(),
                    expected: exp,
                    observed: got,
                    abs_diff: abs_d,
                    rel_diff: rel_d,
                    tolerance: tol,
                    reason,
                });
            }
        };

    if !obs.expected_aggregate.is_finite() || !obs.observed_aggregate.is_finite() {
        record_div(
            0,
            obs.expected_aggregate,
            obs.observed_aggregate,
            f64::INFINITY,
            f64::INFINITY,
            abs_tol,
            "non-finite aggregate metric".into(),
        );
        return (false, f64::INFINITY, f64::INFINITY, first_div);
    }

    if obs.expected_series.len() != obs.observed_series.len() {
        record_div(
            0,
            obs.expected_series.len() as f64,
            obs.observed_series.len() as f64,
            (obs.expected_series.len() as f64 - obs.observed_series.len() as f64).abs(),
            1.0,
            0.0,
            format!(
                "series length mismatch: expected {} vs observed {}",
                obs.expected_series.len(),
                obs.observed_series.len()
            ),
        );
    } else {
        for (&(ep, ev), &(op, ov)) in obs.expected_series.iter().zip(obs.observed_series.iter()) {
            if !ev.is_finite() || !ov.is_finite() {
                record_div(
                    ep,
                    ev,
                    ov,
                    f64::INFINITY,
                    f64::INFINITY,
                    abs_tol,
                    format!("non-finite series value at period {ep}"),
                );
                return (false, f64::INFINITY, f64::INFINITY, first_div);
            }
            if ep != op {
                record_div(
                    ep,
                    ep as f64,
                    op as f64,
                    (ep as f64 - op as f64).abs(),
                    1.0,
                    0.0,
                    format!("period mismatch: expected {ep} vs observed {op}"),
                );
                break;
            }
            let abs_d = (ev - ov).abs();
            let scale = ev.abs().max(ov.abs());
            let rel_d = if scale > 0.0 { abs_d / scale } else { 0.0 };
            let tol = pair_tolerance(ev, ov, abs_tol, rel_tol);
            if abs_d > max_abs_diff {
                max_abs_diff = abs_d;
            }
            if rel_d > max_rel_diff {
                max_rel_diff = rel_d;
            }
            if abs_d > tol {
                record_div(
                    ep,
                    ev,
                    ov,
                    abs_d,
                    rel_d,
                    tol,
                    format!("period {ep} exceeded tolerance ({abs_d:.6} > {tol:.6})"),
                );
            }
        }
    }

    let agg_abs = (obs.expected_aggregate - obs.observed_aggregate).abs();
    let agg_scale = obs
        .expected_aggregate
        .abs()
        .max(obs.observed_aggregate.abs());
    let agg_rel = if agg_scale > 0.0 {
        agg_abs / agg_scale
    } else {
        0.0
    };
    let agg_tol = pair_tolerance(
        obs.expected_aggregate,
        obs.observed_aggregate,
        abs_tol,
        rel_tol,
    );
    if agg_abs > max_abs_diff {
        max_abs_diff = agg_abs;
    }
    if agg_rel > max_rel_diff {
        max_rel_diff = agg_rel;
    }
    if agg_abs > agg_tol {
        record_div(
            0,
            obs.expected_aggregate,
            obs.observed_aggregate,
            agg_abs,
            agg_rel,
            agg_tol,
            format!("aggregate exceeded tolerance ({agg_abs:.6} > {agg_tol:.6})"),
        );
    }

    if obs.observed_secondary_events < obs.required_secondary_events_min {
        record_div(
            0,
            obs.required_secondary_events_min as f64,
            obs.observed_secondary_events as f64,
            (obs.required_secondary_events_min - obs.observed_secondary_events) as f64,
            1.0,
            0.0,
            format!(
                "observed secondary events {} below required minimum {}",
                obs.observed_secondary_events, obs.required_secondary_events_min
            ),
        );
    }

    (first_div.is_none(), max_abs_diff, max_rel_diff, first_div)
}

/// Evaluate metamorphic baseline/follow-up observations under `#642` `NumericalPolicy`.
pub fn evaluate_metamorphic_observations(
    seed: u64,
    observations: &[MetamorphicPairObservation],
    policy: &NumericalPolicy,
) -> Result<MetamorphicVerificationReport, String> {
    let mut results = Vec::with_capacity(observations.len().min(MAX_STORED_METAMORPHIC_CASES));
    let mut applicable_count = 0usize;
    let mut excluded_count = 0usize;
    let mut passed_count = 0usize;
    let mut failed_count = 0usize;
    let mut meta01_app = 0usize;
    let mut meta01_fail = 0usize;
    let mut meta02_app = 0usize;
    let mut meta02_fail = 0usize;
    let mut report_first_div: Option<MetamorphicDivergence> = None;

    for obs in observations {
        let control_id = obs.relation_id.control_id();
        let (abs_tol, rel_tol) = metric_tols(policy, obs.relation_id.metric_id())?;
        let case_res = match &obs.applicability {
            MetamorphicApplicability::Excluded { explanation, .. } => {
                if explanation.trim().is_empty() {
                    return Err(format!(
                        "excluded case '{}' must supply non-empty explanation",
                        obs.case_id
                    ));
                }
                excluded_count += 1;
                MetamorphicCaseResult {
                    case_id: obs.case_id.clone(),
                    relation_id: obs.relation_id,
                    control_id: control_id.into(),
                    seed: obs.seed,
                    applicability: obs.applicability.clone(),
                    baseline_input_json: obs.baseline_input_json.clone(),
                    followup_input_json: obs.followup_input_json.clone(),
                    metric_name: obs.metric_name.clone(),
                    expected_aggregate: obs.expected_aggregate,
                    observed_aggregate: obs.observed_aggregate,
                    max_abs_diff: 0.0,
                    max_rel_diff: 0.0,
                    tolerance_abs: abs_tol,
                    tolerance_rel: rel_tol,
                    observed_secondary_events: obs.observed_secondary_events,
                    passed: true,
                    first_divergence: None,
                }
            }
            MetamorphicApplicability::Applicable => {
                applicable_count += 1;
                if control_id == "META-01" {
                    meta01_app += 1;
                } else {
                    meta02_app += 1;
                }
                let (ok, max_abs_diff, max_rel_diff, div) =
                    evaluate_single_applicable_pair(obs, abs_tol, rel_tol);
                if ok {
                    passed_count += 1;
                } else {
                    failed_count += 1;
                    if control_id == "META-01" {
                        meta01_fail += 1;
                    } else {
                        meta02_fail += 1;
                    }
                    if report_first_div.is_none() {
                        report_first_div = div.clone();
                    }
                }
                MetamorphicCaseResult {
                    case_id: obs.case_id.clone(),
                    relation_id: obs.relation_id,
                    control_id: control_id.into(),
                    seed: obs.seed,
                    applicability: MetamorphicApplicability::Applicable,
                    baseline_input_json: obs.baseline_input_json.clone(),
                    followup_input_json: obs.followup_input_json.clone(),
                    metric_name: obs.metric_name.clone(),
                    expected_aggregate: obs.expected_aggregate,
                    observed_aggregate: obs.observed_aggregate,
                    max_abs_diff,
                    max_rel_diff,
                    tolerance_abs: abs_tol,
                    tolerance_rel: rel_tol,
                    observed_secondary_events: obs.observed_secondary_events,
                    passed: ok,
                    first_divergence: div,
                }
            }
        };
        if results.len() < MAX_STORED_METAMORPHIC_CASES {
            results.push(case_res);
        }
    }

    let vacuous = applicable_count == 0;
    let meta01_passed = meta01_app > 0 && meta01_fail == 0;
    let meta02_passed = meta02_app > 0 && meta02_fail == 0;
    let meta03_not_evaluated = vacuous;
    let meta03_passed = !vacuous && failed_count == 0 && meta01_passed && meta02_passed;

    Ok(MetamorphicVerificationReport {
        seed,
        spec_version: METAMORPHIC_SPEC_VERSION.to_string(),
        numerical_policy_hash: policy.policy_hash.clone(),
        relation_specs: metamorphic_relation_catalog(),
        case_results: results,
        total_cases: observations.len(),
        applicable_count,
        excluded_count,
        passed_count,
        failed_count,
        vacuous,
        meta03_not_evaluated,
        first_divergence: report_first_div,
        meta01_passed,
        meta02_passed,
        meta03_passed,
    })
}

/// Built-in `ControlDefinition`s for `#647` (`META-01..03`), activated in `v2026.12.14` (PR 3).
pub fn metamorphic_control_definitions() -> Vec<ControlDefinition> {
    [
        (
            "META-01",
            "Verify structural metamorphic transformations (duplication, 10->4+6 exposure splitting, policy/scenario permutations, horizon extension prefix invariance)",
            "metamorphic_structural_and_scaling_relations",
        ),
        (
            "META-02",
            "Verify zero economic shock, zero mortality, zero voluntary lapse preserving maturity, zero treaty share, and equal-weight scenario replication",
            "metamorphic_degenerate_and_replication_relations",
        ),
        (
            "META-03",
            "Record explicit nonlinear applicability exclusions (PortfolioCap/NonlinearTreatyLimit), paired provenance, and first divergence without vacuous pass",
            "metamorphic_exclusions_provenance_and_non_vacuous_gate",
        ),
    ]
    .into_iter()
    .map(|(id, purpose, rule)| ControlDefinition {
        control_id: id.into(),
        owner_role: "model_validation".into(),
        business_purpose: purpose.into(),
        applicable_products: ProductApplicability::All,
        applicable_bases: BasisApplicability::All,
        scope: ControlScope::Run,
        frequency: ControlFrequency::EndOfRun,
        severity: ControlSeverity::Required,
        comparison_rule: rule.into(),
        required_evidence: vec![METAMORPHIC_VALIDATION_EVIDENCE_KEY.into()],
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{CURRENT_CONTROL_CATALOG_VERSION, ControlCatalog};

    fn ok_obs(
        id: &str,
        rel: MetamorphicRelationId,
        series: Vec<(u32, f64)>,
        agg: f64,
        sec_min: usize,
        sec_obs: usize,
    ) -> MetamorphicPairObservation {
        MetamorphicPairObservation {
            case_id: id.into(),
            relation_id: rel,
            seed: 42,
            applicability: MetamorphicApplicability::Applicable,
            baseline_input_json: r#"{"case":"base"}"#.into(),
            followup_input_json: r#"{"case":"followup"}"#.into(),
            metric_name: "net_cash_flow".into(),
            expected_series: series.clone(),
            observed_series: series,
            expected_aggregate: agg,
            observed_aggregate: agg,
            required_secondary_events_min: sec_min,
            observed_secondary_events: sec_obs,
        }
    }

    #[test]
    fn relation_catalog_covers_all_10_relations_and_registers_in_v2026_12_14() {
        let cat = metamorphic_relation_catalog();
        assert_eq!(cat.len(), 10);
        assert_eq!(metamorphic_control_definitions().len(), 3);
        assert_eq!(CURRENT_CONTROL_CATALOG_VERSION, "2026.12.19");
        assert_eq!(ControlCatalog::current().controls.len(), 61);
        for rel in MetamorphicRelationId::ALL {
            assert!(cat.iter().any(|s| s.relation_id == rel));
        }
    }

    #[test]
    fn applicable_meta_r1_to_r10_and_portfolio_cap_exclusion_pass() {
        let policy = NumericalPolicy::default_policy();
        let mut obs = vec![
            ok_obs(
                "r1_dup",
                MetamorphicRelationId::MetaR1PortfolioDuplication,
                vec![(1, 200.0), (2, 200.0)],
                400.0,
                0,
                0,
            ),
            ok_obs(
                "r2_split_4_6",
                MetamorphicRelationId::MetaR2ExposureSplit,
                vec![(1, 100.0), (2, 100.0)],
                200.0,
                0,
                0,
            ),
            ok_obs(
                "r3_pol_perm",
                MetamorphicRelationId::MetaR3PolicyPermutation,
                vec![(1, 150.0)],
                150.0,
                0,
                0,
            ),
            ok_obs(
                "r4_scen_perm",
                MetamorphicRelationId::MetaR4ScenarioPermutation,
                vec![(0, 1000.0)],
                1000.0,
                0,
                0,
            ),
            ok_obs(
                "r5_horizon_prefix",
                MetamorphicRelationId::MetaR5HorizonExtensionPrefix,
                vec![(1, 50.0), (2, 50.0)],
                100.0,
                0,
                0,
            ),
            ok_obs(
                "r6_zero_shock",
                MetamorphicRelationId::MetaR6ZeroEconomicShock,
                vec![(1, 80.0)],
                80.0,
                0,
                0,
            ),
            ok_obs(
                "r7_zero_mort",
                MetamorphicRelationId::MetaR7ZeroMortality,
                vec![(1, 0.0)],
                0.0,
                0,
                0,
            ),
            ok_obs(
                "r8_zero_lapse_maturity_ok",
                MetamorphicRelationId::MetaR8ZeroVoluntaryLapse,
                vec![(1, 0.0), (12, 0.0)],
                0.0,
                1,
                1,
            ),
            ok_obs(
                "r9_zero_treaty",
                MetamorphicRelationId::MetaR9ZeroTreatyShare,
                vec![(1, 0.0)],
                0.0,
                0,
                0,
            ),
            ok_obs(
                "r10_rep_mean",
                MetamorphicRelationId::MetaR10ScenarioReplicationMean,
                vec![(0, 500.0)],
                500.0,
                0,
                0,
            ),
        ];
        obs.push(MetamorphicPairObservation {
            case_id: "r2_cap_excl".into(),
            relation_id: MetamorphicRelationId::MetaR2ExposureSplit,
            seed: 42,
            applicability: MetamorphicApplicability::Excluded {
                reason: MetamorphicExclusionReason::PortfolioCap,
                explanation: "portfolio-level volume cap breaks linear 10->4+6 scaling".into(),
            },
            baseline_input_json: "{}".into(),
            followup_input_json: "{}".into(),
            metric_name: "net_cash_flow".into(),
            expected_series: vec![],
            observed_series: vec![],
            expected_aggregate: 0.0,
            observed_aggregate: 0.0,
            required_secondary_events_min: 0,
            observed_secondary_events: 0,
        });
        obs.push(MetamorphicPairObservation {
            case_id: "r1_treaty_excl".into(),
            relation_id: MetamorphicRelationId::MetaR1PortfolioDuplication,
            seed: 42,
            applicability: MetamorphicApplicability::Excluded {
                reason: MetamorphicExclusionReason::NonlinearTreatyLimit,
                explanation: "aggregate stop-loss cap prevents k*baseline scaling".into(),
            },
            baseline_input_json: "{}".into(),
            followup_input_json: "{}".into(),
            metric_name: "net_cash_flow".into(),
            expected_series: vec![],
            observed_series: vec![],
            expected_aggregate: 0.0,
            observed_aggregate: 0.0,
            required_secondary_events_min: 0,
            observed_secondary_events: 0,
        });

        let rep = evaluate_metamorphic_observations(42, &obs, &policy).expect("clean report");
        assert!(rep.all_passed());
        assert_eq!(rep.applicable_count, 10);
        assert_eq!(rep.excluded_count, 2);
        assert_eq!(rep.passed_count, 10);
        assert_eq!(rep.failed_count, 0);
        assert!(rep.first_divergence.is_none());
    }

    #[test]
    fn failing_pair_and_nan_capture_first_divergence() {
        let policy = NumericalPolicy::default_policy();
        let mut bad_split = ok_obs(
            "r2_broken",
            MetamorphicRelationId::MetaR2ExposureSplit,
            vec![(1, 100.0), (2, 100.0)],
            200.0,
            0,
            0,
        );
        bad_split.observed_series = vec![(1, 100.0), (2, 125.0)];
        bad_split.observed_aggregate = 225.0;

        let ok_zero = ok_obs(
            "r7_ok",
            MetamorphicRelationId::MetaR7ZeroMortality,
            vec![(1, 0.0)],
            0.0,
            0,
            0,
        );
        let rep = evaluate_metamorphic_observations(7, &[bad_split, ok_zero], &policy).unwrap();
        assert!(!rep.all_passed());
        assert!(!rep.meta01_passed && rep.meta02_passed && !rep.meta03_passed);
        let div = rep.first_divergence.expect("first_divergence set");
        assert_eq!(div.period_or_index, 2);
        assert!((div.abs_diff - 25.0).abs() < 1e-12);

        // NaN value and missing contractual maturity under R8 also fail loudly.
        let mut nan_obs = ok_obs(
            "r6_nan",
            MetamorphicRelationId::MetaR6ZeroEconomicShock,
            vec![(1, 10.0)],
            10.0,
            0,
            0,
        );
        nan_obs.observed_series = vec![(1, f64::NAN)];
        let missing_mat = ok_obs(
            "r8_no_mat",
            MetamorphicRelationId::MetaR8ZeroVoluntaryLapse,
            vec![(12, 0.0)],
            0.0,
            1,
            0,
        );
        let rep2 = evaluate_metamorphic_observations(7, &[nan_obs, missing_mat], &policy).unwrap();
        assert_eq!(rep2.failed_count, 2);
        assert!(!rep2.meta02_passed);
    }

    #[test]
    fn all_excluded_or_empty_observations_mark_vacuous_and_block_meta03() {
        let policy = NumericalPolicy::default_policy();
        let excl = MetamorphicPairObservation {
            case_id: "only_excl".into(),
            relation_id: MetamorphicRelationId::MetaR2ExposureSplit,
            seed: 1,
            applicability: MetamorphicApplicability::Excluded {
                reason: MetamorphicExclusionReason::PortfolioCap,
                explanation: "cap active".into(),
            },
            baseline_input_json: "{}".into(),
            followup_input_json: "{}".into(),
            metric_name: "net_cash_flow".into(),
            expected_series: vec![],
            observed_series: vec![],
            expected_aggregate: 0.0,
            observed_aggregate: 0.0,
            required_secondary_events_min: 0,
            observed_secondary_events: 0,
        };
        let rep = evaluate_metamorphic_observations(1, &[excl], &policy).unwrap();
        assert!(rep.vacuous && rep.meta03_not_evaluated && !rep.meta03_passed && !rep.all_passed());
    }

    #[test]
    fn weighted_mean_and_cte_invariant_under_permutation_and_replication() {
        let base_v = [100.0, 220.0, 150.0, 400.0, 180.0];
        let base_w = [1.0, 1.0, 1.0, 1.0, 1.0];
        let (m0, cte0) = weighted_mean_and_cte(&base_v, &base_w, 0.70).unwrap();

        let perm_v = [400.0, 100.0, 180.0, 220.0, 150.0];
        let (m_p, cte_p) = weighted_mean_and_cte(&perm_v, &base_w, 0.70).unwrap();
        assert!((m0 - m_p).abs() < 1e-12 && (cte0 - cte_p).abs() < 1e-12);

        let mut rep_v = Vec::new();
        let mut rep_w = Vec::new();
        for _ in 0..3 {
            rep_v.extend_from_slice(&base_v);
            rep_w.extend_from_slice(&base_w);
        }
        let (m_r, cte_r) = weighted_mean_and_cte(&rep_v, &rep_w, 0.70).unwrap();
        assert!((m0 - m_r).abs() < 1e-12 && (cte0 - cte_r).abs() < 1e-12);

        assert!(weighted_mean_and_cte(&[f64::NAN], &[1.0], 0.7).is_err());
        assert!(weighted_mean_and_cte(&[1.0], &[-1.0], 0.7).is_err());
    }
}
