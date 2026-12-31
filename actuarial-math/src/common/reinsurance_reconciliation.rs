//! Pure gross, ceded, net, retention, block/ledger tie-out, and multi-scenario
//! reinsurance reconciliation (`spec/reinsurance-reconciliation/`, `#636` `REI-01..03`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::manifest::equal_weight_mean;
use super::numerical::{
    CohortBiasAccumulator, CohortBiasSummary, DeterministicPointOutcome, DeterministicRule,
    ExactF64Sum, MaterialityRule, NumericalPolicy, check_consistent_policy_hashes,
    compare_deterministic_value, copy_str_reuse, merge_cohort_bias_summaries,
    try_for_each_canonical,
};
use crate::reinsurance::{
    BlockReinsuranceSummary, CededMonthFlows, MultiScenarioBlockReinsuranceSummary,
};

pub const REINSURANCE_RECONCILIATION_EVIDENCE_KEY: &str = "reinsurance_reconciliation";
pub const REINSURANCE_COHORT_ID: &str = "reinsurance_ceded_flows";
pub const REINSURANCE_CASH_FLOW_METRIC_ID: &str = "cash_flow";
pub const REINSURANCE_RESERVE_METRIC_ID: &str = "statutory_reserve";
pub const MAX_STORED_REINSURANCE_EXCEPTIONS: usize = 256;

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ReinsuranceFlowKind {
    #[default]
    Premium,
    DeathClaim,
    SurrenderBenefit,
    MaturityBenefit,
    Commission,
    Expense,
    ReserveCredit,
    YrtPremium,
    CedingCommission,
    InitialConsideration,
    InitialCommission,
    TreatyAdjustment,
}

impl ReinsuranceFlowKind {
    #[inline]
    pub const fn is_treaty_only(self) -> bool {
        matches!(
            self,
            Self::YrtPremium
                | Self::CedingCommission
                | Self::InitialConsideration
                | Self::InitialCommission
                | Self::TreatyAdjustment
        )
    }

    #[inline]
    pub const fn is_reserve_flow(self) -> bool {
        matches!(self, Self::ReserveCredit)
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Premium => "premium",
            Self::DeathClaim => "death_claim",
            Self::SurrenderBenefit => "surrender_benefit",
            Self::MaturityBenefit => "maturity_benefit",
            Self::Commission => "commission",
            Self::Expense => "expense",
            Self::ReserveCredit => "reserve_credit",
            Self::YrtPremium => "yrt_premium",
            Self::CedingCommission => "ceding_commission",
            Self::InitialConsideration => "initial_consideration",
            Self::InitialCommission => "initial_commission",
            Self::TreatyAdjustment => "treaty_adjustment",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GrossCededNetLine {
    pub flow_kind: ReinsuranceFlowKind,
    pub coverage_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
    pub gross: f64,
    pub ceded: f64,
    pub net: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_share: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceded_limit: Option<f64>,
    #[serde(default)]
    pub is_treaty_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReinsuranceExpectedEvidence {
    pub gross_premium: f64,
    pub gross_death_claims: f64,
    pub gross_surrender_benefits: f64,
    pub gross_maturity_benefit: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coinsurance_share: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commission_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yrt_period_rate: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PolicyMonthReinsuranceObservation {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub policy_id: String,
    pub product_id: String,
    pub treaty_id: String,
    pub treaty_kind: String,
    #[serde(default)]
    pub treaty_order: u32,
    pub expected_applicable: bool,
    pub active_on_date: bool,
    #[serde(default)]
    pub coverage_excluded: bool,
    pub bom_inforce: f64,
    pub death_benefit_unit: f64,
    pub reserve_or_av_unit: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_ceded_naar_unit: Option<f64>,
    #[serde(default)]
    pub duplicate_recovery_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_evidence: Option<ReinsuranceExpectedEvidence>,
    #[serde(default)]
    pub lines: Vec<GrossCededNetLine>,
}

/// Independent covered `(scenario_id, block_id, month, policy_id, treaty_id)` entry
/// supplying expected observation coverage to `REI-02` (`#828`).
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReinsuranceCoveredObservation {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub policy_id: String,
    pub treaty_id: String,
}

/// Canonical synthetic `policy_id` for block-month treaty settlement rows (`#828`).
pub fn settlement_observation_policy_id(month: u32, treaty_id: &str) -> String {
    if month == 0 {
        format!("__treaty_month0_{treaty_id}__")
    } else {
        format!("__treaty_reserve_{treaty_id}__")
    }
}

/// True iff `policy_id` is the exact synthetic settlement identity for `(month, treaty_id)`.
pub fn is_exact_settlement_policy_id(month: u32, treaty_id: &str, policy_id: &str) -> bool {
    let prefix = if month == 0 {
        "__treaty_month0_"
    } else {
        "__treaty_reserve_"
    };
    policy_id
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix("__"))
        == Some(treaty_id)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportedBlockReinsuranceTotals {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub treaty_id: String,
    pub treaty_kind: String,
    pub flows: CededMonthFlows,
    #[serde(default)]
    pub initial_consideration: f64,
    #[serde(default)]
    pub initial_commission: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reserve_credit: BTreeMap<String, f64>,
    pub net_ceded_cash_flow: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportedReinsuranceLedgerTotals {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub coinsurance_ceded_premium_posted: f64,
    pub yrt_premium_posted: f64,
    pub ceding_commission_posted: f64,
    pub death_claim_recovery_posted: f64,
    pub surrender_recovery_posted: f64,
    pub maturity_recovery_posted: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub booked_reserve_basis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_credit_change_posted: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScenarioReinsuranceSnapshot {
    pub scenario_id: u32,
    pub blocks: BTreeMap<String, BlockReinsuranceSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MultiScenarioReinsuranceAuditInput {
    pub expected_scenarios: usize,
    pub snapshots: Vec<ScenarioReinsuranceSnapshot>,
    pub reported: BTreeMap<String, MultiScenarioBlockReinsuranceSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReinsuranceExceptionKind {
    NonFiniteValue,
    GrossCededNetMismatch,
    TreatyOnlyFlowMismatch,
    ExpectedCededShareMismatch,
    IneligibleTreatyOrCoverage,
    SkippedTreaty,
    DuplicateRecovery,
    RetentionOrLimitMismatch,
    CededLimitExceeded,
    TreatyOrderingMismatch,
    BlockRollupMismatch,
    LedgerTieOutMismatch,
    ScenarioStockSummedAsPortfolio,
    ScenarioWeightOrExpectedMismatch,
    ExecutionTotalMismatch,
    MissingExpectedLine,
    MissingExpectedObservation,
}

impl ReinsuranceExceptionKind {
    #[inline]
    pub const fn control_id(self) -> &'static str {
        match self {
            Self::NonFiniteValue
            | Self::GrossCededNetMismatch
            | Self::TreatyOnlyFlowMismatch
            | Self::ExpectedCededShareMismatch => "REI-01",
            Self::IneligibleTreatyOrCoverage
            | Self::SkippedTreaty
            | Self::DuplicateRecovery
            | Self::RetentionOrLimitMismatch
            | Self::CededLimitExceeded
            | Self::TreatyOrderingMismatch
            | Self::BlockRollupMismatch
            | Self::LedgerTieOutMismatch
            | Self::MissingExpectedLine
            | Self::MissingExpectedObservation => "REI-02",
            Self::ScenarioStockSummedAsPortfolio
            | Self::ScenarioWeightOrExpectedMismatch
            | Self::ExecutionTotalMismatch => "REI-03",
        }
    }

    pub const fn reason(self) -> &'static str {
        match self {
            Self::NonFiniteValue => "non-finite value",
            Self::GrossCededNetMismatch => "net != gross - ceded",
            Self::TreatyOnlyFlowMismatch => "treaty-only flow has non-zero gross",
            Self::ExpectedCededShareMismatch => "ceded != expected share",
            Self::IneligibleTreatyOrCoverage => {
                "ceded > 0 for ineligible treaty or excluded coverage"
            }
            Self::SkippedTreaty => "skipped applicable treaty",
            Self::DuplicateRecovery => "duplicate recovery attempt",
            Self::RetentionOrLimitMismatch => "unit ceded NAAR or retention mismatch",
            Self::CededLimitExceeded => "ceded exceeds treaty limit or gross",
            Self::TreatyOrderingMismatch => "ambiguous treaty ordering",
            Self::BlockRollupMismatch => "block rollup != policy-month sum",
            Self::LedgerTieOutMismatch => "ledger posting != block total",
            Self::ScenarioStockSummedAsPortfolio => {
                "closing reserve credit summed instead of weighted"
            }
            Self::ScenarioWeightOrExpectedMismatch => "scenario expected or distribution mismatch",
            Self::ExecutionTotalMismatch => "scenario count or uniform weight mismatch",
            Self::MissingExpectedLine => "missing expected reinsurance line",
            Self::MissingExpectedObservation => "missing expected policy-treaty observation",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReinsuranceException {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub treaty_id: String,
    pub policy_id: String,
    pub coverage_id: String,
    pub flow_kind: ReinsuranceFlowKind,
    pub kind: ReinsuranceExceptionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abs_diff: Option<f64>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReinsuranceScopeSummary {
    pub scenario_id: usize,
    pub block_id: String,
    pub observation_count: usize,
    pub ceded_cash_flow_abs_sum: f64,
    pub net_ceded_cash_flow_sum: f64,
    pub abs_residual_sum: f64,
    pub exception_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReinsuranceVerificationReport {
    pub numerical_policy_hash: String,
    pub observations_checked: usize,
    pub block_months_checked: usize,
    pub multi_scenario_blocks_checked: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_scopes: Vec<ReinsuranceScopeSummary>,
    pub cohort_bias: CohortBiasSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_differing_event: Option<ReinsuranceException>,
    pub total_exception_count: usize,
    pub exceptions_truncated: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exception_counts_by_kind: BTreeMap<ReinsuranceExceptionKind, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<ReinsuranceException>,
    pub rei01_passed: bool,
    pub rei02_passed: bool,
    pub rei03_passed: bool,
}

impl ReinsuranceVerificationReport {
    #[inline]
    pub const fn all_passed(&self) -> bool {
        self.rei01_passed && self.rei02_passed && self.rei03_passed
    }
}

type LineKey<'d> = (usize, u32, ReinsuranceFlowKind, [&'d str; 5]);
type StackKey<'d> = (usize, u32, ReinsuranceFlowKind, [&'d str; 4]);
type TreatyKey<'d> = (usize, &'d str, u32, &'d str);
type PolicyOrdersMap<'d> = BTreeMap<(usize, &'d str, u32, &'d str), Vec<(&'d str, u32)>>;
/// Canonical worst-record tie-breaker matching `(scenario_id, month, block_id, treaty_id, policy_id, treaty_order, flow_kind)`.
#[derive(Debug, Clone, Default)]
struct ReinsWorstRecord {
    max_abs_error: f64,
    scenario_id: usize,
    month: u32,
    block_id: String,
    treaty_id: String,
    policy_id: String,
    treaty_order: u32,
    flow_kind: Option<ReinsuranceFlowKind>,
}

impl ReinsWorstRecord {
    #[inline]
    fn observe_key(
        &mut self,
        abs_err: f64,
        key: (usize, u32, &str, &str, &str, u32),
        flow_kind: ReinsuranceFlowKind,
    ) {
        let replace = match self.flow_kind {
            None => true,
            Some(cur_fk) => {
                abs_err > self.max_abs_error
                    || (abs_err == self.max_abs_error
                        && (key, flow_kind)
                            < (
                                (
                                    self.scenario_id,
                                    self.month,
                                    self.block_id.as_str(),
                                    self.treaty_id.as_str(),
                                    self.policy_id.as_str(),
                                    self.treaty_order,
                                ),
                                cur_fk,
                            ))
            }
        };
        if replace {
            self.max_abs_error = abs_err;
            self.scenario_id = key.0;
            self.month = key.1;
            copy_str_reuse(&mut self.block_id, key.2);
            copy_str_reuse(&mut self.treaty_id, key.3);
            copy_str_reuse(&mut self.policy_id, key.4);
            self.treaty_order = key.5;
            self.flow_kind = Some(flow_kind);
        }
    }

    #[inline]
    fn observe(
        &mut self,
        abs_err: f64,
        obs: &PolicyMonthReinsuranceObservation,
        flow_kind: ReinsuranceFlowKind,
    ) {
        self.observe_key(
            abs_err,
            (
                obs.scenario_id,
                obs.month,
                obs.block_id.as_str(),
                obs.treaty_id.as_str(),
                obs.policy_id.as_str(),
                obs.treaty_order,
            ),
            flow_kind,
        );
    }

    fn merge(&mut self, other: Self) {
        if let Some(fk) = other.flow_kind {
            self.observe_key(
                other.max_abs_error,
                (
                    other.scenario_id,
                    other.month,
                    &other.block_id,
                    &other.treaty_id,
                    &other.policy_id,
                    other.treaty_order,
                ),
                fk,
            );
        }
    }

    fn format_id(&self) -> Option<String> {
        self.flow_kind.map(|fk| {
            format!(
                "{}:{}:{}:{}:{}",
                self.scenario_id,
                self.block_id,
                self.month,
                self.policy_id,
                fk.as_str()
            )
        })
    }
}

struct ReconCtx<'r, 'd> {
    cf_rule: &'r DeterministicRule,
    rsv_rule: &'r DeterministicRule,
    exceptions: Vec<ReinsuranceException>,
    scope_exceptions: BTreeMap<(usize, &'d str), usize>,
    bias: CohortBiasAccumulator,
    worst: ReinsWorstRecord,
    seen: BTreeSet<LineKey<'d>>,
    stacked: BTreeMap<StackKey<'d>, (f64, f64)>,
}

impl<'r, 'd> ReconCtx<'r, 'd> {
    fn new(
        cf_rule: &'r DeterministicRule,
        rsv_rule: &'r DeterministicRule,
        with_percentiles: bool,
    ) -> Self {
        Self {
            cf_rule,
            rsv_rule,
            exceptions: Vec::new(),
            scope_exceptions: BTreeMap::new(),
            bias: CohortBiasAccumulator::new(with_percentiles),
            worst: ReinsWorstRecord::default(),
            seen: BTreeSet::new(),
            stacked: BTreeMap::new(),
        }
    }

    fn flag(
        &mut self,
        s: (usize, &'d str, u32, &str, &str, &str),
        fk: ReinsuranceFlowKind,
        k: ReinsuranceExceptionKind,
        (expected, actual): (Option<f64>, Option<f64>),
        reason: impl Into<String>,
    ) {
        *self.scope_exceptions.entry((s.0, s.1)).or_insert(0) += 1;
        self.exceptions.push(ReinsuranceException {
            scenario_id: s.0,
            block_id: s.1.into(),
            month: s.2,
            treaty_id: s.3.into(),
            policy_id: s.4.into(),
            coverage_id: s.5.into(),
            flow_kind: fk,
            kind: k,
            expected,
            actual,
            abs_diff: expected.zip(actual).map(|(e, a)| (a - e).abs()),
            reason: reason.into(),
        });
    }

    fn ms(
        &mut self,
        bid: &'d str,
        cid: &str,
        fk: ReinsuranceFlowKind,
        k: ReinsuranceExceptionKind,
        vals: Option<(f64, f64)>,
    ) {
        let p = vals.map_or((None, None), |(e, a)| (Some(e), Some(a)));
        self.flag(
            (0, bid, 0, "*", "__multi_scenario__", cid),
            fk,
            k,
            p,
            k.reason(),
        );
    }

    fn oe(
        &mut self,
        o: &'d PolicyMonthReinsuranceObservation,
        cid: &str,
        fk: ReinsuranceFlowKind,
        k: ReinsuranceExceptionKind,
        vals: Option<(f64, f64)>,
    ) {
        let p = vals.map_or((None, None), |(e, a)| (Some(e), Some(a)));
        let s = (
            o.scenario_id,
            o.block_id.as_str(),
            o.month,
            o.treaty_id.as_str(),
            o.policy_id.as_str(),
            cid,
        );
        self.flag(s, fk, k, p, k.reason());
    }

    fn le(
        &mut self,
        o: &'d PolicyMonthReinsuranceObservation,
        l: &GrossCededNetLine,
        k: ReinsuranceExceptionKind,
        vals: Option<(f64, f64)>,
    ) {
        self.oe(o, &l.coverage_id, l.flow_kind, k, vals);
    }

    fn chk(
        &mut self,
        s: (usize, &'d str, u32, &str, &str, &str),
        fk: ReinsuranceFlowKind,
        k: ReinsuranceExceptionKind,
        (ev, av): (f64, f64),
    ) -> Result<(), String> {
        let rule = if fk.is_reserve_flow() {
            self.rsv_rule
        } else {
            self.cf_rule
        };
        if !ev.is_finite() || !av.is_finite() {
            self.flag(s, fk, k, (None, None), "non-finite value");
        } else if !check_det(rule, ev, av)?.0 {
            self.flag(
                s,
                fk,
                k,
                (Some(ev), Some(av)),
                format!("{}: {av:.6} != {ev:.6}", k.reason()),
            );
        }
        Ok(())
    }
}

fn check_det(rule: &DeterministicRule, exp: f64, act: f64) -> Result<(bool, f64), String> {
    match compare_deterministic_value(rule, exp, act) {
        DeterministicPointOutcome::Passed { abs_diff, .. } => Ok((true, abs_diff)),
        DeterministicPointOutcome::FailedTolerance { abs_diff, .. } => Ok((false, abs_diff)),
        DeterministicPointOutcome::FailedNonFinite { reason } => Err(reason),
    }
}

fn scope_mut<'a, 'd>(
    m: &'a mut BTreeMap<(usize, &'d str), ReinsuranceScopeSummary>,
    sid: usize,
    bid: &'d str,
) -> &'a mut ReinsuranceScopeSummary {
    m.entry((sid, bid))
        .or_insert_with(|| ReinsuranceScopeSummary {
            scenario_id: sid,
            block_id: bid.into(),
            ..Default::default()
        })
}

fn get_rule<'a>(
    np: &'a NumericalPolicy,
    id: &str,
) -> Result<(&'a DeterministicRule, Option<&'a MaterialityRule>), String> {
    let m = np.metric(id)?;
    Ok((
        m.deterministic
            .as_ref()
            .ok_or_else(|| format!("NumericalPolicy metric `{id}` missing deterministic"))?,
        m.materiality.as_ref(),
    ))
}

#[derive(Default)]
struct TreatyMonthAgg {
    flows: CededMonthFlows,
    initial_consideration: f64,
    initial_commission: f64,
    treaty_adjustment: f64,
    reserve_credit: BTreeMap<String, f64>,
}

impl TreatyMonthAgg {
    fn net_cash_flow(&self) -> f64 {
        self.flows.net_ceded_cash_flow() + self.initial_commission - self.initial_consideration
            + self.treaty_adjustment
    }
}

fn add_line(agg: &mut TreatyMonthAgg, l: &GrossCededNetLine) {
    match l.flow_kind {
        ReinsuranceFlowKind::Premium => agg.flows.ceded_premium += l.ceded,
        ReinsuranceFlowKind::YrtPremium => agg.flows.yrt_premium += l.ceded,
        ReinsuranceFlowKind::CedingCommission => agg.flows.ceding_commission += l.ceded,
        ReinsuranceFlowKind::DeathClaim => agg.flows.ceded_death_claim += l.ceded,
        ReinsuranceFlowKind::SurrenderBenefit => agg.flows.ceded_surrender += l.ceded,
        ReinsuranceFlowKind::MaturityBenefit => agg.flows.ceded_maturity_benefit += l.ceded,
        ReinsuranceFlowKind::InitialConsideration => agg.initial_consideration += l.ceded,
        ReinsuranceFlowKind::InitialCommission => agg.initial_commission += l.ceded,
        ReinsuranceFlowKind::TreatyAdjustment => agg.treaty_adjustment += l.ceded,
        ReinsuranceFlowKind::ReserveCredit => {
            if let Some(b) = &l.basis {
                if let Some(slot) = agg.reserve_credit.get_mut(b.as_str()) {
                    *slot += l.ceded;
                } else {
                    // Preserve IEEE-754 `0.0 + (-0.0) == +0.0` semantics of `or_insert(0.0) += l.ceded`.
                    agg.reserve_credit.insert(b.clone(), 0.0 + l.ceded);
                }
            }
        }
        ReinsuranceFlowKind::Commission | ReinsuranceFlowKind::Expense => {}
    }
}

fn check_observation_lines<'d>(
    obs: &'d PolicyMonthReinsuranceObservation,
    eligible: bool,
    ctx: &mut ReconCtx<'_, 'd>,
    scope: &mut ReinsuranceScopeSummary,
    agg: &mut TreatyMonthAgg,
) -> Result<(), String> {
    use ReinsuranceExceptionKind as K;
    use ReinsuranceFlowKind as F;
    let cf_tol0 = ctx.cf_rule.effective_tolerance(0.0);
    let (sid, bid, m, pid) = (
        obs.scenario_id,
        obs.block_id.as_str(),
        obs.month,
        obs.policy_id.as_str(),
    );
    try_for_each_canonical(
        &obs.lines,
        |l| {
            (
                l.flow_kind,
                l.coverage_id.as_str(),
                l.basis.as_deref().unwrap_or(""),
            )
        },
        |l| {
            let rule = if l.flow_kind.is_reserve_flow() {
                ctx.rsv_rule
            } else {
                ctx.cf_rule
            };
            let tol0 = rule.effective_tolerance(0.0);
            if ![l.gross, l.ceded, l.net].iter().all(|v| v.is_finite())
                || l.expected_share.is_some_and(|v| !v.is_finite())
                || l.ceded_limit.is_some_and(|v| !v.is_finite())
            {
                ctx.le(obs, l, K::NonFiniteValue, None);
                return Ok(());
            }
            let bkey = l.basis.as_deref().unwrap_or("");
            let key = (
                sid,
                m,
                l.flow_kind,
                [
                    bid,
                    pid,
                    obs.treaty_id.as_str(),
                    l.coverage_id.as_str(),
                    bkey,
                ],
            );
            if !ctx.seen.insert(key) {
                ctx.le(obs, l, K::DuplicateRecovery, Some((1.0, 2.0)));
            }
            let treaty_only = l.is_treaty_only || l.flow_kind.is_treaty_only();
            if treaty_only && l.gross.abs() > tol0 {
                ctx.le(obs, l, K::TreatyOnlyFlowMismatch, Some((0.0, l.gross)));
            }
            let exp_net = l.gross - l.ceded;
            let (net_ok, diff) = check_det(rule, exp_net, l.net)?;
            scope.abs_residual_sum += diff;
            if !net_ok {
                ctx.le(obs, l, K::GrossCededNetMismatch, Some((exp_net, l.net)));
            }
            if !l.flow_kind.is_reserve_flow() {
                scope.ceded_cash_flow_abs_sum += l.ceded.abs();
            }
            if !eligible && l.ceded.abs() > tol0 {
                ctx.le(obs, l, K::IneligibleTreatyOrCoverage, Some((0.0, l.ceded)));
            }
            if let Some(lim) = l.ceded_limit
                && (lim < 0.0 || l.ceded.abs() > lim + rule.effective_tolerance(lim))
            {
                ctx.le(obs, l, K::CededLimitExceeded, Some((lim, l.ceded)));
            }
            if let Some(share) = l.expected_share {
                if !(0.0..=1.0).contains(&share) {
                    let p = Some((share.clamp(0.0, 1.0), share));
                    ctx.le(obs, l, K::ExpectedCededShareMismatch, p);
                } else if eligible && !treaty_only {
                    let raw = l.gross * share;
                    let exp_c = match l.ceded_limit {
                        Some(lim) if lim >= 0.0 && l.gross >= 0.0 => raw.min(lim),
                        _ => raw,
                    };
                    let (sok, sdiff) = check_det(rule, exp_c, l.ceded)?;
                    scope.abs_residual_sum += sdiff;
                    if !sok {
                        ctx.le(
                            obs,
                            l,
                            K::ExpectedCededShareMismatch,
                            Some((exp_c, l.ceded)),
                        );
                    }
                    if !l.flow_kind.is_reserve_flow() {
                        ctx.bias.push(exp_c, l.ceded, sok, String::new);
                        ctx.worst.observe((l.ceded - exp_c).abs(), obs, l.flow_kind);
                    }
                }
            } else if !l.flow_kind.is_reserve_flow() {
                let ref_ceded = l.gross - l.net;
                ctx.bias.push(ref_ceded, l.ceded, net_ok, String::new);
                ctx.worst
                    .observe((l.ceded - ref_ceded).abs(), obs, l.flow_kind);
            }
            if !treaty_only && eligible {
                let sk = (
                    sid,
                    m,
                    l.flow_kind,
                    [bid, pid, l.coverage_id.as_str(), bkey],
                );
                let e = ctx.stacked.entry(sk).or_insert((l.gross.abs(), 0.0));
                e.0 = e.0.max(l.gross.abs());
                e.1 += l.ceded.abs();
            }
            add_line(agg, l);
            Ok::<(), String>(())
        },
    )?;

    if let Some(ret) = obs.retention {
        if !ret.is_finite()
            || !obs.bom_inforce.is_finite()
            || !obs.death_benefit_unit.is_finite()
            || !obs.reserve_or_av_unit.is_finite()
            || obs.observed_ceded_naar_unit.is_some_and(|v| !v.is_finite())
            || ret < 0.0
        {
            ctx.oe(obs, "", F::YrtPremium, K::NonFiniteValue, None);
        } else {
            // Unit NAAR retention MUST be evaluated per policy BEFORE bom_inforce weighting.
            let unit_naar = (obs.death_benefit_unit - obs.reserve_or_av_unit).max(0.0);
            let exp_unit = (unit_naar - ret).max(0.0);
            if let Some(obs_unit) = obs.observed_ceded_naar_unit
                && !check_det(ctx.cf_rule, exp_unit, obs_unit)?.0
            {
                let p = Some((exp_unit, obs_unit));
                ctx.oe(
                    obs,
                    "yrt_naar_unit",
                    F::YrtPremium,
                    K::RetentionOrLimitMismatch,
                    p,
                );
            }
            if unit_naar <= ret + cf_tol0 {
                for l in &obs.lines {
                    if matches!(l.flow_kind, F::YrtPremium | F::DeathClaim)
                        && l.ceded.abs() > cf_tol0
                    {
                        ctx.le(obs, l, K::RetentionOrLimitMismatch, Some((0.0, l.ceded)));
                    }
                }
            }
        }
    }
    Ok(())
}

fn flow_arr(f: &CededMonthFlows, ic: f64, icom: f64, ncf: f64) -> [f64; 9] {
    [
        f.ceded_premium,
        f.yrt_premium,
        f.ceding_commission,
        f.ceded_death_claim,
        f.ceded_surrender,
        f.ceded_maturity_benefit,
        ic,
        icom,
        ncf,
    ]
}

fn check_block_rollup<'d>(
    ctx: &mut ReconCtx<'_, 'd>,
    k4: &TreatyKey<'d>,
    a: &TreatyMonthAgg,
    r: &ReportedBlockReinsuranceTotals,
) -> Result<(), String> {
    use ReinsuranceExceptionKind as K;
    use ReinsuranceFlowKind as F;
    const FL: [F; 9] = [
        F::Premium,
        F::YrtPremium,
        F::CedingCommission,
        F::DeathClaim,
        F::SurrenderBenefit,
        F::MaturityBenefit,
        F::InitialConsideration,
        F::InitialCommission,
        F::TreatyAdjustment,
    ];
    let s = (k4.0, k4.1, k4.2, k4.3, "__block__", "");
    let ev = flow_arr(
        &a.flows,
        a.initial_consideration,
        a.initial_commission,
        a.net_cash_flow(),
    );
    let rv = flow_arr(
        &r.flows,
        r.initial_consideration,
        r.initial_commission,
        r.net_ceded_cash_flow,
    );
    for i in 0..9 {
        ctx.chk(s, FL[i], K::BlockRollupMismatch, (ev[i], rv[i]))?;
    }
    for basis in a
        .reserve_credit
        .keys()
        .chain(r.reserve_credit.keys())
        .collect::<BTreeSet<_>>()
    {
        let e = a.reserve_credit.get(basis).map_or(0.0, |&v| v);
        let a_val = r.reserve_credit.get(basis).map_or(0.0, |&v| v);
        let sb = (s.0, s.1, s.2, s.3, "__block__", basis.as_str());
        ctx.chk(sb, F::ReserveCredit, K::BlockRollupMismatch, (e, a_val))?;
    }
    Ok(())
}

fn check_ledger_row<'d>(
    ctx: &mut ReconCtx<'_, 'd>,
    l: &'d ReportedReinsuranceLedgerTotals,
    e: [f64; 6],
    curr_rsv: &BTreeMap<String, f64>,
    prev_rsv: &BTreeMap<String, f64>,
) -> Result<(), String> {
    use ReinsuranceExceptionKind as K;
    use ReinsuranceFlowKind as F;
    const LF: [(F, &str); 6] = [
        (F::Premium, "00519000_coinsurance"),
        (F::YrtPremium, "00519000_yrt"),
        (F::CedingCommission, "00419042"),
        (F::DeathClaim, "death_claim_recovery"),
        (F::SurrenderBenefit, "surrender_recovery"),
        (F::MaturityBenefit, "maturity_recovery"),
    ];
    let (sid, bid, m) = (l.scenario_id, l.block_id.as_str(), l.month);
    let av = [
        l.coinsurance_ceded_premium_posted,
        l.yrt_premium_posted,
        l.ceding_commission_posted,
        l.death_claim_recovery_posted,
        l.surrender_recovery_posted,
        l.maturity_recovery_posted,
    ];
    for i in 0..6 {
        let s = (sid, bid, m, "*", "__ledger__", LF[i].1);
        ctx.chk(s, LF[i].0, K::LedgerTieOutMismatch, (e[i], av[i]))?;
    }
    if let (Some(b), Some(posted)) = (&l.booked_reserve_basis, l.reserve_credit_change_posted) {
        let cur = curr_rsv.get(b.as_str()).map_or(0.0, |&v| v);
        let prv = if m > 0 {
            prev_rsv.get(b.as_str()).map_or(0.0, |&v| v)
        } else {
            0.0
        };
        ctx.chk(
            (sid, bid, m, "*", "__ledger__", "00219000"),
            F::ReserveCredit,
            K::LedgerTieOutMismatch,
            (cur - prv, posted),
        )?;
    }
    Ok(())
}

fn check_expected_lines<'d>(
    obs: &'d PolicyMonthReinsuranceObservation,
    eligible: bool,
    ctx: &mut ReconCtx<'_, 'd>,
) {
    use ReinsuranceExceptionKind as K;
    use ReinsuranceFlowKind as F;
    if !eligible || obs.lines.is_empty() {
        return;
    }
    let Some(ev) = obs.expected_evidence.as_ref() else {
        return;
    };
    let s = (
        obs.scenario_id,
        obs.block_id.as_str(),
        obs.month,
        obs.treaty_id.as_str(),
        obs.policy_id.as_str(),
        "base",
    );
    let finite_ok = [
        ev.gross_premium,
        ev.gross_death_claims,
        ev.gross_surrender_benefits,
        ev.gross_maturity_benefit,
    ]
    .iter()
    .all(|v| v.is_finite())
        && ev.coinsurance_share.is_none_or(f64::is_finite)
        && ev.commission_rate.is_none_or(f64::is_finite)
        && ev.yrt_period_rate.is_none_or(f64::is_finite);
    if !finite_ok {
        ctx.oe(obs, "base", F::Premium, K::NonFiniteValue, None);
        return;
    }
    let tol0 = ctx.cf_rule.effective_tolerance(0.0);
    let has_base_line = |fk| {
        obs.lines
            .iter()
            .any(|l| l.flow_kind == fk && l.coverage_id == "base")
    };
    let require_line = |ctx: &mut ReconCtx<'_, 'd>, fk, expected: f64| {
        if expected.abs() > tol0 && !has_base_line(fk) {
            ctx.flag(
                s,
                fk,
                K::MissingExpectedLine,
                (Some(expected), None),
                K::MissingExpectedLine.reason(),
            );
        }
    };
    match obs.treaty_kind.as_str() {
        "coinsurance" => {
            let Some(share) = ev.coinsurance_share else {
                ctx.flag(
                    s,
                    F::Premium,
                    K::ExpectedCededShareMismatch,
                    (None, None),
                    "missing coinsurance_share in expected_evidence",
                );
                return;
            };
            if !(0.0..=1.0).contains(&share) {
                ctx.flag(
                    s,
                    F::Premium,
                    K::ExpectedCededShareMismatch,
                    (Some(share.clamp(0.0, 1.0)), Some(share)),
                    K::ExpectedCededShareMismatch.reason(),
                );
                return;
            }
            if let Some(comm) = ev.commission_rate
                && !(0.0..=1.0).contains(&comm)
            {
                ctx.flag(
                    s,
                    F::CedingCommission,
                    K::ExpectedCededShareMismatch,
                    (Some(comm.clamp(0.0, 1.0)), Some(comm)),
                    K::ExpectedCededShareMismatch.reason(),
                );
                return;
            }
            if share == 0.0 {
                return;
            }
            let ceded_prem = ev.gross_premium * share;
            require_line(ctx, F::Premium, ceded_prem);
            require_line(ctx, F::DeathClaim, ev.gross_death_claims * share);
            require_line(
                ctx,
                F::SurrenderBenefit,
                ev.gross_surrender_benefits * share,
            );
            require_line(ctx, F::MaturityBenefit, ev.gross_maturity_benefit * share);
            if let Some(comm) = ev.commission_rate {
                require_line(ctx, F::CedingCommission, ceded_prem * comm);
            }
        }
        "yrt" => {
            let Some(ret) = obs.retention else {
                ctx.flag(
                    s,
                    F::YrtPremium,
                    K::RetentionOrLimitMismatch,
                    (None, None),
                    "missing retention for YRT expected_evidence",
                );
                return;
            };
            if !ret.is_finite()
                || ret < 0.0
                || !obs.bom_inforce.is_finite()
                || !obs.death_benefit_unit.is_finite()
                || !obs.reserve_or_av_unit.is_finite()
            {
                return;
            }
            if obs.bom_inforce <= 0.0 {
                return;
            }
            let naar_unit = (obs.death_benefit_unit - obs.reserve_or_av_unit).max(0.0);
            let ceded_aar_unit = (naar_unit - ret).max(0.0);
            if ceded_aar_unit < 1e-10 {
                return;
            }
            match ev.yrt_period_rate {
                None => {
                    ctx.flag(
                        s,
                        F::YrtPremium,
                        K::RetentionOrLimitMismatch,
                        (None, None),
                        "missing yrt_period_rate in expected_evidence",
                    );
                }
                Some(r) if r < 0.0 => {
                    ctx.flag(
                        s,
                        F::YrtPremium,
                        K::NonFiniteValue,
                        (None, Some(r)),
                        "negative yrt_period_rate in expected_evidence",
                    );
                }
                Some(r) => {
                    require_line(ctx, F::YrtPremium, ceded_aar_unit * r * obs.bom_inforce);
                }
            }
            let exp_death = if ev.gross_death_claims.abs() > 1e-10 && naar_unit > 1e-10 {
                ev.gross_death_claims * (ceded_aar_unit / naar_unit)
            } else {
                0.0
            };
            require_line(ctx, F::DeathClaim, exp_death);
        }
        other => {
            ctx.flag(
                s,
                F::Premium,
                K::IneligibleTreatyOrCoverage,
                (None, None),
                format!("unsupported treaty_kind `{other}` for expected_evidence"),
            );
        }
    }
}

type RosterKey<'d> = (usize, &'d str, u32, &'d str, &'d str);

fn run_block_month_checks<'d>(
    ordered_obs: &[&'d PolicyMonthReinsuranceObservation],
    roster: &[&'d ReinsuranceCoveredObservation],
    block_totals: &[&'d ReportedBlockReinsuranceTotals],
    ledger_totals: &[&'d ReportedReinsuranceLedgerTotals],
    prev_rsv_credit: &BTreeMap<String, f64>,
    ctx: &mut ReconCtx<'_, 'd>,
    scopes: &mut BTreeMap<(usize, &'d str), ReinsuranceScopeSummary>,
) -> Result<(usize, BTreeMap<String, f64>), String> {
    use ReinsuranceExceptionKind as K;
    use ReinsuranceFlowKind as F;
    let roster_keys: BTreeSet<RosterKey<'d>> = roster
        .iter()
        .map(|r| {
            (
                r.scenario_id,
                r.block_id.as_str(),
                r.month,
                r.policy_id.as_str(),
                r.treaty_id.as_str(),
            )
        })
        .collect();
    let has_roster = !roster_keys.is_empty();
    let mut present_keys: BTreeSet<RosterKey<'d>> = BTreeSet::new();
    let mut agg_by_treaty: BTreeMap<TreatyKey<'d>, TreatyMonthAgg> = BTreeMap::new();
    let mut orders = PolicyOrdersMap::new();
    for &obs in ordered_obs {
        let (sid, bid, m) = (obs.scenario_id, obs.block_id.as_str(), obs.month);
        let scope = scope_mut(scopes, sid, bid);
        scope.observation_count += 1;
        if has_roster {
            let rkey = (sid, bid, m, obs.policy_id.as_str(), obs.treaty_id.as_str());
            present_keys.insert(rkey);
            if roster_keys.contains(&rkey)
                && obs.expected_evidence.is_none()
                && !is_exact_settlement_policy_id(m, obs.treaty_id.as_str(), obs.policy_id.as_str())
            {
                ctx.flag(
                    (
                        sid,
                        bid,
                        m,
                        obs.treaty_id.as_str(),
                        obs.policy_id.as_str(),
                        "base",
                    ),
                    F::Premium,
                    K::MissingExpectedLine,
                    (Some(1.0), None),
                    "missing expected_evidence",
                );
            }
        }
        let eligible = obs.expected_applicable && obs.active_on_date && !obs.coverage_excluded;
        if eligible && obs.lines.is_empty() {
            ctx.oe(obs, "", F::Premium, K::SkippedTreaty, Some((1.0, 0.0)));
        }
        if obs.duplicate_recovery_count > 0 {
            let d = Some((0.0, f64::from(obs.duplicate_recovery_count)));
            ctx.oe(obs, "", F::DeathClaim, K::DuplicateRecovery, d);
        }
        orders
            .entry((sid, bid, m, obs.policy_id.as_str()))
            .or_default()
            .push((obs.treaty_id.as_str(), obs.treaty_order));
        let agg = agg_by_treaty
            .entry((sid, bid, m, obs.treaty_id.as_str()))
            .or_default();
        check_observation_lines(obs, eligible, ctx, scope, agg)?;
        check_expected_lines(obs, eligible, ctx);
    }
    for &(sid, bid, m, pid, tid) in &roster_keys {
        if !present_keys.contains(&(sid, bid, m, pid, tid)) {
            let _ = scope_mut(scopes, sid, bid);
            ctx.flag(
                (sid, bid, m, tid, pid, ""),
                F::Premium,
                K::MissingExpectedObservation,
                (Some(1.0), None),
                K::MissingExpectedObservation.reason(),
            );
        }
    }
    for ((sid, bid, m, pid), pairs) in orders {
        let distinct: BTreeMap<&'d str, u32> = pairs.into_iter().collect();
        let uord: BTreeSet<u32> = distinct.values().copied().collect();
        if distinct.len() > 1 && uord.len() != distinct.len() {
            let v = (Some(distinct.len() as f64), Some(uord.len() as f64));
            ctx.flag(
                (sid, bid, m, "*", pid, ""),
                F::TreatyAdjustment,
                K::TreatyOrderingMismatch,
                v,
                "ambiguous order",
            );
        }
    }
    for ((sid, m, fk, [bid, pid, cid, _]), (gross_abs, tot)) in std::mem::take(&mut ctx.stacked) {
        let rule = if fk.is_reserve_flow() {
            ctx.rsv_rule
        } else {
            ctx.cf_rule
        };
        if tot > gross_abs + rule.effective_tolerance(gross_abs) {
            ctx.flag(
                (sid, bid, m, "*", pid, cid),
                fk,
                K::CededLimitExceeded,
                (Some(gross_abs), Some(tot)),
                format!("cumulative {tot:.6} > {gross_abs:.6}"),
            );
        }
    }
    let mut rep_by_key: BTreeMap<TreatyKey<'d>, &'d ReportedBlockReinsuranceTotals> =
        BTreeMap::new();
    for &r in block_totals {
        rep_by_key.insert(
            (
                r.scenario_id,
                r.block_id.as_str(),
                r.month,
                r.treaty_id.as_str(),
            ),
            r,
        );
    }
    let mut block_rollup_keys = 0usize;
    let (mut agg_it, mut rep_it) = (
        agg_by_treaty.iter().peekable(),
        rep_by_key.iter().peekable(),
    );
    while agg_it.peek().is_some() || rep_it.peek().is_some() {
        let ord = match (agg_it.peek(), rep_it.peek()) {
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some((ak, _)), Some((rk, _))) => ak.cmp(rk),
            (None, None) => break,
        };
        let (key, agg_opt, rep_opt) = match ord {
            std::cmp::Ordering::Less => {
                let Some((k, a)) = agg_it.next() else { break };
                (*k, Some(a), None)
            }
            std::cmp::Ordering::Greater => {
                let Some((k, r)) = rep_it.next() else { break };
                (*k, None, Some(*r))
            }
            std::cmp::Ordering::Equal => {
                let (Some((k, a)), Some((_, r))) = (agg_it.next(), rep_it.next()) else {
                    break;
                };
                (*k, Some(a), Some(*r))
            }
        };
        block_rollup_keys += 1;
        match (agg_opt, rep_opt) {
            (Some(a), Some(r)) => check_block_rollup(ctx, &key, a, r)?,
            (Some(a), None)
                if a.net_cash_flow().abs() > ctx.cf_rule.effective_tolerance(0.0)
                    || a.reserve_credit
                        .values()
                        .any(|&v| v.abs() > ctx.rsv_rule.effective_tolerance(0.0)) =>
            {
                ctx.flag(
                    (key.0, key.1, key.2, key.3, "__block__", ""),
                    F::TreatyAdjustment,
                    K::BlockRollupMismatch,
                    (Some(a.net_cash_flow()), None),
                    format!("missing block `{}`", key.3),
                );
            }
            _ => {}
        }
    }
    let mut curr_rsv_credit: BTreeMap<String, f64> = BTreeMap::new();
    let mut ledger_exp = [0.0_f64; 6];
    for &r in block_totals {
        scope_mut(scopes, r.scenario_id, r.block_id.as_str()).net_ceded_cash_flow_sum +=
            r.net_ceded_cash_flow;
        if r.treaty_kind != "yrt" {
            ledger_exp[0] += r.flows.ceded_premium + r.initial_consideration;
        }
        ledger_exp[1] += r.flows.yrt_premium;
        ledger_exp[2] += r.flows.ceding_commission + r.initial_commission;
        ledger_exp[3] += r.flows.ceded_death_claim;
        ledger_exp[4] += r.flows.ceded_surrender;
        ledger_exp[5] += r.flows.ceded_maturity_benefit;
        for (basis, &val) in &r.reserve_credit {
            *curr_rsv_credit.entry(basis.clone()).or_insert(0.0) += val;
        }
    }
    for &l in ledger_totals {
        check_ledger_row(ctx, l, ledger_exp, &curr_rsv_credit, prev_rsv_credit)?;
    }
    Ok((block_rollup_keys, curr_rsv_credit))
}

type PrevRsvEntry = (u32, BTreeMap<String, f64>);
type BlockMonthGroup<'d> = (
    Vec<&'d PolicyMonthReinsuranceObservation>,
    Vec<&'d ReportedBlockReinsuranceTotals>,
    Vec<&'d ReportedReinsuranceLedgerTotals>,
    Vec<&'d ReinsuranceCoveredObservation>,
);

/// Reconcile policy-month reinsurance observations against treaty rules,
/// block totals (`MonthlyBlockReinsurance`), and ledger postings (`REI-01`, `REI-02`).
/// Legacy no-roster wrapper; use [`reconcile_reinsurance_with_roster`] to detect
/// wholly dropped policy-treaty observations (`#828`).
pub fn reconcile_reinsurance(
    observations: &[PolicyMonthReinsuranceObservation],
    block_totals: &[ReportedBlockReinsuranceTotals],
    ledger_totals: &[ReportedReinsuranceLedgerTotals],
    numerical_policy: &NumericalPolicy,
) -> Result<ReinsuranceVerificationReport, String> {
    reconcile_reinsurance_with_roster(
        observations,
        &[],
        block_totals,
        ledger_totals,
        numerical_policy,
    )
}

/// Reconcile policy-month reinsurance observations with an independent covered
/// `(scenario_id, block_id, month, policy_id, treaty_id)` roster (`REI-01`, `REI-02`, `#828`).
pub fn reconcile_reinsurance_with_roster(
    observations: &[PolicyMonthReinsuranceObservation],
    roster: &[ReinsuranceCoveredObservation],
    block_totals: &[ReportedBlockReinsuranceTotals],
    ledger_totals: &[ReportedReinsuranceLedgerTotals],
    numerical_policy: &NumericalPolicy,
) -> Result<ReinsuranceVerificationReport, String> {
    reconcile_reinsurance_impl(
        observations,
        roster,
        block_totals,
        ledger_totals,
        numerical_policy,
    )
}

fn reconcile_reinsurance_impl<'d>(
    observations: &'d [PolicyMonthReinsuranceObservation],
    roster: &'d [ReinsuranceCoveredObservation],
    block_totals: &'d [ReportedBlockReinsuranceTotals],
    ledger_totals: &'d [ReportedReinsuranceLedgerTotals],
    numerical_policy: &NumericalPolicy,
) -> Result<ReinsuranceVerificationReport, String> {
    let policy_hash = numerical_policy.compute_hash()?;
    let (cf_rule, cf_mat) = get_rule(numerical_policy, REINSURANCE_CASH_FLOW_METRIC_ID)?;
    let (rsv_rule, _) = get_rule(numerical_policy, REINSURANCE_RESERVE_METRIC_ID)?;

    // Group by `(scenario_id, month, block_id)` so iteration order matches the
    // original global `(scenario_id, month, block_id, treaty_id, policy_id, treaty_order)` sort.
    let mut groups: BTreeMap<(usize, u32, &'d str), BlockMonthGroup<'d>> = BTreeMap::new();
    for obs in observations {
        groups
            .entry((obs.scenario_id, obs.month, obs.block_id.as_str()))
            .or_default()
            .0
            .push(obs);
    }
    for r in block_totals {
        groups
            .entry((r.scenario_id, r.month, r.block_id.as_str()))
            .or_default()
            .1
            .push(r);
    }
    for l in ledger_totals {
        groups
            .entry((l.scenario_id, l.month, l.block_id.as_str()))
            .or_default()
            .2
            .push(l);
    }
    for r in roster {
        groups
            .entry((r.scenario_id, r.month, r.block_id.as_str()))
            .or_default()
            .3
            .push(r);
    }

    let mut ctx = ReconCtx::new(cf_rule, rsv_rule, true);
    let mut scopes: BTreeMap<(usize, &'d str), ReinsuranceScopeSummary> = BTreeMap::new();
    let mut prev_rsv_by_block: BTreeMap<(usize, &'d str), PrevRsvEntry> = BTreeMap::new();
    let empty_rsv = BTreeMap::new();
    let mut block_rollup_keys = 0usize;
    for ((sid, m, bid), (mut obs_g, mut bt_g, lt_g, roster_g)) in groups {
        obs_g.sort_by_key(|a| (&a.treaty_id, &a.policy_id, a.treaty_order));
        bt_g.sort_by_key(|r| {
            (
                r.scenario_id,
                r.block_id.as_str(),
                r.month,
                r.treaty_id.as_str(),
            )
        });
        let prev = prev_rsv_by_block
            .get(&(sid, bid))
            .filter(|(pm, _)| m > 0 && pm.checked_add(1) == Some(m))
            .map_or(&empty_rsv, |(_, map)| map);
        let (keys, curr) =
            run_block_month_checks(&obs_g, &roster_g, &bt_g, &lt_g, prev, &mut ctx, &mut scopes)?;
        block_rollup_keys += keys;
        prev_rsv_by_block.insert((sid, bid), (m, curr));
    }

    finalize_report(
        policy_hash,
        observations.len(),
        block_rollup_keys,
        0,
        ctx,
        scopes,
        cf_mat,
    )
}

#[derive(Debug, Clone, Default)]
struct ReinsScopeExact {
    observation_count: usize,
    exception_count: usize,
    sums: [ExactF64Sum; 3],
}

impl ReinsScopeExact {
    fn add_summary(&mut self, s: &ReinsuranceScopeSummary) {
        self.observation_count += s.observation_count;
        self.exception_count += s.exception_count;
        self.sums[0].add(s.ceded_cash_flow_abs_sum);
        self.sums[1].add(s.net_ceded_cash_flow_sum);
        self.sums[2].add(s.abs_residual_sum);
    }

    fn merge_from(&mut self, o: &Self) {
        self.observation_count += o.observation_count;
        self.exception_count += o.exception_count;
        for (d, s) in self.sums.iter_mut().zip(&o.sums) {
            d.merge(s);
        }
    }

    fn to_summary(&self, scenario_id: usize, block_id: String) -> ReinsuranceScopeSummary {
        ReinsuranceScopeSummary {
            scenario_id,
            block_id,
            observation_count: self.observation_count,
            ceded_cash_flow_abs_sum: self.sums[0].to_f64(),
            net_ceded_cash_flow_sum: self.sums[1].to_f64(),
            abs_residual_sum: self.sums[2].to_f64(),
            exception_count: self.exception_count,
        }
    }
}

/// Bounded streaming inline `REI-01..02` accumulator (`#782b`, 256-record preview).
#[derive(Debug, Clone, Default)]
pub struct ReinsuranceInlineAccumulator {
    observations_checked: usize,
    block_months_checked: usize,
    scopes: BTreeMap<(usize, String), ReinsScopeExact>,
    scope_exceptions: BTreeMap<(usize, String), usize>,
    prev_rsv_credit_by_block: BTreeMap<(usize, String), PrevRsvEntry>,
    bias: CohortBiasAccumulator,
    worst: ReinsWorstRecord,
    exceptions: Vec<ReinsuranceException>,
    first_differing_event: Option<ReinsuranceException>,
    total_exception_count: usize,
    exceptions_truncated: bool,
    exception_counts_by_kind: BTreeMap<ReinsuranceExceptionKind, usize>,
    rei01_failed: bool,
    rei02_failed: bool,
    rei03_failed: bool,
}

impl ReinsuranceInlineAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    fn trim_exceptions(&mut self) {
        if self.exceptions.len() > 2 * MAX_STORED_REINSURANCE_EXCEPTIONS {
            self.exceptions.sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
            self.exceptions.truncate(MAX_STORED_REINSURANCE_EXCEPTIONS);
            self.exceptions_truncated = true;
        }
    }

    fn ingest_exceptions(&mut self, new_excs: Vec<ReinsuranceException>) {
        if new_excs.is_empty() {
            return;
        }
        for exc in &new_excs {
            self.total_exception_count += 1;
            *self.exception_counts_by_kind.entry(exc.kind).or_insert(0) += 1;
            match exc.kind.control_id() {
                "REI-01" => self.rei01_failed = true,
                "REI-02" => self.rei02_failed = true,
                _ => self.rei03_failed = true,
            }
            if self
                .first_differing_event
                .as_ref()
                .is_none_or(|c| exc_key(exc) < exc_key(c))
            {
                self.first_differing_event = Some(exc.clone());
            }
        }
        self.exceptions.extend(new_excs);
        self.trim_exceptions();
    }

    /// Evaluate and fold one block-month (including empty months for credit runoff continuity).
    /// Legacy no-roster wrapper; use [`Self::absorb_block_month_with_roster`] to detect
    /// wholly dropped policy-treaty observations (`#828`).
    #[expect(clippy::too_many_arguments)]
    pub fn absorb_block_month(
        &mut self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        observations: &[PolicyMonthReinsuranceObservation],
        block_totals: &[ReportedBlockReinsuranceTotals],
        ledger_totals: &[ReportedReinsuranceLedgerTotals],
        numerical_policy: &NumericalPolicy,
    ) -> Result<(), String> {
        self.absorb_block_month_with_roster(
            scenario_id,
            block_id,
            month,
            observations,
            &[],
            block_totals,
            ledger_totals,
            numerical_policy,
        )
    }

    /// Evaluate and fold one block-month against an independent covered roster (`#828`).
    #[expect(clippy::too_many_arguments)]
    pub fn absorb_block_month_with_roster(
        &mut self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        observations: &[PolicyMonthReinsuranceObservation],
        roster: &[ReinsuranceCoveredObservation],
        block_totals: &[ReportedBlockReinsuranceTotals],
        ledger_totals: &[ReportedReinsuranceLedgerTotals],
        numerical_policy: &NumericalPolicy,
    ) -> Result<(), String> {
        let (cf_rule, _) = get_rule(numerical_policy, REINSURANCE_CASH_FLOW_METRIC_ID)?;
        let (rsv_rule, _) = get_rule(numerical_policy, REINSURANCE_RESERVE_METRIC_ID)?;
        let mut ord_obs: Vec<&PolicyMonthReinsuranceObservation> = observations.iter().collect();
        ord_obs.sort_by_key(|a| (&a.treaty_id, &a.policy_id, a.treaty_order));
        let roster_refs: Vec<&ReinsuranceCoveredObservation> = roster.iter().collect();
        let mut bt_refs: Vec<&ReportedBlockReinsuranceTotals> = block_totals.iter().collect();
        bt_refs.sort_by_key(|r| {
            (
                r.scenario_id,
                r.block_id.as_str(),
                r.month,
                r.treaty_id.as_str(),
            )
        });
        let lt_refs: Vec<&ReportedReinsuranceLedgerTotals> = ledger_totals.iter().collect();
        let key = (scenario_id, block_id.to_string());
        let empty = BTreeMap::new();
        let prev = self
            .prev_rsv_credit_by_block
            .get(&key)
            .filter(|(pm, _)| month > 0 && pm.checked_add(1) == Some(month))
            .map_or(&empty, |(_, m)| m);
        let mut ctx = ReconCtx::new(cf_rule, rsv_rule, false);
        let mut local_scopes = BTreeMap::new();
        let (keys, curr) = run_block_month_checks(
            &ord_obs,
            &roster_refs,
            &bt_refs,
            &lt_refs,
            prev,
            &mut ctx,
            &mut local_scopes,
        )?;
        self.prev_rsv_credit_by_block.insert(key, (month, curr));
        self.observations_checked += observations.len();
        self.block_months_checked += keys;
        for ((sid, bid), sc) in local_scopes {
            self.scopes
                .entry((sid, bid.to_string()))
                .or_default()
                .add_summary(&sc);
        }
        for ((sid, bid), cnt) in ctx.scope_exceptions {
            *self
                .scope_exceptions
                .entry((sid, bid.to_string()))
                .or_insert(0) += cnt;
        }
        self.bias.merge(&ctx.bias);
        self.worst.merge(ctx.worst);
        self.ingest_exceptions(ctx.exceptions);
        Ok(())
    }

    /// Merge another accumulator in deterministic order.
    pub fn merge(&mut self, other: Self) {
        self.observations_checked += other.observations_checked;
        self.block_months_checked += other.block_months_checked;
        for (k, sc) in other.scopes {
            self.scopes.entry(k).or_default().merge_from(&sc);
        }
        for (k, cnt) in other.scope_exceptions {
            *self.scope_exceptions.entry(k).or_insert(0) += cnt;
        }
        for (k, (m, map)) in other.prev_rsv_credit_by_block {
            let replace = self
                .prev_rsv_credit_by_block
                .get(&k)
                .is_none_or(|(em, _)| m >= *em);
            if replace {
                self.prev_rsv_credit_by_block.insert(k, (m, map));
            }
        }
        self.bias.merge(&other.bias);
        self.worst.merge(other.worst);
        self.total_exception_count += other.total_exception_count;
        self.exceptions_truncated |= other.exceptions_truncated;
        for (k, c) in other.exception_counts_by_kind {
            *self.exception_counts_by_kind.entry(k).or_insert(0) += c;
        }
        self.rei01_failed |= other.rei01_failed;
        self.rei02_failed |= other.rei02_failed;
        self.rei03_failed |= other.rei03_failed;
        if let Some(ev) = other.first_differing_event
            && self
                .first_differing_event
                .as_ref()
                .is_none_or(|c| exc_key(&ev) < exc_key(c))
        {
            self.first_differing_event = Some(ev);
        }
        self.exceptions.extend(other.exceptions);
        self.trim_exceptions();
    }

    /// Finalize the bounded inline verification report (`percentiles_omitted: true`).
    pub fn finish(
        mut self,
        numerical_policy: &NumericalPolicy,
    ) -> Result<ReinsuranceVerificationReport, String> {
        let policy_hash = numerical_policy.compute_hash()?;
        let (_, cf_mat) = get_rule(numerical_policy, REINSURANCE_CASH_FLOW_METRIC_ID)?;
        for (k, cnt) in self.scope_exceptions {
            if let Some(s) = self.scopes.get_mut(&k) {
                s.exception_count = cnt;
            }
        }
        self.exceptions.sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
        self.exceptions.truncate(MAX_STORED_REINSURANCE_EXCEPTIONS);
        let mut cohort_bias = self.bias.finish(REINSURANCE_COHORT_ID, cf_mat);
        cohort_bias.worst_record_id = self.worst.format_id();
        if cohort_bias.materiality_breached {
            self.rei01_failed = true;
        }
        let exceptions_truncated = self.exceptions_truncated
            || self.total_exception_count > MAX_STORED_REINSURANCE_EXCEPTIONS;
        Ok(ReinsuranceVerificationReport {
            numerical_policy_hash: policy_hash,
            observations_checked: self.observations_checked,
            block_months_checked: self.block_months_checked,
            multi_scenario_blocks_checked: 0,
            block_scopes: self
                .scopes
                .into_iter()
                .map(|((s, b), v)| v.to_summary(s, b))
                .collect(),
            cohort_bias,
            first_differing_event: self.first_differing_event,
            total_exception_count: self.total_exception_count,
            exceptions_truncated,
            exception_counts_by_kind: self.exception_counts_by_kind,
            exceptions: self.exceptions,
            rei01_passed: !self.rei01_failed,
            rei02_passed: !self.rei02_failed,
            rei03_passed: !self.rei03_failed,
        })
    }
}

/// Audit per-scenario closing reserve credits vs. weighted expectations, distributions,
/// and execution counts across outer scenarios (`REI-03`).
pub fn audit_multi_scenario_reinsurance(
    input: &MultiScenarioReinsuranceAuditInput,
    numerical_policy: &NumericalPolicy,
) -> Result<ReinsuranceVerificationReport, String> {
    use ReinsuranceExceptionKind as K;
    use ReinsuranceFlowKind as F;
    let policy_hash = numerical_policy.compute_hash()?;
    let (cf_rule, cf_mat) = get_rule(numerical_policy, REINSURANCE_CASH_FLOW_METRIC_ID)?;
    let (rsv_rule, _) = get_rule(numerical_policy, REINSURANCE_RESERVE_METRIC_ID)?;

    let mut ctx = ReconCtx::new(cf_rule, rsv_rule, true);
    let n = input.expected_scenarios.max(input.snapshots.len());
    let mut seen_sids = BTreeSet::new();
    let (f_adj, f_rsv) = (F::TreatyAdjustment, F::ReserveCredit);
    let (k_exp, k_exe) = (
        K::ScenarioWeightOrExpectedMismatch,
        K::ExecutionTotalMismatch,
    );
    for s in &input.snapshots {
        if !seen_sids.insert(s.scenario_id) {
            let sid = s.scenario_id as usize;
            let k = (sid, "__portfolio__", 0, "*", "__scenario__", "");
            ctx.flag(
                k,
                f_rsv,
                k_exe,
                (Some(1.0), Some(2.0)),
                format!("dup scenario {sid}"),
            );
        }
    }

    let mut block_ids: BTreeSet<&String> = input.reported.keys().collect();
    for s in &input.snapshots {
        block_ids.extend(s.blocks.keys());
    }
    let exp_w = if n > 0 { 1.0 / (n as f64) } else { 0.0 };
    for bid in &block_ids {
        let Some(rep) = input.reported.get(*bid) else {
            ctx.ms(bid, "", f_rsv, k_exe, Some((1.0, 0.0)));
            continue;
        };
        let mut bases: BTreeSet<String> =
            rep.expected.ending_reserve_credit.keys().cloned().collect();
        let mut ms = |c, f, k, v| ctx.ms(bid, c, f, k, v);
        if rep.execution_totals.scenarios_executed != n
            || rep.scenario_weighting.scenario_count != n
            || (rep.scenario_weighting.uniform_weight - exp_w).abs() > 1e-12
        {
            ms(
                "scenario_weighting",
                f_rsv,
                k_exe,
                Some((n as f64, rep.execution_totals.scenarios_executed as f64)),
            );
        }
        let mut scens_with_block = 0usize;
        let mut cf_samples = Vec::with_capacity(n);
        for i in 0..n {
            if let Some(blk) = input.snapshots.get(i).and_then(|s| s.blocks.get(*bid)) {
                scens_with_block += 1;
                cf_samples.push(blk.total_net_ceded_cash_flow);
                bases.extend(blk.ending_reserve_credit.keys().cloned());
            } else {
                cf_samples.push(0.0);
            }
        }
        if rep.execution_totals.scenarios_with_block != scens_with_block {
            let p = Some((
                scens_with_block as f64,
                rep.execution_totals.scenarios_with_block as f64,
            ));
            ms("scenarios_with_block", f_adj, k_exe, p);
        }
        let exp_ncf = equal_weight_mean(&cf_samples);
        if !check_det(cf_rule, exp_ncf, rep.expected.net_ceded_cash_flow)?.0 {
            ms(
                "expected_ncf",
                f_adj,
                k_exp,
                Some((exp_ncf, rep.expected.net_ceded_cash_flow)),
            );
        }
        for basis in &bases {
            let samples: Vec<f64> = (0..n)
                .map(|i| {
                    input
                        .snapshots
                        .get(i)
                        .and_then(|s| s.blocks.get(*bid))
                        .and_then(|b| b.ending_reserve_credit.get(basis))
                        .map_or(0.0, |&v| v)
                })
                .collect();
            let (exp_v, sum_v) = (equal_weight_mean(&samples), samples.iter().sum::<f64>());
            let rep_v = rep
                .expected
                .ending_reserve_credit
                .get(basis)
                .map_or(0.0, |&v| v);
            if !check_det(rsv_rule, exp_v, rep_v)?.0 {
                let kind = if n > 1 && check_det(rsv_rule, sum_v, rep_v).is_ok_and(|(m, _)| m) {
                    K::ScenarioStockSummedAsPortfolio
                } else {
                    k_exp
                };
                ms(basis, f_rsv, kind, Some((exp_v, rep_v)));
            }
            if let Some(d) = rep.distribution.ending_reserve_credit.get(basis) {
                let tol = rsv_rule.effective_tolerance(d.mean);
                if !d.min.is_finite()
                    || !d.max.is_finite()
                    || !d.mean.is_finite()
                    || d.mean < d.min - tol
                    || d.mean > d.max + tol
                    || !check_det(rsv_rule, exp_v, d.mean)?.0
                {
                    ms(basis, f_rsv, k_exp, Some((exp_v, d.mean)));
                }
            }
        }
    }

    finalize_report(
        policy_hash,
        input.snapshots.len(),
        0,
        input.reported.len(),
        ctx,
        BTreeMap::new(),
        cf_mat,
    )
}

fn exc_key(e: &ReinsuranceException) -> impl Ord + '_ {
    (
        e.scenario_id,
        &e.block_id,
        e.month,
        &e.treaty_id,
        &e.policy_id,
        &e.coverage_id,
        e.flow_kind,
        e.kind,
    )
}

fn finalize_report<'d>(
    numerical_policy_hash: String,
    observations_checked: usize,
    block_months_checked: usize,
    multi_scenario_blocks_checked: usize,
    mut ctx: ReconCtx<'_, 'd>,
    mut scope_totals: BTreeMap<(usize, &'d str), ReinsuranceScopeSummary>,
    materiality: Option<&MaterialityRule>,
) -> Result<ReinsuranceVerificationReport, String> {
    ctx.exceptions.sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
    for (k, cnt) in ctx.scope_exceptions {
        if let Some(s) = scope_totals.get_mut(&k) {
            s.exception_count = cnt;
        }
    }
    let mut exception_counts_by_kind = BTreeMap::new();
    let (mut f1, mut f2, mut f3) = (false, false, false);
    for exc in &ctx.exceptions {
        *exception_counts_by_kind.entry(exc.kind).or_insert(0) += 1;
        match exc.kind.control_id() {
            "REI-01" => f1 = true,
            "REI-02" => f2 = true,
            _ => f3 = true,
        }
    }
    let mut cohort_bias = ctx.bias.finish(REINSURANCE_COHORT_ID, materiality);
    cohort_bias.worst_record_id = ctx.worst.format_id();
    if cohort_bias.materiality_breached {
        f1 = true;
    }
    let first_differing_event = ctx.exceptions.first().cloned();
    let total_exception_count = ctx.exceptions.len();
    let exceptions_truncated = total_exception_count > MAX_STORED_REINSURANCE_EXCEPTIONS;
    ctx.exceptions.truncate(MAX_STORED_REINSURANCE_EXCEPTIONS);

    Ok(ReinsuranceVerificationReport {
        numerical_policy_hash,
        observations_checked,
        block_months_checked,
        multi_scenario_blocks_checked,
        block_scopes: scope_totals.into_values().collect(),
        cohort_bias,
        first_differing_event,
        total_exception_count,
        exceptions_truncated,
        exception_counts_by_kind,
        exceptions: ctx.exceptions,
        rei01_passed: !f1,
        rei02_passed: !f2,
        rei03_passed: !f3,
    })
}

/// Merge per-scenario [`ReinsuranceVerificationReport`]s plus optional multi-scenario `REI-03` audit.
pub fn merge_scenario_reinsurance_reports(
    reports: &[&ReinsuranceVerificationReport],
    multi_scenario_audit: Option<&ReinsuranceVerificationReport>,
    numerical_policy: &NumericalPolicy,
) -> Result<ReinsuranceVerificationReport, String> {
    let mut all: Vec<&ReinsuranceVerificationReport> = reports.to_vec();
    if let Some(ms) = multi_scenario_audit {
        all.push(ms);
    }
    if all.is_empty() {
        return reconcile_reinsurance(&[], &[], &[], numerical_policy);
    }
    let expected_hash = numerical_policy.compute_hash()?;
    check_consistent_policy_hashes(
        "reinsurance",
        &expected_hash,
        all.iter()
            .enumerate()
            .map(|(i, r)| (i, r.numerical_policy_hash.as_str())),
    )?;
    if all.len() == 1 {
        return Ok(all[0].clone());
    }
    let cf_metric = numerical_policy.metric(REINSURANCE_CASH_FLOW_METRIC_ID)?;
    let mut merged = all[0].clone();
    merged.numerical_policy_hash = expected_hash;
    for r in &all[1..] {
        merged.observations_checked += r.observations_checked;
        merged.block_months_checked += r.block_months_checked;
        merged.multi_scenario_blocks_checked += r.multi_scenario_blocks_checked;
        merged.block_scopes.extend(r.block_scopes.iter().cloned());
        merged.total_exception_count += r.total_exception_count;
        merged.exceptions_truncated |= r.exceptions_truncated;
        for (&kind, &cnt) in &r.exception_counts_by_kind {
            *merged.exception_counts_by_kind.entry(kind).or_insert(0) += cnt;
        }
        merged.exceptions.extend(r.exceptions.iter().cloned());
        merged.rei01_passed &= r.rei01_passed;
        merged.rei02_passed &= r.rei02_passed;
        merged.rei03_passed &= r.rei03_passed;
    }
    merged.block_scopes.sort_by(|a, b| {
        (a.scenario_id, a.block_id.as_str()).cmp(&(b.scenario_id, b.block_id.as_str()))
    });
    let cbs: Vec<&CohortBiasSummary> = all.iter().map(|r| &r.cohort_bias).collect();
    merged.cohort_bias = merge_cohort_bias_summaries(
        REINSURANCE_COHORT_ID,
        &cbs,
        cf_metric.materiality.as_ref(),
        None,
    );
    merged.rei01_passed &= !merged.cohort_bias.materiality_breached;
    merged
        .exceptions
        .sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
    if merged.exceptions.len() > MAX_STORED_REINSURANCE_EXCEPTIONS {
        merged
            .exceptions
            .truncate(MAX_STORED_REINSURANCE_EXCEPTIONS);
        merged.exceptions_truncated = true;
    }
    merged.first_differing_event = merged.exceptions.first().cloned();
    Ok(merged)
}

/// Built-in `ControlDefinition`s for `#636` (`REI-01`, `REI-02`) alongside shipped `REI-03`.
pub fn reinsurance_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::EndOfRun;
    use ControlScope::{Block, Policy};
    [
        ("REI-01", "valuation_actuary", "Reconcile gross less signed ceded to net across covered flows, treaty-only legs, and reserve credits without cross-policy netting", Policy, EndOfRun, "gross_less_signed_ceded_equals_net"),
        ("REI-02", "valuation_actuary", "Verify treaty eligibility, pre-inforce unit NAAR retention, limits, ordering, and block-to-ledger tie-outs", Block, EndOfRun, "treaty_eligibility_unit_retention_and_ledger_tie_out"),
    ]
    .into_iter()
    .map(|(id, owner, purpose, scope, freq, rule)| ControlDefinition {
        control_id: id.into(), owner_role: owner.into(), business_purpose: purpose.into(), applicable_products: ProductApplicability::All, applicable_bases: BasisApplicability::All, scope, frequency: freq, severity: ControlSeverity::Required, comparison_rule: rule.into(), required_evidence: vec![REINSURANCE_RECONCILIATION_EVIDENCE_KEY.into()],
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{ReinsuranceExceptionKind as K, *};
    use crate::common::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };
    use crate::reinsurance::aggregate_multi_scenario_reinsurance;

    fn obs_dc(pid: &str, share: f64, ceded: f64, ex: bool) -> PolicyMonthReinsuranceObservation {
        let line = GrossCededNetLine {
            flow_kind: ReinsuranceFlowKind::DeathClaim,
            coverage_id: "base".into(),
            gross: 100.0,
            ceded,
            net: 100.0 - ceded,
            expected_share: (!ex).then_some(share),
            ..Default::default()
        };
        PolicyMonthReinsuranceObservation {
            block_id: "BLK_RE".into(),
            month: 1,
            policy_id: pid.into(),
            treaty_id: "TR_COINS".into(),
            treaty_kind: "coinsurance".into(),
            treaty_order: 1,
            expected_applicable: !ex,
            active_on_date: true,
            coverage_excluded: ex,
            lines: vec![line],
            ..Default::default()
        }
    }

    fn yrt(pid: &str, db: f64, unit: f64, prem: f64) -> PolicyMonthReinsuranceObservation {
        let line = GrossCededNetLine {
            flow_kind: ReinsuranceFlowKind::YrtPremium,
            coverage_id: "base".into(),
            ceded: prem,
            net: -prem,
            is_treaty_only: true,
            ..Default::default()
        };
        PolicyMonthReinsuranceObservation {
            treaty_id: "TR_YRT".into(),
            treaty_kind: "yrt".into(),
            bom_inforce: 0.5,
            death_benefit_unit: db,
            reserve_or_av_unit: 50_000.0,
            retention: Some(50_000.0),
            observed_ceded_naar_unit: Some(unit),
            lines: vec![line],
            ..obs_dc(pid, 0.0, 0.0, false)
        }
    }

    fn bt(
        tid: &str,
        kind: &str,
        claim: f64,
        yrt_p: f64,
        ncf: f64,
    ) -> ReportedBlockReinsuranceTotals {
        let flows = CededMonthFlows {
            ceded_death_claim: claim,
            yrt_premium: yrt_p,
            ..Default::default()
        };
        ReportedBlockReinsuranceTotals {
            block_id: "BLK_RE".into(),
            month: 1,
            treaty_id: tid.into(),
            treaty_kind: kind.into(),
            flows,
            net_ceded_cash_flow: ncf,
            ..Default::default()
        }
    }

    fn has(r: &ReinsuranceVerificationReport, k: K) -> bool {
        r.exception_counts_by_kind.contains_key(&k)
    }

    #[test]
    fn coinsurance_40_zero_full_excluded_and_yrt_retention_boundaries() {
        let np = NumericalPolicy::default_policy();
        let mut p100 = obs_dc("P100", 1.0, 100.0, false);
        p100.treaty_id = "TR_100".into();
        let obs = vec![
            obs_dc("P40", 0.40, 40.0, false),
            obs_dc("P0", 0.0, 0.0, false),
            p100,
            obs_dc("P_EXCL_OK", 0.0, 0.0, true),
            yrt("YRT_BELOW", 100_000.0, 0.0, 0.0),
            yrt("YRT_ABOVE", 100_001.0, 1.0, 0.0005),
        ];
        let block = vec![
            bt("TR_COINS", "coinsurance", 40.0, 0.0, 40.0),
            bt("TR_100", "coinsurance", 100.0, 0.0, 100.0),
            bt("TR_YRT", "yrt", 0.0, 0.0005, -0.0005),
        ];
        let ldg = ReportedReinsuranceLedgerTotals {
            block_id: "BLK_RE".into(),
            month: 1,
            yrt_premium_posted: 0.0005,
            death_claim_recovery_posted: 140.0,
            ..Default::default()
        };
        assert!(
            reconcile_reinsurance(&obs, &block, &[ldg], &np)
                .unwrap()
                .all_passed()
        );

        let bad = vec![
            obs_dc("P_EXCL_BAD", 0.0, 10.0, true),
            yrt("YRT_BAD", 100_000.0, 25_000.0, 0.0),
        ];
        let fail = reconcile_reinsurance(&bad, &[], &[], &np).unwrap();
        assert!(
            !fail.rei02_passed
                && has(&fail, K::IneligibleTreatyOrCoverage)
                && has(&fail, K::RetentionOrLimitMismatch)
        );
    }

    #[test]
    fn skipped_treaty_duplicate_recovery_unnetted_and_block_ledger_tie_out() {
        let np = NumericalPolicy::default_policy();
        let mut p_skip = obs_dc("P_SKIP", 0.40, 40.0, false);
        p_skip.lines.clear();
        let mut p_dup = obs_dc("P_DUP", 0.40, 40.0, false);
        p_dup.duplicate_recovery_count = 1;
        let obs = vec![
            obs_dc("P1", 0.40, 50.0, false),
            obs_dc("P2", 0.40, 30.0, false),
            p_skip,
            p_dup,
        ];
        let block = vec![bt("TR_COINS", "coinsurance", 120.0, 0.0, 99.0)];
        let ldg = ReportedReinsuranceLedgerTotals {
            block_id: "BLK_RE".into(),
            month: 1,
            death_claim_recovery_posted: 100.0,
            booked_reserve_basis: Some("statutory".into()),
            reserve_credit_change_posted: Some(50.0),
            ..Default::default()
        };
        let rep = reconcile_reinsurance(&obs, &block, &[ldg], &np).unwrap();
        let c = &rep.exception_counts_by_kind;
        assert!(!rep.rei01_passed && !rep.rei02_passed);
        assert_eq!(
            (
                c[&K::ExpectedCededShareMismatch],
                c[&K::SkippedTreaty],
                c[&K::DuplicateRecovery]
            ),
            (2, 1, 1)
        );
        assert!(has(&rep, K::BlockRollupMismatch) && has(&rep, K::LedgerTieOutMismatch));
    }

    #[test]
    fn scenario_repeat_100x_preserves_credit_and_refuses_summed_stock() {
        let np = NumericalPolicy::default_policy();
        let b = BlockReinsuranceSummary {
            total_net_ceded_cash_flow: -45.0,
            ending_reserve_credit: BTreeMap::from([("statutory".into(), 500.0)]),
            ..Default::default()
        };
        let single = BTreeMap::from([("BLK_RE".to_string(), b)]);
        let snapshots: Vec<_> = (0..100)
            .map(|scenario_id| ScenarioReinsuranceSnapshot {
                scenario_id,
                blocks: single.clone(),
            })
            .collect();
        let mut reported =
            aggregate_multi_scenario_reinsurance(100, snapshots.iter().map(|s| &s.blocks));
        let audit = |r: &BTreeMap<String, MultiScenarioBlockReinsuranceSummary>| {
            audit_multi_scenario_reinsurance(
                &MultiScenarioReinsuranceAuditInput {
                    expected_scenarios: 100,
                    snapshots: snapshots.clone(),
                    reported: r.clone(),
                },
                &np,
            )
            .unwrap()
        };
        let pass = audit(&reported);
        assert!(pass.all_passed(), "{:?}", pass.exceptions);
        assert_eq!(
            (
                reported["BLK_RE"].expected.ending_reserve_credit["statutory"],
                reported["BLK_RE"].execution_totals.scenarios_executed
            ),
            (500.0, 100)
        );

        reported
            .get_mut("BLK_RE")
            .unwrap()
            .expected
            .ending_reserve_credit
            .insert("statutory".into(), 50_000.0);
        let fail = audit(&reported);
        assert!(!fail.rei03_passed && has(&fail, K::ScenarioStockSummedAsPortfolio));
    }

    #[test]
    fn missing_reinsurance_evidence_forces_not_evaluated_and_blocked() {
        let cat =
            ControlCatalog::try_new("2026.12.9-test", reinsurance_control_definitions()).unwrap();
        let pass = ControlCheckInput::Evaluate(ControlOutcome::Passed);
        let inputs: BTreeMap<_, _> = cat
            .controls
            .iter()
            .map(|d| (d.control_id.clone(), pass.clone()))
            .collect();
        let rep = cat.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(rep.summary.not_evaluated_required_count, 2);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &rep, None),
            PublicationStatus::Blocked
        );
    }

    #[test]
    fn duplicate_line_detection_unchanged_with_borrowed_keys() {
        let np = NumericalPolicy::default_policy();
        let line_none = GrossCededNetLine {
            flow_kind: ReinsuranceFlowKind::ReserveCredit,
            coverage_id: "base".into(),
            gross: 100.0,
            ceded: 50.0,
            net: 50.0,
            basis: None,
            ..Default::default()
        };
        let line_empty = GrossCededNetLine {
            basis: Some(String::new()),
            ..line_none.clone()
        };
        let mut obs = obs_dc("P1", 0.5, 50.0, false);
        obs.lines = vec![line_none, line_empty];

        let rep = reconcile_reinsurance(&[obs], &[], &[], &np).unwrap();
        assert_eq!(
            rep.exception_counts_by_kind
                .get(&K::DuplicateRecovery)
                .copied(),
            Some(1),
            "None and Some(\"\") basis must collide: {:?}",
            rep.exceptions
        );
    }

    #[test]
    fn block_rollup_key_count_matches_union_of_agg_and_reported() {
        let np = NumericalPolicy::default_policy();
        let mut agg_only = obs_dc("P1", 0.5, 50.0, false);
        agg_only.treaty_id = "TR_AGG".into();
        let both = obs_dc("P2", 0.5, 50.0, false);

        let rep_both = ReportedBlockReinsuranceTotals {
            scenario_id: 0,
            block_id: "BLK_RE".into(),
            month: 1,
            treaty_id: "TR_COINS".into(),
            treaty_kind: "coinsurance".into(),
            flows: CededMonthFlows {
                ceded_death_claim: 50.0,
                ..Default::default()
            },
            net_ceded_cash_flow: 50.0,
            ..Default::default()
        };
        let rep_only = ReportedBlockReinsuranceTotals {
            treaty_id: "TR_REP".into(),
            flows: CededMonthFlows::default(),
            net_ceded_cash_flow: 0.0,
            ..rep_both.clone()
        };

        let rep =
            reconcile_reinsurance(&[agg_only, both], &[rep_both, rep_only], &[], &np).unwrap();
        assert_eq!(rep.block_months_checked, 3);
        assert_eq!(
            rep.exception_counts_by_kind
                .get(&K::BlockRollupMismatch)
                .copied(),
            Some(1),
            "only agg-only TR_AGG with non-zero flow should mismatch: {:?}",
            rep.exceptions
        );
        assert!(
            rep.exceptions
                .iter()
                .any(|e| { e.kind == K::BlockRollupMismatch && e.treaty_id == "TR_AGG" })
        );
    }

    #[test]
    fn reserve_credit_initial_neg_zero_matches_or_insert_plus_eq() {
        let np = NumericalPolicy::default_policy();
        let line = GrossCededNetLine {
            flow_kind: ReinsuranceFlowKind::ReserveCredit,
            coverage_id: "base".into(),
            gross: 0.0,
            ceded: -0.0,
            net: 0.0,
            basis: Some("statutory".into()),
            ..Default::default()
        };
        let mut obs = obs_dc("P1", 0.0, 0.0, false);
        obs.lines = vec![line];
        let rep_block = ReportedBlockReinsuranceTotals {
            scenario_id: 0,
            block_id: "BLK_RE".into(),
            month: 1,
            treaty_id: "TR_COINS".into(),
            treaty_kind: "coinsurance".into(),
            reserve_credit: BTreeMap::from([("statutory".into(), 100.0)]),
            ..Default::default()
        };

        let rep = reconcile_reinsurance(&[obs], &[rep_block], &[], &np).unwrap();
        let exc = rep
            .exceptions
            .iter()
            .find(|e| {
                e.kind == K::BlockRollupMismatch
                    && e.flow_kind == ReinsuranceFlowKind::ReserveCredit
            })
            .expect("expected ReserveCredit BlockRollupMismatch");
        assert_eq!(exc.expected.map(f64::to_bits), Some(0.0_f64.to_bits()));
        assert_eq!(exc.actual, Some(100.0));
        assert_eq!(
            exc.reason,
            "block rollup != policy-month sum: 100.000000 != 0.000000"
        );
    }

    #[test]
    fn inline_accumulator_matches_batch_truncates_and_handles_gaps() {
        use ReinsuranceFlowKind as F;
        let np = NumericalPolicy::default_policy();
        let mk = |bid: &str, m, pid: &str, g, c, n, dup| {
            let mut o = obs_dc(pid, 0.0, 0.0, false);
            (o.block_id, o.month, o.treaty_id, o.duplicate_recovery_count) =
                (bid.into(), m, "T1".into(), dup);
            o.lines = vec![GrossCededNetLine {
                flow_kind: F::DeathClaim,
                coverage_id: "base".into(),
                gross: g,
                ceded: c,
                net: n,
                expected_share: Some(0.4),
                ceded_limit: Some(50.0),
                ..Default::default()
            }];
            o
        };
        let bt = |bid: &str, m, rsv: f64| ReportedBlockReinsuranceTotals {
            block_id: bid.into(),
            month: m,
            treaty_id: "T1".into(),
            treaty_kind: "coinsurance".into(),
            reserve_credit: if rsv != 0.0 {
                BTreeMap::from([("statutory".into(), rsv)])
            } else {
                Default::default()
            },
            ..Default::default()
        };
        let lt = |bid: &str, m, chg| ReportedReinsuranceLedgerTotals {
            block_id: bid.into(),
            month: m,
            booked_reserve_basis: Some("statutory".into()),
            reserve_credit_change_posted: Some(chg),
            ..Default::default()
        };
        // obs-only (B1 m0), reported-only (B2 m0), ledger-only bad runoff (B1 m1), empty (B1 m2), resumed (B1 m3), gap (B2 m2).
        let obs = vec![
            mk("B1", 0, "P1", 100.0, 40.0, 55.0, 1),
            mk("B1", 0, "P2", 200.0, 80.0, 120.0, 0),
            mk("B1", 3, "P1", 100.0, 40.0, 60.0, 0),
        ];
        let bts = vec![bt("B1", 0, 100.0), bt("B2", 0, 50.0), bt("B2", 2, 50.0)];
        let lts = vec![
            lt("B1", 0, 100.0),
            lt("B1", 1, -90.0),
            lt("B1", 2, 0.0),
            lt("B1", 3, 0.0),
            lt("B2", 2, 50.0),
        ];
        let batch = reconcile_reinsurance(&obs, &bts, &lts, &np).unwrap();
        let (mut a1, mut a2) = (
            ReinsuranceInlineAccumulator::new(),
            ReinsuranceInlineAccumulator::new(),
        );
        for (bid, acc, ms) in [
            ("B1", &mut a1, vec![0, 1, 2, 3]),
            ("B2", &mut a2, vec![0, 2]),
        ] {
            for m in ms {
                let om: Vec<_> = obs
                    .iter()
                    .filter(|o| o.block_id == bid && o.month == m)
                    .cloned()
                    .collect();
                let bm: Vec<_> = bts
                    .iter()
                    .filter(|b| b.block_id == bid && b.month == m)
                    .cloned()
                    .collect();
                let lm: Vec<_> = lts
                    .iter()
                    .filter(|l| l.block_id == bid && l.month == m)
                    .cloned()
                    .collect();
                acc.absorb_block_month(0, bid, m, &om, &bm, &lm, &np)
                    .unwrap();
            }
        }
        a1.merge(a2);
        let inl = a1.finish(&np).unwrap();
        assert!(
            !inl.rei02_passed
                && inl.exceptions.iter().any(|e| e.block_id == "B1"
                    && e.month == 1
                    && e.coverage_id == "00219000"
                    && e.expected == Some(-100.0))
        );
        assert_eq!(inl.rei01_passed, batch.rei01_passed);
        assert_eq!(inl.rei02_passed, batch.rei02_passed);
        assert_eq!(inl.rei03_passed, batch.rei03_passed);
        assert_eq!(inl.observations_checked, batch.observations_checked);
        assert_eq!(inl.block_months_checked, batch.block_months_checked);
        assert_eq!(inl.total_exception_count, batch.total_exception_count);
        assert_eq!(inl.exceptions_truncated, batch.exceptions_truncated);
        assert_eq!(inl.block_scopes, batch.block_scopes);
        assert_eq!(inl.exception_counts_by_kind, batch.exception_counts_by_kind);
        assert_eq!(inl.exceptions, batch.exceptions);
        assert_eq!(inl.first_differing_event, batch.first_differing_event);
        assert!(inl.cohort_bias.percentiles_omitted && !batch.cohort_bias.percentiles_omitted);
        assert_eq!(inl.cohort_bias.p50_abs_error, 0.0);
        assert_eq!(inl.cohort_bias.sample_size, batch.cohort_bias.sample_size);
        assert_eq!(
            inl.cohort_bias.individual_failures,
            batch.cohort_bias.individual_failures
        );
        assert_eq!(
            inl.cohort_bias.materiality_breached,
            batch.cohort_bias.materiality_breached
        );
        let big_obs: Vec<_> = (0..600)
            .map(|i| mk("B1", 0, &format!("P{i:04}"), 100.0, 40.0, 50.0, 0))
            .collect();
        let mut big = ReinsuranceInlineAccumulator::new();
        big.absorb_block_month(0, "B1", 0, &big_obs, &[], &[], &np)
            .unwrap();
        let (bi, bb) = (
            big.finish(&np).unwrap(),
            reconcile_reinsurance(&big_obs, &[], &[], &np).unwrap(),
        );
        assert!(
            bi.exceptions_truncated && bi.exceptions.len() == MAX_STORED_REINSURANCE_EXCEPTIONS
        );
        assert_eq!(
            (
                bi.total_exception_count,
                &bi.exception_counts_by_kind,
                &bi.exceptions
            ),
            (
                bb.total_exception_count,
                &bb.exception_counts_by_kind,
                &bb.exceptions
            )
        );
    }

    #[test]
    fn inline_worst_record_id_matches_batch_across_block_month_and_merge_permutations() {
        let np = NumericalPolicy::default_policy();
        let mk_clean = |bid: &str, m: u32, tid: &str, pid: &str| {
            let mut o = obs_dc(pid, 0.0, 0.0, false);
            o.block_id = bid.into();
            o.month = m;
            o.treaty_id = tid.into();
            o.lines = vec![GrossCededNetLine {
                flow_kind: ReinsuranceFlowKind::Premium,
                coverage_id: "base".into(),
                basis: None,
                gross: 100.0,
                ceded: 50.0,
                net: 50.0,
                expected_share: Some(0.5),
                ceded_limit: None,
                is_treaty_only: false,
            }];
            o
        };

        // B0 starts at month 2 while B1 starts at month 1; batch groups by (scenario, month, block).
        let obs = vec![
            mk_clean("B0", 2, "T0", "P00"),
            mk_clean("B1", 1, "T0", "P01"),
            mk_clean("B1", 2, "T0", "P02"),
        ];
        let batch = reconcile_reinsurance(&obs, &[], &[], &np).unwrap();
        assert_eq!(
            batch.cohort_bias.worst_record_id.as_deref(),
            Some("0:B1:1:P01:premium")
        );

        let mut acc_b0 = ReinsuranceInlineAccumulator::new();
        acc_b0
            .absorb_block_month(0, "B0", 2, &obs[0..1], &[], &[], &np)
            .unwrap();
        let mut acc_b1 = ReinsuranceInlineAccumulator::new();
        acc_b1
            .absorb_block_month(0, "B1", 2, &obs[2..3], &[], &[], &np)
            .unwrap();
        acc_b1
            .absorb_block_month(0, "B1", 1, &obs[1..2], &[], &[], &np)
            .unwrap();

        let mut m_01 = acc_b0.clone();
        m_01.merge(acc_b1.clone());
        let mut m_10 = acc_b1;
        m_10.merge(acc_b0);
        let r01 = m_01.finish(&np).unwrap();
        let r10 = m_10.finish(&np).unwrap();
        assert_eq!(
            serde_json::to_vec(&r01).unwrap(),
            serde_json::to_vec(&r10).unwrap()
        );
        assert_eq!(
            r01.cohort_bias.worst_record_id,
            batch.cohort_bias.worst_record_id
        );

        // Intra-observation line permutation is canonicalized by ReinsuranceFlowKind Ord in both paths.
        let mut o_fwd = mk_clean("B0", 1, "T0", "P00");
        o_fwd.lines.push(GrossCededNetLine {
            flow_kind: ReinsuranceFlowKind::DeathClaim,
            coverage_id: "base".into(),
            gross: 100.0,
            ceded: 50.0,
            net: 50.0,
            expected_share: Some(0.5),
            ..Default::default()
        });
        let mut o_rev = o_fwd.clone();
        o_rev.lines.reverse();
        let bf = reconcile_reinsurance(&[o_fwd.clone()], &[], &[], &np).unwrap();
        let br = reconcile_reinsurance(&[o_rev.clone()], &[], &[], &np).unwrap();
        assert_eq!(
            bf.cohort_bias.worst_record_id.as_deref(),
            Some("0:B0:1:P00:premium")
        );
        assert_eq!(
            serde_json::to_vec(&bf).unwrap(),
            serde_json::to_vec(&br).unwrap()
        );
        let mut af = ReinsuranceInlineAccumulator::new();
        af.absorb_block_month(0, "B0", 1, &[o_fwd], &[], &[], &np)
            .unwrap();
        let mut ar = ReinsuranceInlineAccumulator::new();
        ar.absorb_block_month(0, "B0", 1, &[o_rev], &[], &[], &np)
            .unwrap();
        let (rf, rr) = (af.finish(&np).unwrap(), ar.finish(&np).unwrap());
        assert_eq!(
            rf.cohort_bias.worst_record_id,
            bf.cohort_bias.worst_record_id
        );
        assert_eq!(
            serde_json::to_vec(&rf).unwrap(),
            serde_json::to_vec(&rr).unwrap()
        );

        // Round 2 proactive sibling: fractional intra-observation lines and treaty block_totals
        // are canonicalized across both batch and inline paths.
        let mk_line = |cov: &str, ceded: f64| GrossCededNetLine {
            flow_kind: ReinsuranceFlowKind::Premium,
            coverage_id: cov.into(),
            gross: ceded * 2.0,
            ceded,
            net: ceded,
            expected_share: Some(0.5),
            ..Default::default()
        };
        let mut lf_obs = mk_clean("B0", 1, "T0", "P00");
        lf_obs.lines = [1.0, 0.1, 0.1, 0.1]
            .into_iter()
            .enumerate()
            .map(|(i, c)| mk_line(&format!("cov{i}"), c))
            .collect();
        let mut lr_obs = lf_obs.clone();
        lr_obs.lines.reverse();

        let mk_bt = |tid: &str, ceded: f64| ReportedBlockReinsuranceTotals {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 1,
            treaty_id: tid.into(),
            treaty_kind: "coinsurance".into(),
            flows: CededMonthFlows {
                ceded_premium: ceded,
                ..Default::default()
            },
            net_ceded_cash_flow: -ceded,
            ..Default::default()
        };
        let mut extra_obs_f = vec![lf_obs.clone()];
        let mut extra_obs_r = vec![lr_obs.clone()];
        let mut bts_f = vec![mk_bt("T0", 1.3)];
        for (i, c) in [1.0, 0.1, 0.1, 0.1].into_iter().enumerate() {
            let tid = format!("T{}", i + 1);
            let mut o = mk_clean("B0", 1, &tid, &format!("P1{i}"));
            o.lines = vec![mk_line("base", c)];
            extra_obs_f.push(o.clone());
            extra_obs_r.push(o);
            bts_f.push(mk_bt(&tid, c));
        }
        let mut bts_r = bts_f.clone();
        bts_r.reverse();

        let b_lf = reconcile_reinsurance(&extra_obs_f, &bts_f, &[], &np).unwrap();
        let b_lr = reconcile_reinsurance(&extra_obs_r, &bts_r, &[], &np).unwrap();
        assert_eq!(b_lf.total_exception_count, 0);
        assert_eq!(b_lr.total_exception_count, 0);
        assert_eq!(
            serde_json::to_vec(&b_lf).unwrap(),
            serde_json::to_vec(&b_lr).unwrap()
        );
        let mut a_lf = ReinsuranceInlineAccumulator::new();
        a_lf.absorb_block_month(0, "B0", 1, &extra_obs_f, &bts_f, &[], &np)
            .unwrap();
        let mut a_lr = ReinsuranceInlineAccumulator::new();
        a_lr.absorb_block_month(0, "B0", 1, &extra_obs_r, &bts_r, &[], &np)
            .unwrap();
        let (r_lf, r_lr) = (a_lf.finish(&np).unwrap(), a_lr.finish(&np).unwrap());
        assert_eq!(r_lf.total_exception_count, 0);
        assert_eq!(
            serde_json::to_vec(&r_lf).unwrap(),
            serde_json::to_vec(&r_lr).unwrap()
        );
    }

    #[test]
    fn merge_scenario_reinsurance_reports_sorts_and_truncates_canonically() {
        let np = NumericalPolicy::default_policy();
        let make = |sid: usize, n: usize| {
            let obs: Vec<_> = (0..n)
                .map(|i| PolicyMonthReinsuranceObservation {
                    scenario_id: sid,
                    block_id: "B0".into(),
                    month: 1,
                    treaty_id: "T0".into(),
                    policy_id: format!("P{i:03}"),
                    treaty_order: 0,
                    expected_applicable: true,
                    active_on_date: true,
                    lines: vec![GrossCededNetLine {
                        flow_kind: ReinsuranceFlowKind::Premium,
                        coverage_id: "base".into(),
                        gross: 100.0,
                        ceded: 60.0,
                        net: 50.0,
                        expected_share: Some(0.5),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect();
            reconcile_reinsurance(&obs, &[], &[], &np).unwrap()
        };
        let r0 = make(0, 200);
        let r1 = make(1, 200);
        let m_rev = merge_scenario_reinsurance_reports(&[&r1, &r0], None, &np).unwrap();
        let m_fwd = merge_scenario_reinsurance_reports(&[&r0, &r1], None, &np).unwrap();
        assert!(m_rev.exceptions_truncated);
        assert_eq!(m_rev.exceptions.len(), MAX_STORED_REINSURANCE_EXCEPTIONS);
        assert_eq!(m_rev.exceptions, m_fwd.exceptions);
        assert_eq!(
            m_rev.first_differing_event,
            m_rev.exceptions.first().cloned()
        );
        assert_eq!(m_rev.first_differing_event.as_ref().unwrap().scenario_id, 0);
        assert_eq!(
            m_rev.exception_counts_by_kind.values().sum::<usize>(),
            m_rev.total_exception_count
        );
        let r0_big = make(0, 280);
        assert!(r0_big.exceptions_truncated);
        let m_trunc = merge_scenario_reinsurance_reports(&[&r1, &r0_big], None, &np).unwrap();
        assert!(m_trunc.exceptions_truncated);
        assert_eq!(m_trunc.exceptions.len(), MAX_STORED_REINSURANCE_EXCEPTIONS);
        assert_eq!(
            m_trunc.first_differing_event.as_ref().unwrap().scenario_id,
            0
        );
    }

    #[test]
    fn missing_expected_line_batch_inline_boundaries_and_serde() {
        let np = NumericalPolicy::default_policy();
        use ReinsuranceFlowKind as F;
        let base = |tid: &str, kind: &str, lines| PolicyMonthReinsuranceObservation {
            block_id: "B0".into(),
            month: 1,
            policy_id: "P1".into(),
            treaty_id: tid.into(),
            treaty_kind: kind.into(),
            treaty_order: 1,
            expected_applicable: true,
            active_on_date: true,
            bom_inforce: 1.0,
            lines,
            ..Default::default()
        };
        let co = |ev, lines| PolicyMonthReinsuranceObservation {
            expected_evidence: ev,
            ..base("TC", "coinsurance", lines)
        };
        let yr = |inf, db, dc, ret, rt, lines| PolicyMonthReinsuranceObservation {
            bom_inforce: inf,
            death_benefit_unit: db,
            retention: ret,
            expected_evidence: Some(ReinsuranceExpectedEvidence {
                gross_death_claims: dc,
                yrt_period_rate: rt,
                ..Default::default()
            }),
            ..base("TY", "yrt", lines)
        };
        let l = |fk, cov: &str, g, c, s, to| GrossCededNetLine {
            flow_kind: fk,
            coverage_id: cov.into(),
            gross: g,
            ceded: c,
            net: g - c,
            expected_share: s,
            is_treaty_only: to,
            ..Default::default()
        };
        let cev = |p, d, s, m, sh, cm| {
            Some(ReinsuranceExpectedEvidence {
                gross_premium: p,
                gross_death_claims: d,
                gross_surrender_benefits: s,
                gross_maturity_benefit: m,
                coinsurance_share: sh,
                commission_rate: cm,
                yrt_period_rate: None,
            })
        };
        let pr = |g, c, s| l(F::Premium, "base", g, c, s, false);
        let yp = |c| l(F::YrtPremium, "base", 0.0, c, None, true);
        let run_obs = |o: PolicyMonthReinsuranceObservation| {
            let mut f = CededMonthFlows::default();
            for x in &o.lines {
                match x.flow_kind {
                    F::Premium => f.ceded_premium += x.ceded,
                    F::DeathClaim => f.ceded_death_claim += x.ceded,
                    F::SurrenderBenefit => f.ceded_surrender += x.ceded,
                    F::MaturityBenefit => f.ceded_maturity_benefit += x.ceded,
                    F::CedingCommission => f.ceding_commission += x.ceded,
                    F::YrtPremium => f.yrt_premium += x.ceded,
                    _ => {}
                }
            }
            let b = [ReportedBlockReinsuranceTotals {
                block_id: "B0".into(),
                month: 1,
                treaty_id: o.treaty_id.clone(),
                treaty_kind: o.treaty_kind.clone(),
                flows: f,
                net_ceded_cash_flow: f.net_ceded_cash_flow(),
                ..Default::default()
            }];
            let lg = [ReportedReinsuranceLedgerTotals {
                block_id: "B0".into(),
                month: 1,
                coinsurance_ceded_premium_posted: f.ceded_premium,
                yrt_premium_posted: f.yrt_premium,
                ceding_commission_posted: f.ceding_commission,
                death_claim_recovery_posted: f.ceded_death_claim,
                surrender_recovery_posted: f.ceded_surrender,
                maturity_recovery_posted: f.ceded_maturity_benefit,
                ..Default::default()
            }];
            let obs = [o];
            let bat = reconcile_reinsurance(&obs, &b, &lg, &np).unwrap();
            let mut acc = ReinsuranceInlineAccumulator::new();
            acc.absorb_block_month(0, "B0", 1, &obs, &b, &lg, &np)
                .unwrap();
            let inl = acc.finish(&np).unwrap();
            assert_eq!(
                (inl.rei01_passed, inl.rei02_passed, inl.rei03_passed),
                (bat.rei01_passed, bat.rei02_passed, bat.rei03_passed)
            );
            assert_eq!(
                (
                    &inl.exception_counts_by_kind,
                    &inl.exceptions,
                    &inl.first_differing_event
                ),
                (
                    &bat.exception_counts_by_kind,
                    &bat.exceptions,
                    &bat.first_differing_event
                )
            );
            bat
        };
        let chk_m = |lbl: &str, o, fk, exp| {
            let r = run_obs(o);
            assert!(
                r.rei01_passed && !r.rei02_passed && r.rei03_passed && r.total_exception_count == 1,
                "{lbl}: {:?}",
                r.exceptions
            );
            let e = &r.exceptions[0];
            assert_eq!(
                (
                    e.kind,
                    e.flow_kind,
                    e.coverage_id.as_str(),
                    e.expected,
                    e.actual,
                    e.abs_diff
                ),
                (K::MissingExpectedLine, fk, "base", Some(exp), None, None),
                "{lbl}"
            );
        };
        let base_co = [
            pr(100.0, 40.0, Some(0.4)),
            l(F::DeathClaim, "base", 50.0, 20.0, Some(0.4), false),
            l(F::SurrenderBenefit, "base", 25.0, 10.0, Some(0.4), false),
            l(F::MaturityBenefit, "base", 10.0, 4.0, Some(0.4), false),
            l(F::CedingCommission, "base", 0.0, 10.0, None, true),
        ];
        let full_ev = cev(100.0, 50.0, 25.0, 10.0, Some(0.4), Some(0.25));
        for (i, fk, exp) in [
            (0, F::Premium, 40.0),
            (1, F::DeathClaim, 20.0),
            (2, F::SurrenderBenefit, 10.0),
            (3, F::MaturityBenefit, 4.0),
            (4, F::CedingCommission, 10.0),
        ] {
            let mut ls = base_co.to_vec();
            ls.remove(i);
            chk_m(fk.as_str(), co(full_ev.clone(), ls), fk, exp);
        }
        let mut rider = base_co.to_vec();
        rider[1].coverage_id = "rider".into();
        let mut inact = co(
            cev(100.0, 50.0, 0.0, 0.0, Some(0.4), None),
            vec![pr(100.0, 0.0, Some(0.4))],
        );
        inact.active_on_date = false;
        let mut excl = co(
            cev(100.0, 50.0, 0.0, 0.0, Some(0.4), None),
            vec![pr(100.0, 0.0, Some(0.4))],
        );
        excl.coverage_excluded = true;
        macro_rules! m { ($($lbl:expr => $o:expr => $fk:expr, $e:expr);+ $(;)?) => { $(chk_m($lbl, $o, $fk, $e);)+ }; }
        m![
            "rider_no_mask" => co(full_ev, rider) => F::DeathClaim, 20.0;
            "yrt_omit_prem" => yr(1.0, 100_000.0, 100.0, Some(50_000.0), Some(0.001), vec![l(F::DeathClaim, "base", 100.0, 50.0, Some(0.5), false)]) => F::YrtPremium, 50.0;
            "yrt_omit_dc" => yr(1.0, 100_000.0, 100.0, Some(50_000.0), Some(0.001), vec![yp(50.0)]) => F::DeathClaim, 50.0;
            "yrt_dc_above_1e_10" => yr(1.0, 100_000.0, 1e-5, Some(50_000.0), Some(0.001), vec![yp(50.0)]) => F::DeathClaim, 0.5e-5;
        ];
        macro_rules! ok { ($($o:expr);+ $(;)?) => { { let mut i = 0; $(let r = run_obs($o); assert!(r.all_passed(), "ok[{i}]: {:?}", r.exceptions); i += 1;)+ let _ = i; } }; }
        ok![
            co(cev(0.0, 0.0, 0.0, 0.0, Some(0.4), Some(0.25)), vec![pr(0.0, 0.0, Some(0.4))]);
            co(cev(100.0, 50.0, 0.0, 0.0, Some(0.0), Some(0.25)), vec![pr(100.0, 0.0, Some(0.0))]);
            co(cev(100.0, 0.0, 0.0, 0.0, Some(0.4), None), vec![pr(100.0, 40.0, Some(0.4))]);
            co(cev(100.0, 0.0, 0.0, 0.0, Some(0.4), Some(0.0)), vec![pr(100.0, 40.0, Some(0.4))]);
            inact;
            excl;
            yr(0.0, 100_000.0, 100.0, Some(50_000.0), None, vec![yp(0.0)]);
            yr(1.0, 50_000.0 + 0.5e-10, 100.0, Some(50_000.0), None, vec![yp(0.0)]);
            yr(1.0, 100_000.0, 1e-10, Some(50_000.0), Some(0.001), vec![yp(50.0)]);
        ];
        macro_rules! diag { ($($lbl:expr => $o:expr => $k:expr);+ $(;)?) => { $(let r = run_obs($o); assert_eq!(r.exception_counts_by_kind.get(&$k), Some(&1), "{}: {:?}", $lbl, r.exceptions); if $k == K::SkippedTreaty { assert!(!r.exception_counts_by_kind.contains_key(&K::MissingExpectedLine)); })+ }; }
        let p0 = base_co[0].clone();
        diag![
            "miss_rate" => yr(1.0, 50_000.0 + 2e-10, 0.0, Some(50_000.0), None, vec![yp(0.0)]) => K::RetentionOrLimitMismatch;
            "skip" => co(cev(100.0, 50.0, 0.0, 0.0, Some(0.4), None), vec![]) => K::SkippedTreaty;
            "nan_ev" => co(cev(f64::NAN, 0.0, 0.0, 0.0, Some(0.4), None), vec![p0.clone()]) => K::NonFiniteValue;
            "no_share" => co(cev(100.0, 0.0, 0.0, 0.0, None, None), vec![p0.clone()]) => K::ExpectedCededShareMismatch;
            "no_ret" => yr(1.0, 100_000.0, 0.0, None, Some(0.001), vec![yp(50.0)]) => K::RetentionOrLimitMismatch;
            "neg_rate" => yr(1.0, 100_000.0, 0.0, Some(50_000.0), Some(-0.001), vec![yp(50.0)]) => K::NonFiniteValue;
            "bad_share" => co(cev(100.0, 0.0, 0.0, 0.0, Some(1.5), None), vec![p0.clone()]) => K::ExpectedCededShareMismatch;
            "bad_comm" => co(cev(100.0, 0.0, 0.0, 0.0, Some(0.4), Some(1.2)), vec![p0]) => K::ExpectedCededShareMismatch;
        ];
        let mut v = serde_json::to_value(co(None, vec![])).unwrap();
        assert!(v.get("expected_evidence").is_none());
        v.as_object_mut().unwrap().remove("expected_evidence");
        assert!(
            serde_json::from_value::<PolicyMonthReinsuranceObservation>(v)
                .unwrap()
                .expected_evidence
                .is_none()
        );
    }

    #[test]
    fn missing_expected_observation_batch_inline_roster_and_legacy_none() {
        let np = NumericalPolicy::default_policy();
        use ReinsuranceFlowKind as F;
        let rk = |s, b: &str, m, p: &str, t: &str| ReinsuranceCoveredObservation {
            scenario_id: s,
            block_id: b.into(),
            month: m,
            policy_id: p.into(),
            treaty_id: t.into(),
        };
        let mk_obs =
            |s, b: &str, m, p: &str, t: &str, ev, lines| PolicyMonthReinsuranceObservation {
                scenario_id: s,
                block_id: b.into(),
                month: m,
                policy_id: p.into(),
                treaty_id: t.into(),
                treaty_kind: "coinsurance".into(),
                treaty_order: 1,
                expected_applicable: true,
                active_on_date: true,
                bom_inforce: 1.0,
                expected_evidence: ev,
                lines,
                ..Default::default()
            };
        let prem = |g, c| GrossCededNetLine {
            flow_kind: F::Premium,
            coverage_id: "base".into(),
            gross: g,
            ceded: c,
            net: g - c,
            expected_share: Some(0.5),
            ..Default::default()
        };
        let ev50 = |g| {
            Some(ReinsuranceExpectedEvidence {
                gross_premium: g,
                coinsurance_share: Some(0.5),
                ..Default::default()
            })
        };
        let run_both = |obs: &[PolicyMonthReinsuranceObservation],
                        roster: &[ReinsuranceCoveredObservation],
                        bt: &[ReportedBlockReinsuranceTotals],
                        lt: &[ReportedReinsuranceLedgerTotals]| {
            let bat = reconcile_reinsurance_with_roster(obs, roster, bt, lt, &np).unwrap();
            let mut acc = ReinsuranceInlineAccumulator::new();
            let mut bms: BTreeSet<(usize, &str, u32)> = obs
                .iter()
                .map(|o| (o.scenario_id, o.block_id.as_str(), o.month))
                .collect();
            bms.extend(
                roster
                    .iter()
                    .map(|r| (r.scenario_id, r.block_id.as_str(), r.month)),
            );
            bms.extend(
                bt.iter()
                    .map(|r| (r.scenario_id, r.block_id.as_str(), r.month)),
            );
            bms.extend(
                lt.iter()
                    .map(|l| (l.scenario_id, l.block_id.as_str(), l.month)),
            );
            for (sid, bid, m) in bms {
                let om: Vec<_> = obs
                    .iter()
                    .filter(|o| (o.scenario_id, o.block_id.as_str(), o.month) == (sid, bid, m))
                    .cloned()
                    .collect();
                let rm: Vec<_> = roster
                    .iter()
                    .filter(|r| (r.scenario_id, r.block_id.as_str(), r.month) == (sid, bid, m))
                    .cloned()
                    .collect();
                let bm: Vec<_> = bt
                    .iter()
                    .filter(|r| (r.scenario_id, r.block_id.as_str(), r.month) == (sid, bid, m))
                    .cloned()
                    .collect();
                let lm: Vec<_> = lt
                    .iter()
                    .filter(|l| (l.scenario_id, l.block_id.as_str(), l.month) == (sid, bid, m))
                    .cloned()
                    .collect();
                acc.absorb_block_month_with_roster(sid, bid, m, &om, &rm, &bm, &lm, &np)
                    .unwrap();
            }
            let inl = acc.finish(&np).unwrap();
            assert_eq!(
                (inl.rei01_passed, inl.rei02_passed, inl.rei03_passed),
                (bat.rei01_passed, bat.rei02_passed, bat.rei03_passed)
            );
            assert_eq!(
                (
                    inl.observations_checked,
                    inl.block_months_checked,
                    inl.total_exception_count,
                    &inl.exception_counts_by_kind,
                    &inl.exceptions,
                    &inl.first_differing_event,
                    &inl.block_scopes,
                ),
                (
                    bat.observations_checked,
                    bat.block_months_checked,
                    bat.total_exception_count,
                    &bat.exception_counts_by_kind,
                    &bat.exceptions,
                    &bat.first_differing_event,
                    &bat.block_scopes,
                )
            );
            bat
        };
        let chk_missing =
            |lbl: &str, r: &ReinsuranceVerificationReport, pid: &str, tid: &str, m| {
                assert!(
                    r.rei01_passed && !r.rei02_passed && r.rei03_passed,
                    "{lbl}: {:?}",
                    r.exceptions
                );
                assert!(
                    r.exceptions.iter().any(|e| {
                        e.kind == K::MissingExpectedObservation
                            && e.policy_id == pid
                            && e.treaty_id == tid
                            && e.month == m
                            && e.coverage_id.is_empty()
                            && e.flow_kind == F::Premium
                            && e.expected == Some(1.0)
                            && e.actual.is_none()
                            && e.abs_diff.is_none()
                            && e.reason == K::MissingExpectedObservation.reason()
                    }),
                    "{lbl}: {:?}",
                    r.exceptions
                );
            };

        // 1. Dropped policy observation with omitted totals, plus duplicate roster key and unrelated replacement.
        let p0 = mk_obs(0, "B0", 1, "P0", "T0", ev50(100.0), vec![prem(100.0, 50.0)]);
        let extra = mk_obs(0, "B0", 1, "P_X", "T0", ev50(20.0), vec![prem(20.0, 10.0)]);
        let bt = [ReportedBlockReinsuranceTotals {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 1,
            treaty_id: "T0".into(),
            treaty_kind: "coinsurance".into(),
            flows: CededMonthFlows {
                ceded_premium: 60.0,
                ..Default::default()
            },
            net_ceded_cash_flow: -60.0,
            ..Default::default()
        }];
        let lt = [ReportedReinsuranceLedgerTotals {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 1,
            coinsurance_ceded_premium_posted: 60.0,
            ..Default::default()
        }];
        let roster = [
            rk(0, "B0", 1, "P0", "T0"),
            rk(0, "B0", 1, "P1", "T0"),
            rk(0, "B0", 1, "P1", "T0"),
        ];
        let r = run_both(&[p0.clone(), extra.clone()], &roster, &bt, &lt);
        assert_eq!(r.total_exception_count, 1);
        assert_eq!(r.cohort_bias.sample_size, 2);
        assert_eq!(r.block_scopes[0].abs_residual_sum, 0.0);
        assert_eq!(r.block_scopes[0].exception_count, 1);
        chk_missing("dropped_with_dup_and_extra", &r, "P1", "T0", 1);
        let r_shuf = run_both(
            &[extra, p0.clone()],
            &[roster[1].clone(), roster[0].clone(), roster[2].clone()],
            &bt,
            &lt,
        );
        assert_eq!(
            serde_json::to_vec(&r).unwrap(),
            serde_json::to_vec(&r_shuf).unwrap()
        );

        // 2. Dropped synthetic settlement observations at month 0 and month 1.
        let s0 = settlement_observation_policy_id(0, "T0");
        let s1 = settlement_observation_policy_id(1, "T0");
        let rs0 = run_both(&[], &[rk(0, "B0", 0, &s0, "T0")], &[], &[]);
        chk_missing("dropped_m0_settlement", &rs0, &s0, "T0", 0);
        let rs1 = run_both(&[], &[rk(0, "B0", 1, &s1, "T0")], &[], &[]);
        chk_missing("dropped_m1_settlement", &rs1, &s1, "T0", 1);
        // 3. Roster-only month creates explicit scope without inflating counts.
        assert_eq!(
            (
                rs1.observations_checked,
                rs1.block_months_checked,
                rs1.block_scopes[0].observation_count,
                rs1.block_scopes[0].exception_count
            ),
            (0, 0, 0, 1)
        );
        assert_eq!(rs1.first_differing_event.as_ref(), rs1.exceptions.first());

        // 4. Five-part key isolation (scenario, block, month, policy, treaty).
        for (lbl, o) in [
            (
                "wrong_scenario",
                mk_obs(1, "B0", 1, "P0", "T0", ev50(0.0), vec![prem(0.0, 0.0)]),
            ),
            (
                "wrong_block",
                mk_obs(0, "B1", 1, "P0", "T0", ev50(0.0), vec![prem(0.0, 0.0)]),
            ),
            (
                "wrong_month",
                mk_obs(0, "B0", 2, "P0", "T0", ev50(0.0), vec![prem(0.0, 0.0)]),
            ),
            (
                "wrong_treaty",
                mk_obs(0, "B0", 1, "P0", "T1", ev50(0.0), vec![prem(0.0, 0.0)]),
            ),
        ] {
            let ri = run_both(&[o], &[rk(0, "B0", 1, "P0", "T0")], &[], &[]);
            chk_missing(lbl, &ri, "P0", "T0", 1);
        }

        // 5. Rostered non-synthetic None expected_evidence fails REI-02; only exact settlement IDs exempt.
        for (lbl, m, pid, exp_pass) in [
            ("real_none", 1, "P0", false),
            ("fake_prefix", 1, "__treaty_fake__", false),
            ("wrong_month_id", 0, "__treaty_reserve_T0__", false),
            ("wrong_treaty_id", 0, "__treaty_month0_T1__", false),
            ("exact_m0", 0, &s0, true),
            ("exact_m1", 1, &s1, true),
        ] {
            let o = mk_obs(0, "B0", m, pid, "T0", None, vec![prem(0.0, 0.0)]);
            let ro = [rk(0, "B0", m, pid, "T0")];
            let res = run_both(&[o], &ro, &[], &[]);
            if exp_pass {
                assert!(res.all_passed(), "{lbl}: {:?}", res.exceptions);
            } else {
                assert!(res.rei01_passed && !res.rei02_passed, "{lbl}");
                let e = &res.exceptions[0];
                assert_eq!(
                    (
                        e.kind,
                        e.coverage_id.as_str(),
                        e.flow_kind,
                        e.expected,
                        e.actual,
                        e.abs_diff,
                        e.reason.as_str()
                    ),
                    (
                        K::MissingExpectedLine,
                        "base",
                        F::Premium,
                        Some(1.0),
                        None,
                        None,
                        "missing expected_evidence"
                    ),
                    "{lbl}"
                );
            }
        }

        // 6. Legacy empty-roster wrappers keep None skip and detect no missing observations.
        let legacy_obs = [mk_obs(0, "B0", 1, "P0", "T0", None, vec![prem(0.0, 0.0)])];
        let lbat = reconcile_reinsurance(&legacy_obs, &[], &[], &np).unwrap();
        let mut lacc = ReinsuranceInlineAccumulator::new();
        lacc.absorb_block_month(0, "B0", 1, &legacy_obs, &[], &[], &np)
            .unwrap();
        let linl = lacc.finish(&np).unwrap();
        assert!(lbat.all_passed() && linl.all_passed());

        // 7. Present empty observation triggers SkippedTreaty, not MissingExpectedObservation.
        let empty_obs = [mk_obs(0, "B0", 1, "P0", "T0", ev50(100.0), vec![])];
        let re = run_both(&empty_obs, &[rk(0, "B0", 1, "P0", "T0")], &[], &[]);
        assert_eq!(re.exception_counts_by_kind.get(&K::SkippedTreaty), Some(&1));
        assert!(
            !re.exception_counts_by_kind
                .contains_key(&K::MissingExpectedObservation)
        );
    }

    #[test]
    fn cohort_bias_individual_failures_counts_failures_not_passes_864() {
        use ReinsuranceExceptionKind as K;
        use ReinsuranceFlowKind as F;
        let np = NumericalPolicy::default_policy();
        let line_with_share = |ceded: f64, net: f64, share: Option<f64>| GrossCededNetLine {
            flow_kind: F::Premium,
            coverage_id: "base".into(),
            gross: 100.0,
            ceded,
            net,
            expected_share: share,
            ..Default::default()
        };
        let obs = |pid: &str, lines: Vec<GrossCededNetLine>| PolicyMonthReinsuranceObservation {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 1,
            policy_id: pid.into(),
            treaty_id: "T0".into(),
            treaty_kind: "coinsurance".into(),
            treaty_order: 1,
            expected_applicable: true,
            active_on_date: true,
            bom_inforce: 1.0,
            lines,
            ..Default::default()
        };
        let run_both = |records: &[PolicyMonthReinsuranceObservation]| {
            let bat = reconcile_reinsurance(records, &[], &[], &np).unwrap();
            let mut acc = ReinsuranceInlineAccumulator::new();
            acc.absorb_block_month(0, "B0", 1, records, &[], &[], &np)
                .unwrap();
            let inl = acc.finish(&np).unwrap();
            assert_eq!(
                (
                    bat.cohort_bias.sample_size,
                    bat.cohort_bias.individual_failures
                ),
                (
                    inl.cohort_bias.sample_size,
                    inl.cohort_bias.individual_failures
                )
            );
            bat
        };

        // Clean lines (both expected_share: Some and None) record 0 individual_failures.
        let clean = run_both(&[
            obs("P0", vec![line_with_share(50.0, 50.0, Some(0.5))]),
            obs("P1", vec![line_with_share(40.0, 60.0, None)]),
        ]);
        assert_eq!(clean.cohort_bias.sample_size, 2);
        assert_eq!(clean.cohort_bias.individual_failures, 0);

        // One share mismatch + one net mismatch record exactly 2 individual_failures.
        let mixed = run_both(&[
            obs("P0", vec![line_with_share(50.0, 50.0, Some(0.5))]),
            obs("P1", vec![line_with_share(40.0, 60.0, None)]),
            obs("P2", vec![line_with_share(49.0, 51.0, Some(0.5))]), // ExpectedCededShareMismatch
            obs("P3", vec![line_with_share(40.0, 59.0, None)]),      // GrossCededNetMismatch
        ]);
        assert_eq!(mixed.cohort_bias.sample_size, 4);
        assert_eq!(mixed.cohort_bias.individual_failures, 2);
        assert_eq!(
            mixed
                .exception_counts_by_kind
                .get(&K::ExpectedCededShareMismatch),
            Some(&1)
        );
        assert_eq!(
            mixed
                .exception_counts_by_kind
                .get(&K::GrossCededNetMismatch),
            Some(&1)
        );
    }
}
