//! Pure independent reserve inventory, carry provenance, and policy-block-portfolio
//! bridge reconciliation (`spec/reserve-coverage-reconciliation/`, `#641` `RSV-01..03`).

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::{
    CohortBiasAccumulator, CohortBiasSummary, DeterministicPointOutcome, DeterministicRule,
    ExactF64Sum, MaterialityRule, NumericalPolicy, check_consistent_policy_hashes,
    compare_deterministic_value, copy_str_reuse, merge_cohort_bias_summaries,
};

pub const RESERVE_COVERAGE_EVIDENCE_KEY: &str = "reserve_coverage_verification";
pub const RESERVE_COVERAGE_COHORT_ID: &str = "reserve_coverage_bridge";
pub const RESERVE_COVERAGE_STAT_METRIC_ID: &str = "statutory_reserve";
pub const RESERVE_COVERAGE_GAAP_METRIC_ID: &str = "gaap_reserve";
pub const MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReserveScheduleRule {
    Monthly,
    Annual,
    EveryN(u32),
    Schedule(Vec<u32>),
    WindowThenAnniversary { monthly_until: u32 },
    AggregateOnly,
}

impl ReserveScheduleRule {
    pub fn validate(&self) -> Result<(), String> {
        if matches!(self, Self::EveryN(0)) {
            return Err("ReserveScheduleRule::EveryN interval must be > 0".to_string());
        }
        Ok(())
    }

    pub fn is_firing_month(&self, alm_month: u32, policy_month: u32) -> bool {
        match self {
            Self::Monthly => true,
            Self::Annual => alm_month.is_multiple_of(12),
            Self::EveryN(n) => *n > 0 && alm_month.is_multiple_of(*n),
            Self::Schedule(months) => months.contains(&alm_month),
            Self::WindowThenAnniversary { monthly_until } => {
                alm_month == 0
                    || alm_month <= *monthly_until
                    || policy_month.saturating_sub(1).is_multiple_of(12)
            }
            Self::AggregateOnly => false,
        }
    }

    /// Most recent prior firing month `< alm_month`, or `None` before the first firing.
    pub fn latest_prior_firing_month(&self, alm_month: u32, policy_month: u32) -> Option<u32> {
        if alm_month == 0 || matches!(self, Self::AggregateOnly) {
            return None;
        }
        (0..alm_month).rev().find(|&m| {
            let pm = policy_month.saturating_sub(alm_month - m);
            self.is_firing_month(m, pm)
        })
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedReserveKind {
    #[default]
    FreshValuation,
    ValidCarry,
    ExplicitExemption,
    DerivedResult,
    AggregateOnly,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProducedReserveKind {
    #[default]
    FreshValuation,
    Carried,
    CarriedFlat,
    Derived,
    Schedule,
    AccountValueLiability,
    AggregateOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReserveContractInput {
    pub policy_id: String,
    pub inforce: bool,
    pub policy_month: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exemption_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReserveBasisRuleInput {
    pub basis: String,
    pub schedule: ReserveScheduleRule,
    #[serde(default)]
    pub is_derived: bool,
    pub method: String,
    pub edition: String,
    pub execution_path: String,
    #[serde(default = "default_true")]
    pub allow_zero: bool,
    #[serde(default)]
    pub allow_negative: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedReserveUnit {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub policy_id: String,
    pub basis: String,
    pub expected_kind: ExpectedReserveKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_source_month: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_source_date: Option<NaiveDate>,
    pub expected_method: String,
    pub expected_edition: String,
    pub expected_execution_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exemption_reason: Option<String>,
    #[serde(default = "default_true")]
    pub allow_zero: bool,
    #[serde(default)]
    pub allow_negative: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedReserveRef<'a> {
    pub expected_kind: ExpectedReserveKind,
    pub expected_source_month: Option<u32>,
    pub expected_source_date: Option<NaiveDate>,
    pub expected_method: &'a str,
    pub expected_edition: &'a str,
    pub expected_execution_path: &'a str,
    pub exemption_reason: Option<&'a str>,
    pub allow_zero: bool,
    pub allow_negative: bool,
}

impl<'a> ExpectedReserveRef<'a> {
    pub fn to_owned_unit(
        self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        policy_id: &str,
        basis: &str,
    ) -> ExpectedReserveUnit {
        ExpectedReserveUnit {
            scenario_id,
            block_id: block_id.to_string(),
            month,
            policy_id: policy_id.to_string(),
            basis: basis.to_string(),
            expected_kind: self.expected_kind,
            expected_source_month: self.expected_source_month,
            expected_source_date: self.expected_source_date,
            expected_method: self.expected_method.to_string(),
            expected_edition: self.expected_edition.to_string(),
            expected_execution_path: self.expected_execution_path.to_string(),
            exemption_reason: self.exemption_reason.map(str::to_string),
            allow_zero: self.allow_zero,
            allow_negative: self.allow_negative,
        }
    }
}

impl<'a> From<&'a ExpectedReserveUnit> for ExpectedReserveRef<'a> {
    fn from(u: &'a ExpectedReserveUnit) -> Self {
        Self {
            expected_kind: u.expected_kind,
            expected_source_month: u.expected_source_month,
            expected_source_date: u.expected_source_date,
            expected_method: &u.expected_method,
            expected_edition: &u.expected_edition,
            expected_execution_path: &u.expected_execution_path,
            exemption_reason: u.exemption_reason.as_deref(),
            allow_zero: u.allow_zero,
            allow_negative: u.allow_negative,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProducedReserveRef<'a> {
    pub produced_kind: ProducedReserveKind,
    pub amount: f64,
    pub source_month: Option<u32>,
    pub source_date: Option<NaiveDate>,
    pub method: &'a str,
    pub edition: &'a str,
    pub execution_path: &'a str,
}

impl<'a> ProducedReserveRef<'a> {
    pub fn to_owned_obs(
        self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        policy_id: &str,
        basis: &str,
    ) -> ProducedReserveObservation {
        ProducedReserveObservation {
            scenario_id,
            block_id: block_id.to_string(),
            month,
            policy_id: policy_id.to_string(),
            basis: basis.to_string(),
            produced_kind: self.produced_kind,
            amount: self.amount,
            source_month: self.source_month,
            source_date: self.source_date,
            method: self.method.to_string(),
            edition: self.edition.to_string(),
            execution_path: self.execution_path.to_string(),
        }
    }
}

impl<'a> From<&'a ProducedReserveObservation> for ProducedReserveRef<'a> {
    fn from(o: &'a ProducedReserveObservation) -> Self {
        Self {
            produced_kind: o.produced_kind,
            amount: o.amount,
            source_month: o.source_month,
            source_date: o.source_date,
            method: &o.method,
            edition: &o.edition,
            execution_path: &o.execution_path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProducedReserveObservation {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub policy_id: String,
    pub basis: String,
    pub produced_kind: ProducedReserveKind,
    pub amount: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_month: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_date: Option<NaiveDate>,
    pub method: String,
    pub edition: String,
    pub execution_path: String,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AggregateOverlayKind {
    #[default]
    Adjustment,
    Floor,
    Diversification,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateOverlayItem {
    pub kind: AggregateOverlayKind,
    pub item_id: String,
    pub amount: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportedBlockReserveBridge {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub basis: String,
    pub reported_block_total: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlays: Vec<AggregateOverlayItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportedPortfolioReserveTotal {
    pub scenario_id: usize,
    pub month: u32,
    pub basis: String,
    pub reported_portfolio_total: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReserveCoverageExceptionKind {
    MissingBasis,
    InvalidInventoryRule,
    MissingPolicyReserve,
    DuplicatePolicyReserve,
    UnexpectedReserve,
    PrematureCarry,
    StaleCarry,
    SourceDateMismatch,
    MethodOrEditionMismatch,
    ExecutionPathMismatch,
    NonFiniteReserve,
    DisallowedNegativeReserve,
    BlockBridgeMismatch,
    PortfolioBridgeMismatch,
}

impl ReserveCoverageExceptionKind {
    #[inline]
    pub const fn control_id(self) -> &'static str {
        match self {
            Self::MissingBasis | Self::InvalidInventoryRule => "RSV-01",
            Self::MissingPolicyReserve
            | Self::DuplicatePolicyReserve
            | Self::UnexpectedReserve
            | Self::PrematureCarry
            | Self::StaleCarry
            | Self::SourceDateMismatch
            | Self::MethodOrEditionMismatch
            | Self::ExecutionPathMismatch
            | Self::NonFiniteReserve
            | Self::DisallowedNegativeReserve => "RSV-02",
            Self::BlockBridgeMismatch | Self::PortfolioBridgeMismatch => "RSV-03",
        }
    }

    pub const fn reason(self) -> &'static str {
        match self {
            Self::MissingBasis => "required basis missing from produced reserves",
            Self::InvalidInventoryRule => "invalid expected reserve inventory rule",
            Self::MissingPolicyReserve => "expected reserve missing for policy-basis",
            Self::DuplicatePolicyReserve => "duplicate reserve produced for policy-basis",
            Self::UnexpectedReserve => "unexpected reserve produced for exempt or unlisted unit",
            Self::PrematureCarry => "carried reserve appeared before first scheduled firing",
            Self::StaleCarry => "stale carry reused across due firing or outdated source month",
            Self::SourceDateMismatch => "reserve source date mismatch",
            Self::MethodOrEditionMismatch => "reserve method or valuation edition mismatch",
            Self::ExecutionPathMismatch => "reserve execution path mismatch",
            Self::NonFiniteReserve => "non-finite reserve amount",
            Self::DisallowedNegativeReserve => "negative reserve where negative not permitted",
            Self::BlockBridgeMismatch => "block reserve total != policy sum + overlays",
            Self::PortfolioBridgeMismatch => "portfolio reserve total != sum of block totals",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReserveCoverageException {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub policy_id: String,
    pub basis: String,
    pub kind: ReserveCoverageExceptionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abs_diff: Option<f64>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReserveCoverageScopeSummary {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub basis: String,
    pub expected_count: usize,
    pub produced_count: usize,
    pub policy_sum: f64,
    pub aggregate_adjustments: f64,
    pub aggregate_floors: f64,
    pub diversification_credit: f64,
    pub expected_block_total: f64,
    pub reported_block_total: f64,
    pub abs_bridge_diff: f64,
    pub exception_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReserveCoverageVerificationReport {
    pub numerical_policy_hash: String,
    pub expected_units_checked: usize,
    pub produced_observations_checked: usize,
    pub block_bridges_checked: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub basis_scopes: Vec<ReserveCoverageScopeSummary>,
    pub cohort_bias: CohortBiasSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_differing_event: Option<ReserveCoverageException>,
    pub total_exception_count: usize,
    pub exceptions_truncated: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exception_counts_by_kind: BTreeMap<ReserveCoverageExceptionKind, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<ReserveCoverageException>,
    pub rsv01_passed: bool,
    pub rsv02_passed: bool,
    pub rsv03_passed: bool,
}

impl ReserveCoverageVerificationReport {
    #[inline]
    pub const fn all_passed(&self) -> bool {
        self.rsv01_passed && self.rsv02_passed && self.rsv03_passed
    }
}

/// Independently derive the expected reserve inventory (`RSV-01`) from contract
/// status, valuation date, resolved edition/method, schedule, and product rules.
pub fn derive_expected_reserve_inventory(
    scenario_id: usize,
    block_id: &str,
    month: u32,
    valuation_date: NaiveDate,
    firing_dates_by_month: &BTreeMap<u32, NaiveDate>,
    contracts: &[ReserveContractInput],
    rules: &[ReserveBasisRuleInput],
) -> Result<Vec<ExpectedReserveUnit>, String> {
    let mk = |pid: String, kind, src_m, src_d, ex_reason, rule: &ReserveBasisRuleInput| {
        ExpectedReserveUnit {
            scenario_id,
            block_id: block_id.into(),
            month,
            policy_id: pid,
            basis: rule.basis.clone(),
            expected_kind: kind,
            expected_source_month: src_m,
            expected_source_date: src_d,
            expected_method: rule.method.clone(),
            expected_edition: rule.edition.clone(),
            expected_execution_path: rule.execution_path.clone(),
            exemption_reason: ex_reason,
            allow_zero: rule.allow_zero,
            allow_negative: rule.allow_negative,
        }
    };
    let mut out = Vec::new();
    for rule in rules {
        rule.schedule.validate()?;
        if rule.schedule == ReserveScheduleRule::AggregateOnly {
            out.push(mk(
                "__aggregate__".into(),
                ExpectedReserveKind::AggregateOnly,
                Some(month),
                Some(valuation_date),
                None,
                rule,
            ));
            continue;
        }
        for c in contracts {
            let (kind, src_m, src_d, ex_reason) = if !c.inforce {
                (
                    ExpectedReserveKind::ExplicitExemption,
                    None,
                    None,
                    Some("exited".into()),
                )
            } else if let Some(ref r) = c.exemption_reason {
                (
                    ExpectedReserveKind::ExplicitExemption,
                    None,
                    None,
                    Some(r.clone()),
                )
            } else if rule.schedule.is_firing_month(month, c.policy_month) {
                let k = if rule.is_derived {
                    ExpectedReserveKind::DerivedResult
                } else {
                    ExpectedReserveKind::FreshValuation
                };
                (k, Some(month), Some(valuation_date), None)
            } else if let Some(prior) = rule
                .schedule
                .latest_prior_firing_month(month, c.policy_month)
            {
                let k = if rule.is_derived {
                    ExpectedReserveKind::DerivedResult
                } else {
                    ExpectedReserveKind::ValidCarry
                };
                (
                    k,
                    Some(prior),
                    firing_dates_by_month.get(&prior).copied(),
                    None,
                )
            } else {
                (
                    ExpectedReserveKind::ExplicitExemption,
                    None,
                    None,
                    Some("before_first_firing".into()),
                )
            };
            out.push(mk(c.policy_id.clone(), kind, src_m, src_d, ex_reason, rule));
        }
    }
    Ok(out)
}

type UnitKey<'d> = (usize, &'d str, u32, &'d str, &'d str);
type ScopeKey<'d> = (usize, &'d str, u32, &'d str);
type PortfolioKey<'d> = (usize, u32, &'d str);

/// Canonical worst-record tie-breaker matching batch `(stage, scenario_id, block_id, month, basis)` order.
/// `stage = 0` for block bridges, `stage = 1` for portfolio totals.
#[derive(Debug, Clone, Default)]
struct ReserveWorstRecord {
    max_abs_error: f64,
    has_key: bool,
    stage: u8,
    scenario_id: usize,
    block_id: String,
    month: u32,
    basis: String,
}

impl ReserveWorstRecord {
    #[inline]
    fn observe(&mut self, abs_err: f64, key: (u8, usize, &str, u32, &str)) {
        let replace = !self.has_key
            || abs_err > self.max_abs_error
            || (abs_err == self.max_abs_error
                && key
                    < (
                        self.stage,
                        self.scenario_id,
                        self.block_id.as_str(),
                        self.month,
                        self.basis.as_str(),
                    ));
        if replace {
            self.max_abs_error = abs_err;
            self.has_key = true;
            self.stage = key.0;
            self.scenario_id = key.1;
            copy_str_reuse(&mut self.block_id, key.2);
            self.month = key.3;
            copy_str_reuse(&mut self.basis, key.4);
        }
    }

    fn merge(&mut self, other: Self) {
        if other.has_key {
            self.observe(
                other.max_abs_error,
                (
                    other.stage,
                    other.scenario_id,
                    &other.block_id,
                    other.month,
                    &other.basis,
                ),
            );
        }
    }

    fn format_id(&self) -> Option<String> {
        self.has_key.then(|| {
            format!(
                "{}:{}:{}:{}",
                self.scenario_id, self.block_id, self.month, self.basis
            )
        })
    }
}

struct Ctx<'r, 'd> {
    stat_rule: &'r DeterministicRule,
    gaap_rule: &'r DeterministicRule,
    exceptions: Vec<ReserveCoverageException>,
    scopes: BTreeMap<ScopeKey<'d>, ReserveCoverageScopeSummary>,
    bias: CohortBiasAccumulator,
    worst: ReserveWorstRecord,
}

impl<'r, 'd> Ctx<'r, 'd> {
    fn rule_for(&self, basis: &str) -> &'r DeterministicRule {
        if basis == "gaap" {
            self.gaap_rule
        } else {
            self.stat_rule
        }
    }

    fn scope_mut(
        &mut self,
        sid: usize,
        bid: &'d str,
        m: u32,
        basis: &'d str,
    ) -> &mut ReserveCoverageScopeSummary {
        self.scopes
            .entry((sid, bid, m, basis))
            .or_insert_with(|| ReserveCoverageScopeSummary {
                scenario_id: sid,
                block_id: bid.into(),
                month: m,
                basis: basis.into(),
                ..Default::default()
            })
    }

    fn flag(
        &mut self,
        s: (usize, &'d str, u32, &str, &'d str),
        k: ReserveCoverageExceptionKind,
        vals: (Option<f64>, Option<f64>),
        reason: impl Into<String>,
    ) {
        self.scope_mut(s.0, s.1, s.2, s.4).exception_count += 1;
        self.exceptions.push(ReserveCoverageException {
            scenario_id: s.0,
            block_id: s.1.into(),
            month: s.2,
            policy_id: s.3.into(),
            basis: s.4.into(),
            kind: k,
            expected: vals.0,
            actual: vals.1,
            abs_diff: vals.0.zip(vals.1).map(|(e, a)| (a - e).abs()),
            reason: reason.into(),
        });
    }

    fn obs_flag(
        &mut self,
        o: &'d ProducedReserveObservation,
        k: ReserveCoverageExceptionKind,
        vals: (Option<f64>, Option<f64>),
        reason: impl Into<String>,
    ) {
        self.flag(
            (o.scenario_id, &o.block_id, o.month, &o.policy_id, &o.basis),
            k,
            vals,
            reason,
        );
    }

    fn flag_unexpected(
        &mut self,
        list: &[&'d ProducedReserveObservation],
        reason_opt: Option<&str>,
    ) {
        for o in list {
            flag_unexpected_obs(
                o.month,
                ProducedReserveRef::from(*o),
                reason_opt,
                |k, vals, msg| self.obs_flag(o, k, vals, msg),
            );
        }
    }

    fn check_bridge(
        &mut self,
        s: (usize, &'d str, u32, &str, &'d str),
        stage: u8,
        exp: f64,
        rep: f64,
        mismatch: ReserveCoverageExceptionKind,
    ) -> f64 {
        let rule = self.rule_for(s.4);
        match compare_deterministic_value(rule, exp, rep) {
            DeterministicPointOutcome::Passed { abs_diff, .. } => {
                self.bias.push(exp, rep, true, String::new);
                self.worst.observe(abs_diff, (stage, s.0, s.1, s.2, s.4));
                abs_diff
            }
            DeterministicPointOutcome::FailedTolerance { abs_diff, .. } => {
                self.bias.push(exp, rep, false, String::new);
                self.worst.observe(abs_diff, (stage, s.0, s.1, s.2, s.4));
                self.flag(
                    s,
                    mismatch,
                    (Some(exp), Some(rep)),
                    format!("{} {rep} != expected {exp:.6}", s.3),
                );
                abs_diff
            }
            DeterministicPointOutcome::FailedNonFinite { reason } => {
                self.flag(
                    s,
                    ReserveCoverageExceptionKind::NonFiniteReserve,
                    (Some(exp), Some(rep)),
                    reason,
                );
                f64::NAN
            }
        }
    }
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

fn exc_key(
    e: &ReserveCoverageException,
) -> (usize, u32, &str, &str, &str, ReserveCoverageExceptionKind) {
    (
        e.scenario_id,
        e.month,
        e.block_id.as_str(),
        e.basis.as_str(),
        e.policy_id.as_str(),
        e.kind,
    )
}

fn flag_unexpected_obs(
    month: u32,
    obs: ProducedReserveRef<'_>,
    reason_opt: Option<&str>,
    mut on_flag: impl FnMut(ReserveCoverageExceptionKind, (Option<f64>, Option<f64>), String),
) {
    use ReserveCoverageExceptionKind as K;
    let premature_slot = reason_opt == Some("before_first_firing");
    if !obs.amount.is_finite() {
        on_flag(
            K::NonFiniteReserve,
            (None, Some(obs.amount)),
            K::NonFiniteReserve.reason().to_string(),
        );
    }
    let is_carry = matches!(
        obs.produced_kind,
        ProducedReserveKind::Carried | ProducedReserveKind::CarriedFlat
    );
    let k = if is_carry && (premature_slot || obs.source_month.is_none_or(|sm| sm >= month)) {
        K::PrematureCarry
    } else {
        K::UnexpectedReserve
    };
    let msg = reason_opt.map_or_else(
        || k.reason().to_string(),
        |r| format!("{} ({r})", k.reason()),
    );
    on_flag(k, (Some(0.0), Some(obs.amount)), msg);
}

/// Validate one `(expected, produced)` observation pair using borrowed views.
/// Returns `Some(obs.amount)` when the amount should contribute to the policy sum
/// (finite and not `AggregateOnly`). Allocates zero `String`s on the clean path.
fn validate_observation_ref(
    month: u32,
    exp: ExpectedReserveRef<'_>,
    obs: ProducedReserveRef<'_>,
    mut on_flag: impl FnMut(ReserveCoverageExceptionKind, (Option<f64>, Option<f64>), String),
) -> Option<f64> {
    use ProducedReserveKind as PK;
    use ReserveCoverageExceptionKind as K;

    if !obs.amount.is_finite() {
        on_flag(
            K::NonFiniteReserve,
            (None, Some(obs.amount)),
            K::NonFiniteReserve.reason().to_string(),
        );
        return None;
    }
    if obs.amount < 0.0 && !exp.allow_negative {
        on_flag(
            K::DisallowedNegativeReserve,
            (Some(0.0), Some(obs.amount)),
            format!("negative reserve {} disallowed", obs.amount),
        );
    }
    if obs.amount == 0.0 && !exp.allow_zero {
        on_flag(
            K::MissingPolicyReserve,
            (None, Some(0.0)),
            "zero reserve disallowed by rule".to_string(),
        );
    }

    match exp.expected_kind {
        ExpectedReserveKind::ValidCarry => {
            if !matches!(obs.produced_kind, PK::Carried | PK::CarriedFlat) {
                on_flag(
                    K::MethodOrEditionMismatch,
                    (None, None),
                    "expected carried reserve on non-firing month".to_string(),
                );
            } else {
                match (exp.expected_source_month, obs.source_month) {
                    (Some(es), Some(asrc)) if asrc > month || asrc > es => on_flag(
                        K::PrematureCarry,
                        (Some(es as f64), Some(asrc as f64)),
                        format!("carry source_month {asrc} != {es}"),
                    ),
                    (Some(es), Some(asrc)) if asrc < es => on_flag(
                        K::StaleCarry,
                        (Some(es as f64), Some(asrc as f64)),
                        format!("stale carry source_month {asrc} < expected {es}"),
                    ),
                    (Some(es), None) => on_flag(
                        K::PrematureCarry,
                        (Some(es as f64), None),
                        "carried reserve missing source_month".to_string(),
                    ),
                    _ => {}
                }
            }
        }
        ExpectedReserveKind::FreshValuation => {
            if matches!(obs.produced_kind, PK::Carried | PK::CarriedFlat) {
                on_flag(
                    K::StaleCarry,
                    (Some(month as f64), obs.source_month.map(f64::from)),
                    format!("due firing at month {month} reused carried reserve"),
                );
            } else if exp.expected_source_month.is_some()
                && obs.source_month.is_some()
                && obs.source_month != exp.expected_source_month
            {
                on_flag(
                    K::SourceDateMismatch,
                    (
                        exp.expected_source_month.map(f64::from),
                        obs.source_month.map(f64::from),
                    ),
                    "fresh valuation source_month mismatch".to_string(),
                );
            }
        }
        ExpectedReserveKind::DerivedResult
        | ExpectedReserveKind::AggregateOnly
        | ExpectedReserveKind::ExplicitExemption => {}
    }

    if let Some(exp_d) = exp.expected_source_date
        && obs.source_date != Some(exp_d)
    {
        on_flag(
            K::SourceDateMismatch,
            (None, None),
            format!("source_date {:?} != expected {exp_d}", obs.source_date),
        );
    }
    if (!exp.expected_method.is_empty() && obs.method != exp.expected_method)
        || (!exp.expected_edition.is_empty() && obs.edition != exp.expected_edition)
    {
        on_flag(
            K::MethodOrEditionMismatch,
            (None, None),
            format!(
                "method/edition ({}/{}) != ({}/{})",
                obs.method, obs.edition, exp.expected_method, exp.expected_edition
            ),
        );
    }
    if !exp.expected_execution_path.is_empty() && obs.execution_path != exp.expected_execution_path
    {
        on_flag(
            K::ExecutionPathMismatch,
            (None, None),
            format!(
                "execution_path {} != {}",
                obs.execution_path, exp.expected_execution_path
            ),
        );
    }

    if obs.produced_kind != PK::AggregateOnly {
        Some(obs.amount)
    } else {
        None
    }
}

/// Reconcile independent expected reserve inventories, per-policy produced
/// observations, carry provenance, and policy-block-portfolio bridges (`RSV-01..03`).
pub fn reconcile_reserve_coverage(
    expected: &[ExpectedReserveUnit],
    produced: &[ProducedReserveObservation],
    block_bridges: &[ReportedBlockReserveBridge],
    portfolio_totals: &[ReportedPortfolioReserveTotal],
    numerical_policy: &NumericalPolicy,
) -> Result<ReserveCoverageVerificationReport, String> {
    reconcile_reserve_coverage_impl(
        expected,
        produced,
        block_bridges,
        portfolio_totals,
        numerical_policy,
    )
}

fn run_phase_a<'d>(
    ctx: &mut Ctx<'_, 'd>,
    expected: &'d [ExpectedReserveUnit],
    produced: &'d [ProducedReserveObservation],
    block_bridges: &'d [ReportedBlockReserveBridge],
    portfolio_expected: &mut BTreeMap<PortfolioKey<'d>, f64>,
) {
    use ReserveCoverageExceptionKind as K;

    let mut exp_map: BTreeMap<UnitKey<'d>, &'d ExpectedReserveUnit> = BTreeMap::new();
    let mut required_scopes: BTreeSet<ScopeKey<'d>> = BTreeSet::new();
    for e in expected {
        let sk = (
            e.scenario_id,
            e.block_id.as_str(),
            e.month,
            e.basis.as_str(),
        );
        let sc = ctx.scope_mut(e.scenario_id, &e.block_id, e.month, &e.basis);
        if e.expected_kind != ExpectedReserveKind::ExplicitExemption {
            sc.expected_count += 1;
            required_scopes.insert(sk);
        }
        if e.expected_kind == ExpectedReserveKind::ValidCarry && e.expected_source_month.is_none() {
            ctx.flag(
                (e.scenario_id, &e.block_id, e.month, &e.policy_id, &e.basis),
                K::InvalidInventoryRule,
                (None, None),
                "ValidCarry expected unit missing expected_source_month",
            );
        }
        let uk = (
            e.scenario_id,
            e.block_id.as_str(),
            e.month,
            e.policy_id.as_str(),
            e.basis.as_str(),
        );
        if exp_map.insert(uk, e).is_some() {
            ctx.flag(
                (e.scenario_id, &e.block_id, e.month, &e.policy_id, &e.basis),
                K::InvalidInventoryRule,
                (Some(1.0), Some(2.0)),
                "duplicate unit in expected reserve inventory",
            );
        }
    }

    let mut prod_map: BTreeMap<UnitKey<'d>, Vec<&'d ProducedReserveObservation>> = BTreeMap::new();
    let mut prod_count_by_scope: BTreeMap<ScopeKey<'d>, usize> = BTreeMap::new();
    for p in produced {
        let sk = (
            p.scenario_id,
            p.block_id.as_str(),
            p.month,
            p.basis.as_str(),
        );
        ctx.scope_mut(p.scenario_id, &p.block_id, p.month, &p.basis);
        *prod_count_by_scope.entry(sk).or_insert(0) += 1;
        prod_map
            .entry((
                p.scenario_id,
                p.block_id.as_str(),
                p.month,
                p.policy_id.as_str(),
                p.basis.as_str(),
            ))
            .or_default()
            .push(p);
    }

    let mut policy_sum: BTreeMap<ScopeKey<'d>, f64> = BTreeMap::new();
    let mut exp_it = exp_map.iter().peekable();
    let mut prod_it = prod_map.iter().peekable();
    while exp_it.peek().is_some() || prod_it.peek().is_some() {
        let ord = match (exp_it.peek(), prod_it.peek()) {
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some((ek, _)), Some((pk, _))) => ek.cmp(pk),
            (None, None) => break,
        };
        let (key, exp_opt, prod_opt) = match ord {
            std::cmp::Ordering::Less => {
                let Some((k, e)) = exp_it.next() else { break };
                (*k, Some(*e), None)
            }
            std::cmp::Ordering::Greater => {
                let Some((k, list)) = prod_it.next() else {
                    break;
                };
                (*k, None, Some(list))
            }
            std::cmp::Ordering::Equal => {
                let (Some((k, e)), Some((_, list))) = (exp_it.next(), prod_it.next()) else {
                    break;
                };
                (*k, Some(*e), Some(list))
            }
        };
        match (exp_opt, prod_opt) {
            (Some(e), None) if e.expected_kind != ExpectedReserveKind::ExplicitExemption => {
                ctx.flag(
                    (key.0, key.1, key.2, key.3, key.4),
                    K::MissingPolicyReserve,
                    (Some(1.0), Some(0.0)),
                    K::MissingPolicyReserve.reason(),
                );
            }
            (None, Some(list)) => ctx.flag_unexpected(list, None),
            (Some(e), Some(list)) if e.expected_kind == ExpectedReserveKind::ExplicitExemption => {
                ctx.flag_unexpected(
                    list,
                    Some(e.exemption_reason.as_deref().unwrap_or("exempt")),
                );
            }
            (Some(e), Some(list)) => {
                if list.len() > 1 {
                    ctx.flag(
                        (key.0, key.1, key.2, key.3, key.4),
                        K::DuplicatePolicyReserve,
                        (Some(1.0), Some(list.len() as f64)),
                        format!("{} duplicate observations for `{}`", list.len(), key.3),
                    );
                }
                for o in list {
                    if let Some(amt) = validate_observation_ref(
                        e.month,
                        ExpectedReserveRef::from(e),
                        ProducedReserveRef::from(*o),
                        |k, vals, reason| ctx.obs_flag(o, k, vals, reason),
                    ) {
                        *policy_sum
                            .entry((
                                o.scenario_id,
                                o.block_id.as_str(),
                                o.month,
                                o.basis.as_str(),
                            ))
                            .or_insert(0.0) += amt;
                    }
                }
            }
            _ => {}
        }
    }

    finish_block_month(
        ctx,
        &required_scopes,
        &prod_count_by_scope,
        &policy_sum,
        block_bridges,
        portfolio_expected,
    );
}

fn finish_block_month<'d>(
    ctx: &mut Ctx<'_, 'd>,
    required_scopes: &BTreeSet<ScopeKey<'d>>,
    prod_count_by_scope: &BTreeMap<ScopeKey<'d>, usize>,
    policy_sum: &BTreeMap<ScopeKey<'d>, f64>,
    block_bridges: &'d [ReportedBlockReserveBridge],
    portfolio_expected: &mut BTreeMap<PortfolioKey<'d>, f64>,
) {
    use ReserveCoverageExceptionKind as K;

    for &sk in required_scopes {
        if prod_count_by_scope.get(&sk).copied().unwrap_or(0) == 0 {
            ctx.flag(
                (sk.0, sk.1, sk.2, "__basis__", sk.3),
                K::MissingBasis,
                (None, Some(0.0)),
                format!("basis `{}` missing from produced reserves", sk.3),
            );
        }
    }

    for (sk, sc) in &mut ctx.scopes {
        sc.produced_count = prod_count_by_scope.get(sk).copied().unwrap_or(0);
        sc.policy_sum = policy_sum.get(sk).copied().unwrap_or(0.0);
    }

    let mut ordered_bridges: Vec<&'d ReportedBlockReserveBridge> = block_bridges.iter().collect();
    ordered_bridges.sort_by(|a, b| {
        (
            a.scenario_id,
            a.block_id.as_str(),
            a.month,
            a.basis.as_str(),
        )
            .cmp(&(
                b.scenario_id,
                b.block_id.as_str(),
                b.month,
                b.basis.as_str(),
            ))
    });

    for b in ordered_bridges {
        let sk = (
            b.scenario_id,
            b.block_id.as_str(),
            b.month,
            b.basis.as_str(),
        );
        let p_sum = policy_sum.get(&sk).copied().unwrap_or(0.0);
        let (mut adj_sum, mut floor_sum, mut div_sum) = (
            ExactF64Sum::default(),
            ExactF64Sum::default(),
            ExactF64Sum::default(),
        );
        let mut bad_overlay = false;
        for ov in &b.overlays {
            if !ov.amount.is_finite() {
                ctx.flag(
                    (b.scenario_id, &b.block_id, b.month, "__bridge__", &b.basis),
                    K::NonFiniteReserve,
                    (None, Some(ov.amount)),
                    format!("non-finite overlay `{}`", ov.item_id),
                );
                bad_overlay = true;
            } else {
                match ov.kind {
                    AggregateOverlayKind::Adjustment => adj_sum.add(ov.amount),
                    AggregateOverlayKind::Floor => floor_sum.add(ov.amount),
                    AggregateOverlayKind::Diversification => div_sum.add(ov.amount),
                }
            }
        }
        let (adj, floor, div) = (adj_sum.to_f64(), floor_sum.to_f64(), div_sum.to_f64());
        let exp_tot = p_sum + adj + floor + div;
        let rep = b.reported_block_total;
        let diff = if !rep.is_finite() || bad_overlay {
            ctx.flag(
                (b.scenario_id, &b.block_id, b.month, "__bridge__", &b.basis),
                K::BlockBridgeMismatch,
                (Some(exp_tot), Some(rep)),
                "non-finite block reserve bridge",
            );
            f64::NAN
        } else {
            ctx.check_bridge(
                (b.scenario_id, &b.block_id, b.month, "__bridge__", &b.basis),
                0,
                exp_tot,
                rep,
                K::BlockBridgeMismatch,
            )
        };
        if rep.is_finite() {
            *portfolio_expected
                .entry((b.scenario_id, b.month, b.basis.as_str()))
                .or_insert(0.0) += rep;
        }
        let sc = ctx.scope_mut(b.scenario_id, &b.block_id, b.month, &b.basis);
        sc.policy_sum = p_sum;
        sc.aggregate_adjustments = adj;
        sc.aggregate_floors = floor;
        sc.diversification_credit = div;
        sc.expected_block_total = exp_tot;
        sc.reported_block_total = rep;
        sc.abs_bridge_diff = diff;
    }
}

/// Borrowed per-block-month basis slot table for streaming `RSV-01..03` evaluation.
#[derive(Debug, Clone)]
pub struct ReserveCoverageBasisTable<'a>(Vec<&'a str>);

impl<'a> ReserveCoverageBasisTable<'a> {
    pub fn new(bases: Vec<&'a str>) -> Self {
        Self(bases)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub fn get(&self, slot: usize) -> Option<&'a str> {
        self.0.get(slot).copied()
    }

    #[inline]
    pub fn as_slice(&self) -> &[&'a str] {
        &self.0
    }
}

/// Reusable per-chunk scratch buffers so `evaluate_policy` allocates zero heap
/// memory per policy on the steady-state inline path.
#[derive(Debug, Default)]
pub struct ReserveCoveragePolicyScratch {
    exp_idx_by_slot: Vec<Option<usize>>,
    prod_indices_by_slot: Vec<Vec<usize>>,
    touched: Vec<bool>,
    touched_slots: Vec<usize>,
}

impl ReserveCoveragePolicyScratch {
    pub fn with_slots(num_slots: usize) -> Self {
        Self {
            exp_idx_by_slot: vec![None; num_slots],
            prod_indices_by_slot: vec![Vec::new(); num_slots],
            touched: vec![false; num_slots],
            touched_slots: Vec::new(),
        }
    }

    fn ensure_slots(&mut self, num_slots: usize) {
        if self.exp_idx_by_slot.len() < num_slots {
            self.exp_idx_by_slot.resize(num_slots, None);
            self.prod_indices_by_slot.resize_with(num_slots, Vec::new);
            self.touched.resize(num_slots, false);
        }
    }
}

/// Per-chunk partial summary produced by parallel streaming `RSV-01..03` evaluation.
#[derive(Debug, Clone, Default)]
pub struct ReserveCoverageChunkPartial {
    scope: Option<(usize, String, u32, Vec<String>)>,
    seen: Vec<bool>,
    required: Vec<bool>,
    expected_count: Vec<usize>,
    produced_count: Vec<usize>,
    exception_count: Vec<usize>,
    sum_contrib_count: Vec<usize>,
    sum_recorded_count: Vec<usize>,
    exceptions: Vec<ReserveCoverageException>,
    expected_units_checked: usize,
    produced_observations_checked: usize,
    /// Rare overflow entries `(policy_idx, slot, amount)` when a single
    /// `(policy_idx, slot)` emits more than one finite non-`AggregateOnly`
    /// observation. Empty on every clean run.
    pub duplicate_amounts: Vec<(usize, usize, f64)>,
}

impl ReserveCoverageChunkPartial {
    pub fn new(num_slots: usize) -> Self {
        Self {
            scope: None,
            seen: vec![false; num_slots],
            required: vec![false; num_slots],
            expected_count: vec![0; num_slots],
            produced_count: vec![0; num_slots],
            exception_count: vec![0; num_slots],
            sum_contrib_count: vec![0; num_slots],
            sum_recorded_count: vec![0; num_slots],
            exceptions: Vec::new(),
            expected_units_checked: 0,
            produced_observations_checked: 0,
            duplicate_amounts: Vec::new(),
        }
    }

    #[inline]
    pub fn scope_touched(&self, slot: usize) -> bool {
        self.required.get(slot).copied().unwrap_or(false)
            || self.produced_count.get(slot).copied().unwrap_or(0) > 0
    }

    fn push_exc(
        &mut self,
        meta: (usize, &str, u32, &str),
        slot: usize,
        basis: &str,
        kind: ReserveCoverageExceptionKind,
        vals: (Option<f64>, Option<f64>),
        reason: String,
    ) {
        self.exception_count[slot] += 1;
        self.exceptions.push(ReserveCoverageException {
            scenario_id: meta.0,
            block_id: meta.1.to_string(),
            month: meta.2,
            policy_id: meta.3.to_string(),
            basis: basis.to_string(),
            kind,
            expected: vals.0,
            actual: vals.1,
            abs_diff: vals.0.zip(vals.1).map(|(e, a)| (a - e).abs()),
            reason,
        });
    }

    #[expect(clippy::too_many_arguments)]
    pub fn evaluate_policy(
        &mut self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        policy_id: &str,
        policy_idx: Option<usize>,
        table: &ReserveCoverageBasisTable<'_>,
        expected: &[(usize, ExpectedReserveRef<'_>)],
        produced: &[(usize, ProducedReserveRef<'_>)],
        mut policy_slot_amounts: Option<&mut [f64]>,
        scratch: &mut ReserveCoveragePolicyScratch,
    ) -> Result<(), String> {
        use ReserveCoverageExceptionKind as K;
        match &self.scope {
            Some((s, bid, m, bases))
                if (*s, bid.as_str(), *m) != (scenario_id, block_id, month)
                    || !bases.iter().map(String::as_str).eq(table.0.iter().copied()) =>
            {
                return Err(format!(
                    "evaluate_policy: scope/basis mismatch ({scenario_id}, {block_id}, {month}) != ({s}, {bid}, {m})"
                ));
            }
            None => {
                self.scope = Some((
                    scenario_id,
                    block_id.to_string(),
                    month,
                    table.0.iter().map(|&b| b.to_string()).collect(),
                ));
            }
            Some(_) => {}
        }
        let meta = (scenario_id, block_id, month, policy_id);
        let n = table.len();
        if self.seen.len() < n {
            self.seen.resize(n, false);
            self.required.resize(n, false);
            self.expected_count.resize(n, 0);
            self.produced_count.resize(n, 0);
            self.exception_count.resize(n, 0);
            self.sum_contrib_count.resize(n, 0);
            self.sum_recorded_count.resize(n, 0);
        }
        scratch.ensure_slots(n);
        scratch.touched_slots.clear();
        for (idx, &(slot, exp)) in expected.iter().enumerate() {
            let basis = table.0[slot];
            self.expected_units_checked += 1;
            self.seen[slot] = true;
            if !scratch.touched[slot] {
                scratch.touched[slot] = true;
                scratch.touched_slots.push(slot);
            }
            if exp.expected_kind != ExpectedReserveKind::ExplicitExemption {
                self.expected_count[slot] += 1;
                self.required[slot] = true;
            }
            if exp.expected_kind == ExpectedReserveKind::ValidCarry
                && exp.expected_source_month.is_none()
            {
                self.push_exc(
                    meta,
                    slot,
                    basis,
                    K::InvalidInventoryRule,
                    (None, None),
                    "ValidCarry expected unit missing expected_source_month".into(),
                );
            }
            if scratch.exp_idx_by_slot[slot].replace(idx).is_some() {
                self.push_exc(
                    meta,
                    slot,
                    basis,
                    K::InvalidInventoryRule,
                    (Some(1.0), Some(2.0)),
                    "duplicate unit in expected reserve inventory".into(),
                );
            }
        }
        for (idx, &(slot, _)) in produced.iter().enumerate() {
            self.produced_observations_checked += 1;
            self.seen[slot] = true;
            self.produced_count[slot] += 1;
            if !scratch.touched[slot] {
                scratch.touched[slot] = true;
                scratch.touched_slots.push(slot);
            }
            scratch.prod_indices_by_slot[slot].push(idx);
        }
        for i in 0..scratch.touched_slots.len() {
            let slot = scratch.touched_slots[i];
            let basis = table.0[slot];
            let prod_len = scratch.prod_indices_by_slot[slot].len();
            match (scratch.exp_idx_by_slot[slot], prod_len) {
                (Some(ei), 0)
                    if expected[ei].1.expected_kind != ExpectedReserveKind::ExplicitExemption =>
                {
                    self.push_exc(
                        meta,
                        slot,
                        basis,
                        K::MissingPolicyReserve,
                        (Some(1.0), Some(0.0)),
                        K::MissingPolicyReserve.reason().into(),
                    );
                }
                (Some(_), 0) => {}
                (None, _) => {
                    for j in 0..prod_len {
                        let obs = produced[scratch.prod_indices_by_slot[slot][j]].1;
                        flag_unexpected_obs(month, obs, None, |k, v, r| {
                            self.push_exc(meta, slot, basis, k, v, r)
                        });
                    }
                }
                (Some(ei), _)
                    if expected[ei].1.expected_kind == ExpectedReserveKind::ExplicitExemption =>
                {
                    let r_opt = Some(expected[ei].1.exemption_reason.unwrap_or("exempt"));
                    for j in 0..prod_len {
                        let obs = produced[scratch.prod_indices_by_slot[slot][j]].1;
                        flag_unexpected_obs(month, obs, r_opt, |k, v, r| {
                            self.push_exc(meta, slot, basis, k, v, r)
                        });
                    }
                }
                (Some(ei), _) => {
                    let exp = expected[ei].1;
                    if prod_len > 1 {
                        self.push_exc(
                            meta,
                            slot,
                            basis,
                            K::DuplicatePolicyReserve,
                            (Some(1.0), Some(prod_len as f64)),
                            format!("{prod_len} duplicate observations for `{policy_id}`"),
                        );
                    }
                    let mut wrote = false;
                    for j in 0..prod_len {
                        let obs = produced[scratch.prod_indices_by_slot[slot][j]].1;
                        if let Some(amt) = validate_observation_ref(month, exp, obs, |k, v, r| {
                            self.push_exc(meta, slot, basis, k, v, r)
                        }) {
                            self.sum_contrib_count[slot] += 1;
                            if let Some(row) = policy_slot_amounts.as_deref_mut()
                                && slot < row.len()
                            {
                                if !wrote {
                                    row[slot] = amt;
                                    wrote = true;
                                    self.sum_recorded_count[slot] += 1;
                                } else if let Some(pidx) = policy_idx {
                                    self.duplicate_amounts.push((pidx, slot, amt));
                                    self.sum_recorded_count[slot] += 1;
                                }
                            }
                        }
                    }
                }
            }
            scratch.exp_idx_by_slot[slot] = None;
            scratch.prod_indices_by_slot[slot].clear();
            scratch.touched[slot] = false;
        }
        scratch.touched_slots.clear();
        Ok(())
    }
}

fn check_portfolio_totals<'d>(
    ctx: &mut Ctx<'_, 'd>,
    portfolio_totals: &'d [ReportedPortfolioReserveTotal],
    lookup: impl Fn(usize, u32, &str) -> f64,
) {
    let mut ordered_totals: Vec<&'d ReportedPortfolioReserveTotal> =
        portfolio_totals.iter().collect();
    ordered_totals.sort_by(|a, b| {
        (a.scenario_id, a.month, a.basis.as_str()).cmp(&(b.scenario_id, b.month, b.basis.as_str()))
    });
    for pt in ordered_totals {
        let exp_p = lookup(pt.scenario_id, pt.month, pt.basis.as_str());
        ctx.check_bridge(
            (
                pt.scenario_id,
                "__portfolio__",
                pt.month,
                "__portfolio__",
                pt.basis.as_str(),
            ),
            1,
            exp_p,
            pt.reported_portfolio_total,
            ReserveCoverageExceptionKind::PortfolioBridgeMismatch,
        );
    }
}

/// Bounded streaming inline `RSV-01..03` accumulator (`#782a`, 256-record preview).
/// `finish` requires independently supplied `portfolio_totals`.
#[derive(Debug, Clone, Default)]
pub struct ReserveCoverageInlineAccumulator {
    expected_units_checked: usize,
    produced_observations_checked: usize,
    block_bridges_checked: usize,
    scopes: BTreeMap<(usize, String, u32, String), ReserveCoverageScopeSummary>,
    portfolio_expected: BTreeMap<(usize, u32, String), ExactF64Sum>,
    bias: CohortBiasAccumulator,
    worst: ReserveWorstRecord,
    exceptions: Vec<ReserveCoverageException>,
    first_differing_event: Option<ReserveCoverageException>,
    total_exception_count: usize,
    exceptions_truncated: bool,
    exception_counts_by_kind: BTreeMap<ReserveCoverageExceptionKind, usize>,
    rsv01_failed: bool,
    rsv02_failed: bool,
    rsv03_failed: bool,
}

impl ReserveCoverageInlineAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    fn merge_scopes(&mut self, scopes: BTreeMap<ScopeKey<'_>, ReserveCoverageScopeSummary>) {
        for ((sid, bid, m, basis), sc) in scopes {
            self.scopes
                .insert((sid, bid.to_string(), m, basis.to_string()), sc);
        }
    }

    fn trim_exceptions(&mut self) {
        if self.exceptions.len() > 2 * MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS {
            self.exceptions.sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
            self.exceptions
                .truncate(MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS);
            self.exceptions_truncated = true;
        }
    }

    fn ingest_exceptions(&mut self, new_excs: Vec<ReserveCoverageException>) {
        if new_excs.is_empty() {
            return;
        }
        for exc in &new_excs {
            self.total_exception_count += 1;
            *self.exception_counts_by_kind.entry(exc.kind).or_insert(0) += 1;
            match exc.kind.control_id() {
                "RSV-01" => self.rsv01_failed = true,
                "RSV-02" => self.rsv02_failed = true,
                _ => self.rsv03_failed = true,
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

    /// Fold pre-evaluated streaming chunk partials (including any `__aggregate__`
    /// adjustment partial) and exact batch-order `policy_sums_by_slot` into this
    /// accumulator without allocating `exp_map`/`prod_map` or calling `run_phase_a`.
    #[expect(clippy::too_many_arguments)]
    pub fn absorb_streamed_block_month(
        &mut self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        table: &ReserveCoverageBasisTable<'_>,
        partials: impl IntoIterator<Item = ReserveCoverageChunkPartial>,
        policy_sums_by_slot: &[(f64, usize)],
        block_bridges: &[ReportedBlockReserveBridge],
        numerical_policy: &NumericalPolicy,
    ) -> Result<(), String> {
        let (stat_rule, _) = get_rule(numerical_policy, RESERVE_COVERAGE_STAT_METRIC_ID)?;
        let (gaap_rule, _) = get_rule(numerical_policy, RESERVE_COVERAGE_GAAP_METRIC_ID)?;
        let num_slots = table.len();
        if table
            .0
            .iter()
            .enumerate()
            .any(|(i, b)| table.0[..i].contains(b))
        {
            return Err("absorb_streamed_block_month: duplicate basis name in table".into());
        }
        if policy_sums_by_slot.len() != num_slots {
            return Err(format!(
                "absorb_streamed_block_month: policy_sums_by_slot length {} != basis table length {num_slots}",
                policy_sums_by_slot.len(),
            ));
        }
        for b in block_bridges {
            if (b.scenario_id, b.block_id.as_str(), b.month) != (scenario_id, block_id, month) {
                return Err(format!(
                    "absorb_streamed_block_month: bridge scope ({}, {}, {}) != ({scenario_id}, {block_id}, {month})",
                    b.scenario_id, b.block_id, b.month,
                ));
            }
        }
        let mut seen = vec![false; num_slots];
        let mut required = vec![false; num_slots];
        let mut expected_count = vec![0usize; num_slots];
        let mut produced_count = vec![0usize; num_slots];
        let mut exception_count = vec![0usize; num_slots];
        let mut sum_contrib = vec![0usize; num_slots];
        let mut sum_recorded = vec![0usize; num_slots];
        let mut exceptions = Vec::new();
        let mut exp_checked = 0usize;
        let mut prod_checked = 0usize;

        for p in partials {
            if let Some((s, ref bid, m, ref bases)) = p.scope
                && ((s, bid.as_str(), m) != (scenario_id, block_id, month)
                    || !bases.iter().map(String::as_str).eq(table.0.iter().copied()))
            {
                return Err(format!(
                    "absorb_streamed_block_month: partial scope/basis mismatch ({s}, {bid}, {m}) != ({scenario_id}, {block_id}, {month})"
                ));
            }
            if p.seen.len() != num_slots
                || p.required.len() != num_slots
                || p.expected_count.len() != num_slots
                || p.produced_count.len() != num_slots
                || p.exception_count.len() != num_slots
                || p.sum_contrib_count.len() != num_slots
                || p.sum_recorded_count.len() != num_slots
            {
                return Err(format!(
                    "absorb_streamed_block_month: chunk partial slot length {} != basis table length {num_slots}",
                    p.seen.len(),
                ));
            }
            exp_checked += p.expected_units_checked;
            prod_checked += p.produced_observations_checked;
            for slot in 0..num_slots {
                seen[slot] |= p.seen[slot];
                required[slot] |= p.required[slot];
                expected_count[slot] += p.expected_count[slot];
                produced_count[slot] += p.produced_count[slot];
                exception_count[slot] += p.exception_count[slot];
                sum_contrib[slot] += p.sum_contrib_count[slot];
                sum_recorded[slot] += p.sum_recorded_count[slot];
            }
            if !p.exceptions.is_empty() {
                exceptions.extend(p.exceptions);
            }
        }
        for slot in 0..num_slots {
            let (ps, p_cnt) = policy_sums_by_slot[slot];
            if ps.is_nan()
                || sum_recorded[slot] != sum_contrib[slot]
                || p_cnt != sum_contrib[slot]
                || (sum_contrib[slot] == 0 && ps.to_bits() != 0)
            {
                return Err(format!(
                    "absorb_streamed_block_month: invalid policy sum at slot {slot} (`{}`): sum={ps}, supplied_count={p_cnt}, contrib={}, recorded={}",
                    table.0[slot], sum_contrib[slot], sum_recorded[slot],
                ));
            }
        }

        let mut ctx = Ctx {
            stat_rule,
            gaap_rule,
            exceptions,
            scopes: BTreeMap::new(),
            bias: CohortBiasAccumulator::new(false),
            worst: ReserveWorstRecord::default(),
        };
        let mut required_scopes: BTreeSet<ScopeKey<'_>> = BTreeSet::new();
        let mut prod_count_by_scope: BTreeMap<ScopeKey<'_>, usize> = BTreeMap::new();
        let mut policy_sum: BTreeMap<ScopeKey<'_>, f64> = BTreeMap::new();

        for (slot, &basis) in table.0.iter().enumerate() {
            if !seen[slot] {
                continue;
            }
            let sk = (scenario_id, block_id, month, basis);
            let sc = ctx.scope_mut(scenario_id, block_id, month, basis);
            sc.expected_count = expected_count[slot];
            sc.exception_count = exception_count[slot];
            if required[slot] {
                required_scopes.insert(sk);
            }
            if produced_count[slot] > 0 {
                prod_count_by_scope.insert(sk, produced_count[slot]);
            }
            let ps = policy_sums_by_slot[slot].0;
            if ps != 0.0 || produced_count[slot] > 0 {
                policy_sum.insert(sk, ps);
            }
        }

        let mut port_exp = BTreeMap::new();
        finish_block_month(
            &mut ctx,
            &required_scopes,
            &prod_count_by_scope,
            &policy_sum,
            block_bridges,
            &mut port_exp,
        );

        self.expected_units_checked += exp_checked;
        self.produced_observations_checked += prod_checked;
        self.block_bridges_checked += block_bridges.len();
        self.merge_scopes(ctx.scopes);
        for ((sid, m, basis), val) in port_exp {
            self.portfolio_expected
                .entry((sid, m, basis.to_string()))
                .or_default()
                .add(val);
        }
        self.bias.merge(&ctx.bias);
        self.worst.merge(ctx.worst);
        self.ingest_exceptions(ctx.exceptions);
        Ok(())
    }

    /// Evaluate and fold one block-month capture, dropping policy-level inputs immediately.
    pub fn absorb_block_month(
        &mut self,
        expected: &[ExpectedReserveUnit],
        produced: &[ProducedReserveObservation],
        block_bridges: &[ReportedBlockReserveBridge],
        numerical_policy: &NumericalPolicy,
    ) -> Result<(), String> {
        let (stat_rule, _) = get_rule(numerical_policy, RESERVE_COVERAGE_STAT_METRIC_ID)?;
        let (gaap_rule, _) = get_rule(numerical_policy, RESERVE_COVERAGE_GAAP_METRIC_ID)?;
        let mut ctx = Ctx {
            stat_rule,
            gaap_rule,
            exceptions: Vec::new(),
            scopes: BTreeMap::new(),
            bias: CohortBiasAccumulator::new(false),
            worst: ReserveWorstRecord::default(),
        };
        let mut port_exp = BTreeMap::new();
        run_phase_a(&mut ctx, expected, produced, block_bridges, &mut port_exp);
        self.expected_units_checked += expected.len();
        self.produced_observations_checked += produced.len();
        self.block_bridges_checked += block_bridges.len();
        self.merge_scopes(ctx.scopes);
        for ((sid, m, basis), val) in port_exp {
            self.portfolio_expected
                .entry((sid, m, basis.to_string()))
                .or_default()
                .add(val);
        }
        self.bias.merge(&ctx.bias);
        self.worst.merge(ctx.worst);
        self.ingest_exceptions(ctx.exceptions);
        Ok(())
    }

    /// Merge another accumulator in deterministic order.
    pub fn merge(&mut self, other: Self) {
        self.expected_units_checked += other.expected_units_checked;
        self.produced_observations_checked += other.produced_observations_checked;
        self.block_bridges_checked += other.block_bridges_checked;
        self.scopes.extend(other.scopes);
        for (k, v) in other.portfolio_expected {
            self.portfolio_expected.entry(k).or_default().merge(&v);
        }
        self.bias.merge(&other.bias);
        self.worst.merge(other.worst);
        self.total_exception_count += other.total_exception_count;
        self.exceptions_truncated |= other.exceptions_truncated;
        for (k, c) in other.exception_counts_by_kind {
            *self.exception_counts_by_kind.entry(k).or_insert(0) += c;
        }
        self.rsv01_failed |= other.rsv01_failed;
        self.rsv02_failed |= other.rsv02_failed;
        self.rsv03_failed |= other.rsv03_failed;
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

    /// Sorted `(scenario_id, month, basis)` keys (without amounts) for building
    /// independent `ReportedPortfolioReserveTotal` inputs.
    pub fn portfolio_keys(&self) -> Vec<(usize, u32, String)> {
        self.portfolio_expected.keys().cloned().collect()
    }

    /// Validate independently supplied `portfolio_totals` and finalize the report.
    pub fn finish(
        mut self,
        portfolio_totals: &[ReportedPortfolioReserveTotal],
        numerical_policy: &NumericalPolicy,
    ) -> Result<ReserveCoverageVerificationReport, String> {
        let policy_hash = numerical_policy.compute_hash()?;
        let (stat_rule, stat_mat) = get_rule(numerical_policy, RESERVE_COVERAGE_STAT_METRIC_ID)?;
        let (gaap_rule, _) = get_rule(numerical_policy, RESERVE_COVERAGE_GAAP_METRIC_ID)?;
        let mut ctx = Ctx {
            stat_rule,
            gaap_rule,
            exceptions: Vec::new(),
            scopes: BTreeMap::new(),
            bias: self.bias,
            worst: self.worst,
        };
        check_portfolio_totals(&mut ctx, portfolio_totals, |s, m, b| {
            self.portfolio_expected
                .get(&(s, m, b.to_string()))
                .map_or(0.0, ExactF64Sum::to_f64)
        });
        self.bias = ctx.bias;
        self.worst = ctx.worst;
        self.merge_scopes(ctx.scopes);
        self.ingest_exceptions(ctx.exceptions);
        self.exceptions.sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
        self.exceptions
            .truncate(MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS);
        let mut cohort_bias = self.bias.finish(RESERVE_COVERAGE_COHORT_ID, stat_mat);
        cohort_bias.worst_record_id = self.worst.format_id();
        if cohort_bias.materiality_breached {
            self.rsv03_failed = true;
        }
        let exceptions_truncated = self.exceptions_truncated
            || self.total_exception_count > MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS;
        Ok(ReserveCoverageVerificationReport {
            numerical_policy_hash: policy_hash,
            expected_units_checked: self.expected_units_checked,
            produced_observations_checked: self.produced_observations_checked,
            block_bridges_checked: self.block_bridges_checked,
            basis_scopes: self.scopes.into_values().collect(),
            cohort_bias,
            first_differing_event: self.first_differing_event,
            total_exception_count: self.total_exception_count,
            exceptions_truncated,
            exception_counts_by_kind: self.exception_counts_by_kind,
            exceptions: self.exceptions,
            rsv01_passed: !self.rsv01_failed,
            rsv02_passed: !self.rsv02_failed,
            rsv03_passed: !self.rsv03_failed,
        })
    }
}

fn reconcile_reserve_coverage_impl<'d>(
    expected: &'d [ExpectedReserveUnit],
    produced: &'d [ProducedReserveObservation],
    block_bridges: &'d [ReportedBlockReserveBridge],
    portfolio_totals: &'d [ReportedPortfolioReserveTotal],
    numerical_policy: &NumericalPolicy,
) -> Result<ReserveCoverageVerificationReport, String> {
    let policy_hash = numerical_policy.compute_hash()?;
    let (stat_rule, stat_mat) = get_rule(numerical_policy, RESERVE_COVERAGE_STAT_METRIC_ID)?;
    let (gaap_rule, _) = get_rule(numerical_policy, RESERVE_COVERAGE_GAAP_METRIC_ID)?;

    let mut ctx = Ctx {
        stat_rule,
        gaap_rule,
        exceptions: Vec::new(),
        scopes: BTreeMap::new(),
        bias: CohortBiasAccumulator::new(true),
        worst: ReserveWorstRecord::default(),
    };
    let mut portfolio_expected: BTreeMap<PortfolioKey<'d>, f64> = BTreeMap::new();
    run_phase_a(
        &mut ctx,
        expected,
        produced,
        block_bridges,
        &mut portfolio_expected,
    );
    check_portfolio_totals(&mut ctx, portfolio_totals, |s, m, b| {
        portfolio_expected.get(&(s, m, b)).copied().unwrap_or(0.0)
    });

    ctx.exceptions.sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
    let mut exception_counts_by_kind = BTreeMap::new();
    let (mut f1, mut f2, mut f3) = (false, false, false);
    for exc in &ctx.exceptions {
        *exception_counts_by_kind.entry(exc.kind).or_insert(0) += 1;
        match exc.kind.control_id() {
            "RSV-01" => f1 = true,
            "RSV-02" => f2 = true,
            _ => f3 = true,
        }
    }
    let mut cohort_bias = ctx.bias.finish(RESERVE_COVERAGE_COHORT_ID, stat_mat);
    cohort_bias.worst_record_id = ctx.worst.format_id();
    if cohort_bias.materiality_breached {
        f3 = true;
    }
    let first_differing_event = ctx.exceptions.first().cloned();
    let total_exception_count = ctx.exceptions.len();
    let exceptions_truncated = total_exception_count > MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS;
    ctx.exceptions
        .truncate(MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS);

    Ok(ReserveCoverageVerificationReport {
        numerical_policy_hash: policy_hash,
        expected_units_checked: expected.len(),
        produced_observations_checked: produced.len(),
        block_bridges_checked: block_bridges.len(),
        basis_scopes: ctx.scopes.into_values().collect(),
        cohort_bias,
        first_differing_event,
        total_exception_count,
        exceptions_truncated,
        exception_counts_by_kind,
        exceptions: ctx.exceptions,
        rsv01_passed: !f1,
        rsv02_passed: !f2,
        rsv03_passed: !f3,
    })
}

/// Merge per-scenario [`ReserveCoverageVerificationReport`]s across completed outer scenarios.
pub fn merge_scenario_reserve_coverage_reports(
    reports: &[&ReserveCoverageVerificationReport],
    numerical_policy: &NumericalPolicy,
) -> Result<ReserveCoverageVerificationReport, String> {
    if reports.is_empty() {
        return reconcile_reserve_coverage(&[], &[], &[], &[], numerical_policy);
    }
    let expected_hash = numerical_policy.compute_hash()?;
    check_consistent_policy_hashes(
        "reserve_coverage",
        &expected_hash,
        reports
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.numerical_policy_hash.as_str())),
    )?;
    if reports.len() == 1 {
        return Ok(reports[0].clone());
    }
    let stat_metric = numerical_policy.metric(RESERVE_COVERAGE_STAT_METRIC_ID)?;
    let mut merged = reports[0].clone();
    merged.numerical_policy_hash = expected_hash;
    for r in &reports[1..] {
        merged.expected_units_checked += r.expected_units_checked;
        merged.produced_observations_checked += r.produced_observations_checked;
        merged.block_bridges_checked += r.block_bridges_checked;
        merged.basis_scopes.extend(r.basis_scopes.iter().cloned());
        merged.total_exception_count += r.total_exception_count;
        merged.exceptions_truncated |= r.exceptions_truncated;
        for (&kind, &cnt) in &r.exception_counts_by_kind {
            *merged.exception_counts_by_kind.entry(kind).or_insert(0) += cnt;
        }
        merged.exceptions.extend(r.exceptions.iter().cloned());
        merged.rsv01_passed &= r.rsv01_passed;
        merged.rsv02_passed &= r.rsv02_passed;
        merged.rsv03_passed &= r.rsv03_passed;
    }
    merged.basis_scopes.sort_by(|a, b| {
        (
            a.scenario_id,
            a.block_id.as_str(),
            a.month,
            a.basis.as_str(),
        )
            .cmp(&(
                b.scenario_id,
                b.block_id.as_str(),
                b.month,
                b.basis.as_str(),
            ))
    });
    let cbs: Vec<&CohortBiasSummary> = reports.iter().map(|r| &r.cohort_bias).collect();
    merged.cohort_bias = merge_cohort_bias_summaries(
        RESERVE_COVERAGE_COHORT_ID,
        &cbs,
        stat_metric.materiality.as_ref(),
        None,
    );
    merged.rsv03_passed &= !merged.cohort_bias.materiality_breached;
    merged
        .exceptions
        .sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
    if merged.exceptions.len() > MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS {
        merged
            .exceptions
            .truncate(MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS);
        merged.exceptions_truncated = true;
    }
    merged.first_differing_event = merged.exceptions.first().cloned();
    Ok(merged)
}

/// Built-in `ControlDefinition`s for `#641` (`RSV-01`, `RSV-02`, `RSV-03`).
pub fn reserve_coverage_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::EndOfRun;
    use ControlScope::{Block, Policy, Run};
    [
        (
            "RSV-01",
            "valuation_actuary",
            "Derive expected reserve inventory independently from contract status, valuation date, edition/election, basis, scenario, frequency, and product rules",
            Run,
            EndOfRun,
            "independent_expected_reserve_inventory",
        ),
        (
            "RSV-02",
            "valuation_actuary",
            "Require exact-once finite reserve delivery per expected unit matching identity, source date, method/edition, execution path, and carry window without netting",
            Policy,
            EndOfRun,
            "exact_once_finite_reserve_and_carry_provenance",
        ),
        (
            "RSV-03",
            "valuation_actuary",
            "Bridge policy reserves to block and portfolio totals by basis isolating aggregate adjustments, floors, and diversification credits",
            Block,
            EndOfRun,
            "policy_block_portfolio_reserve_bridge",
        ),
    ]
    .into_iter()
    .map(|(id, owner, purpose, scope, freq, rule)| ControlDefinition {
        control_id: id.into(),
        owner_role: owner.into(),
        business_purpose: purpose.into(),
        applicable_products: ProductApplicability::All,
        applicable_bases: BasisApplicability::All,
        scope,
        frequency: freq,
        severity: ControlSeverity::Required,
        comparison_rule: rule.into(),
        required_evidence: vec![RESERVE_COVERAGE_EVIDENCE_KEY.into()],
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{ReserveCoverageExceptionKind as K, *};
    use crate::common::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };

    fn dt(m: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Months::new(m)
    }

    fn ct(id: &str) -> ReserveContractInput {
        ReserveContractInput {
            policy_id: id.into(),
            inforce: true,
            policy_month: 1,
            exemption_reason: None,
        }
    }

    fn br(
        s: usize,
        b: &str,
        rep: f64,
        overlays: Vec<AggregateOverlayItem>,
    ) -> ReportedBlockReserveBridge {
        ReportedBlockReserveBridge {
            scenario_id: s,
            block_id: "BLK".into(),
            month: 0,
            basis: b.into(),
            reported_block_total: rep,
            overlays,
        }
    }

    fn inv(
        s: usize,
        m: u32,
        dmap: &BTreeMap<u32, NaiveDate>,
        cs: &[ReserveContractInput],
        rs: &[ReserveBasisRuleInput],
    ) -> Vec<ExpectedReserveUnit> {
        derive_expected_reserve_inventory(s, "BLK", m, dt(m), dmap, cs, rs).unwrap()
    }

    fn ob(
        s: usize,
        pid: &str,
        b: &str,
        m: u32,
        amt: f64,
        k: ProducedReserveKind,
        src: Option<u32>,
    ) -> ProducedReserveObservation {
        ProducedReserveObservation {
            scenario_id: s,
            block_id: "BLK".into(),
            month: m,
            policy_id: pid.into(),
            basis: b.into(),
            produced_kind: k,
            amount: amt,
            source_month: src,
            source_date: src.map(dt),
            method: "net_level".into(),
            edition: "2027".into(),
            execution_path: "cpu_sequential".into(),
        }
    }

    fn fv(s: usize, pid: &str, b: &str, m: u32, amt: f64) -> ProducedReserveObservation {
        ob(
            s,
            pid,
            b,
            m,
            amt,
            ProducedReserveKind::FreshValuation,
            Some(m),
        )
    }

    fn cr(s: usize, pid: &str, b: &str, m: u32, amt: f64, src: u32) -> ProducedReserveObservation {
        ob(s, pid, b, m, amt, ProducedReserveKind::Carried, Some(src))
    }

    fn rl(b: &str, schedule: ReserveScheduleRule) -> ReserveBasisRuleInput {
        ReserveBasisRuleInput {
            basis: b.into(),
            schedule,
            is_derived: false,
            method: "net_level".into(),
            edition: "2027".into(),
            execution_path: "cpu_sequential".into(),
            allow_zero: true,
            allow_negative: false,
        }
    }

    fn rec(
        e: &[ExpectedReserveUnit],
        p: &[ProducedReserveObservation],
        b: &[ReportedBlockReserveBridge],
        pt: &[ReportedPortfolioReserveTotal],
        np: &NumericalPolicy,
    ) -> ReserveCoverageVerificationReport {
        reconcile_reserve_coverage(e, p, b, pt, np).unwrap()
    }

    #[test]
    fn dropped_required_basis_detected_across_all_scenarios() {
        let np = NumericalPolicy::default_policy();
        let (mut expected, mut produced, mut bridges) = (vec![], vec![], vec![]);
        let rules = [
            rl("statutory", ReserveScheduleRule::Monthly),
            rl("gaap", ReserveScheduleRule::Monthly),
        ];
        let dmap = BTreeMap::from([(0, dt(0))]);
        for sid in 0..3 {
            expected.extend(inv(sid, 0, &dmap, &[ct("P1")], &rules));
            produced.push(fv(sid, "P1", "statutory", 0, 500.0));
            bridges.push(br(sid, "statutory", 500.0, vec![]));
        }
        let rep = rec(&expected, &produced, &bridges, &[], &np);
        assert!(!rep.rsv01_passed && !rep.rsv02_passed && rep.rsv03_passed);
        assert_eq!(rep.exception_counts_by_kind.get(&K::MissingBasis), Some(&3));
        assert_eq!(
            rep.exception_counts_by_kind.get(&K::MissingPolicyReserve),
            Some(&3)
        );
    }

    #[test]
    fn duplicate_and_omitted_equal_value_policies_both_survive_matching_block_total() {
        let np = NumericalPolicy::default_policy();
        let dmap = BTreeMap::from([(0, dt(0))]);
        let expected = inv(
            0,
            0,
            &dmap,
            &[ct("P1"), ct("P2")],
            &[rl("statutory", ReserveScheduleRule::Monthly)],
        );
        let produced = [
            fv(0, "P1", "statutory", 0, 1000.0),
            fv(0, "P1", "statutory", 0, 1000.0),
        ];
        let rep = rec(
            &expected,
            &produced,
            &[br(0, "statutory", 2000.0, vec![])],
            &[],
            &np,
        );
        assert!(rep.rsv01_passed && !rep.rsv02_passed && rep.rsv03_passed);
        assert_eq!(
            rep.exception_counts_by_kind.get(&K::DuplicatePolicyReserve),
            Some(&1)
        );
        assert_eq!(
            rep.exception_counts_by_kind.get(&K::MissingPolicyReserve),
            Some(&1)
        );
    }

    #[test]
    fn annual_carry_accepts_valid_and_rejects_premature_or_stale() {
        let np = NumericalPolicy::default_policy();
        let dmap = BTreeMap::from([(3, dt(3)), (15, dt(15))]);
        let (cs, rs) = (
            [ct("P1")],
            [rl("statutory", ReserveScheduleRule::Schedule(vec![3, 15]))],
        );

        let exp_pre = inv(0, 2, &dmap, &cs, &rs);
        assert_eq!(
            exp_pre[0].expected_kind,
            ExpectedReserveKind::ExplicitExemption
        );
        let r_pre = rec(
            &exp_pre,
            &[cr(0, "P1", "statutory", 2, 100.0, 1)],
            &[],
            &[],
            &np,
        );
        assert!(!r_pre.rsv02_passed);
        assert_eq!(
            r_pre.exception_counts_by_kind.get(&K::PrematureCarry),
            Some(&1)
        );

        let exp_ok = inv(0, 6, &dmap, &cs, &rs);
        assert_eq!(exp_ok[0].expected_kind, ExpectedReserveKind::ValidCarry);
        assert!(
            rec(
                &exp_ok,
                &[cr(0, "P1", "statutory", 6, 100.0, 3)],
                &[],
                &[],
                &np
            )
            .all_passed()
        );

        let exp_due = inv(0, 15, &dmap, &cs, &rs);
        assert_eq!(
            exp_due[0].expected_kind,
            ExpectedReserveKind::FreshValuation
        );
        let r_stale = rec(
            &exp_due,
            &[cr(0, "P1", "statutory", 15, 100.0, 3)],
            &[],
            &[],
            &np,
        );
        assert!(!r_stale.rsv02_passed);
        assert_eq!(
            r_stale.exception_counts_by_kind.get(&K::StaleCarry),
            Some(&1)
        );
    }

    #[test]
    fn provenance_zero_permitted_negative_and_nonfinite_checks() {
        let np = NumericalPolicy::default_policy();
        let dmap = BTreeMap::from([(0, dt(0))]);
        let cs = [ct("P_ZERO"), ct("P_NEG_OK")];
        let mut r = rl("best_estimate", ReserveScheduleRule::Monthly);
        r.allow_negative = true;
        let exp_ok = inv(0, 0, &dmap, &cs, &[r.clone()]);
        let prod_ok = [
            fv(0, "P_ZERO", "best_estimate", 0, 0.0),
            fv(0, "P_NEG_OK", "best_estimate", 0, -250.0),
        ];
        assert!(
            rec(
                &exp_ok,
                &prod_ok,
                &[br(0, "best_estimate", -250.0, vec![])],
                &[],
                &np
            )
            .all_passed()
        );

        r.allow_negative = false;
        let exp_bad = inv(0, 0, &dmap, &cs, &[r]);
        let bad1 = fv(0, "P_ZERO", "best_estimate", 0, f64::NAN);
        let mut bad2 = fv(0, "P_NEG_OK", "best_estimate", 0, -10.0);
        bad2.method = "other".into();
        bad2.execution_path = "gpu_wgpu".into();
        let rep = rec(&exp_bad, &[bad1, bad2], &[], &[], &np);
        assert!(!rep.rsv02_passed);
        for k in [
            K::NonFiniteReserve,
            K::DisallowedNegativeReserve,
            K::MethodOrEditionMismatch,
            K::ExecutionPathMismatch,
        ] {
            assert!(
                rep.exception_counts_by_kind.contains_key(&k),
                "missing {k:?}"
            );
        }
    }

    #[test]
    fn policy_block_portfolio_bridge_isolates_adjustments_floors_and_diversification() {
        let np = NumericalPolicy::default_policy();
        let dmap = BTreeMap::from([(0, dt(0))]);
        let exp = inv(
            0,
            0,
            &dmap,
            &[ct("P1")],
            &[rl("statutory", ReserveScheduleRule::Monthly)],
        );
        let prod = [fv(0, "P1", "statutory", 0, 1000.0)];
        let ov = |kind, id: &str, amount| AggregateOverlayItem {
            kind,
            item_id: id.into(),
            amount,
        };
        let bridge_ok = [br(
            0,
            "statutory",
            1220.0,
            vec![
                ov(AggregateOverlayKind::Adjustment, "aat", 200.0),
                ov(AggregateOverlayKind::Floor, "csv", 50.0),
                ov(AggregateOverlayKind::Diversification, "div", -30.0),
            ],
        )];
        let pt = |amt| ReportedPortfolioReserveTotal {
            scenario_id: 0,
            month: 0,
            basis: "statutory".into(),
            reported_portfolio_total: amt,
        };
        let rep_ok = rec(&exp, &prod, &bridge_ok, &[pt(1220.0)], &np);
        assert!(rep_ok.all_passed());
        let sc = &rep_ok.basis_scopes[0];
        assert_eq!(
            (
                sc.aggregate_adjustments,
                sc.aggregate_floors,
                sc.diversification_credit
            ),
            (200.0, 50.0, -30.0)
        );

        let rep_bad = rec(&exp, &prod, &bridge_ok, &[pt(999.0)], &np);
        assert!(!rep_bad.rsv03_passed);
        assert_eq!(
            rep_bad
                .exception_counts_by_kind
                .get(&K::PortfolioBridgeMismatch),
            Some(&1)
        );
    }

    #[test]
    fn control_definitions_register_in_v2026_12_10_and_block_on_missing_evidence() {
        assert_eq!(ControlCatalog::current().catalog_version, "2026.12.19");
        assert_eq!(ControlCatalog::current().controls.len(), 61);
        let cat =
            ControlCatalog::try_new("2026.12.10-test", reserve_coverage_control_definitions())
                .unwrap();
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
        let mut ev = EvidenceBag::new();
        ev.insert(RESERVE_COVERAGE_EVIDENCE_KEY);
        let pass_rep = cat.evaluate(&inputs, &ev);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &pass_rep, None),
            PublicationStatus::Eligible
        );
        let miss_rep = cat.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(miss_rep.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &miss_rep, None),
            PublicationStatus::Blocked
        );
    }

    #[test]
    fn merge_join_visits_union_in_sorted_order() {
        let np = NumericalPolicy::default_policy();
        let dmap = BTreeMap::from([(0, dt(0))]);
        let exp = inv(
            0,
            0,
            &dmap,
            &[ct("POL_D"), ct("POL_A"), ct("POL_B")],
            &[rl("statutory", ReserveScheduleRule::Monthly)],
        );
        let prod = [
            fv(0, "POL_D", "statutory", 0, 25.5),
            fv(0, "POL_C", "statutory", 0, 999.0),
            fv(0, "POL_B", "statutory", 0, 100.0),
        ];
        let rep = rec(&exp, &prod, &[br(0, "statutory", 125.5, vec![])], &[], &np);

        assert_eq!(rep.basis_scopes.len(), 1);
        assert_eq!(rep.basis_scopes[0].expected_count, 3);
        assert_eq!(rep.basis_scopes[0].produced_count, 3);
        assert_eq!(rep.basis_scopes[0].policy_sum, 125.5);
        assert_eq!(
            rep.exception_counts_by_kind
                .get(&K::MissingPolicyReserve)
                .copied(),
            Some(1)
        );
        assert_eq!(
            rep.exception_counts_by_kind
                .get(&K::UnexpectedReserve)
                .copied(),
            Some(1)
        );
        let exc_pairs: Vec<(&str, K)> = rep
            .exceptions
            .iter()
            .map(|e| (e.policy_id.as_str(), e.kind))
            .collect();
        assert_eq!(
            exc_pairs,
            vec![
                ("POL_A", K::MissingPolicyReserve),
                ("POL_C", K::UnexpectedReserve),
            ]
        );
    }

    #[test]
    fn inline_accumulator_matches_batch_and_truncates_identically() {
        let np = NumericalPolicy::default_policy();
        let (mut b1, mut b2) = (
            ReserveCoverageInlineAccumulator::new(),
            ReserveCoverageInlineAccumulator::new(),
        );
        let (mut all_e, mut all_p, mut all_br) = (Vec::new(), Vec::new(), Vec::new());
        let r = [rl("statutory", ReserveScheduleRule::Monthly)];
        for (idx, (bid, acc)) in [("BLK_A", &mut b1), ("BLK_B", &mut b2)]
            .into_iter()
            .enumerate()
        {
            for m in 0..3u32 {
                let mut e = inv(0, m, &BTreeMap::from([(m, dt(m))]), &[ct("P1")], &r);
                e[0].block_id = bid.into();
                let mut p = vec![fv(
                    0,
                    "P1",
                    "statutory",
                    m,
                    if m == 2 && bid == "BLK_B" {
                        -5.0
                    } else {
                        100.0 + idx as f64
                    },
                )];
                p[0].block_id = bid.into();
                let mut b = br(0, "statutory", 100.0 + idx as f64, vec![]);
                (b.block_id, b.month) = (bid.into(), m);
                acc.absorb_block_month(&e, &p, std::slice::from_ref(&b), &np)
                    .unwrap();
                all_e.extend(e);
                all_p.extend(p);
                all_br.push(b);
            }
        }
        b1.merge(b2);
        let pts = vec![ReportedPortfolioReserveTotal {
            scenario_id: 0,
            month: 0,
            basis: "statutory".into(),
            reported_portfolio_total: 999.0,
        }];
        let batch = reconcile_reserve_coverage(&all_e, &all_p, &all_br, &pts, &np).unwrap();
        let inl = b1.finish(&pts, &np).unwrap();
        assert_eq!(inl.rsv01_passed, batch.rsv01_passed);
        assert_eq!(inl.rsv02_passed, batch.rsv02_passed);
        assert_eq!(inl.rsv03_passed, batch.rsv03_passed);
        assert_eq!(inl.total_exception_count, batch.total_exception_count);
        assert_eq!(inl.basis_scopes, batch.basis_scopes);
        assert_eq!(inl.exception_counts_by_kind, batch.exception_counts_by_kind);
        assert_eq!(inl.exceptions, batch.exceptions);
        assert_eq!(inl.first_differing_event, batch.first_differing_event);
        assert!(inl.cohort_bias.percentiles_omitted);
        assert!(
            merge_scenario_reserve_coverage_reports(&[&inl, &batch], &np)
                .unwrap()
                .cohort_bias
                .percentiles_omitted
        );
        let cs: Vec<_> = (0..600).map(|i| ct(&format!("P{i:04}"))).collect();
        let big_e = inv(0, 0, &BTreeMap::from([(0, dt(0))]), &cs, &r);
        let mut big = ReserveCoverageInlineAccumulator::new();
        big.absorb_block_month(&big_e, &[], &[], &np).unwrap();
        let big_inl = big.finish(&[], &np).unwrap();
        let big_batch = reconcile_reserve_coverage(&big_e, &[], &[], &[], &np).unwrap();
        assert!(big_inl.exceptions_truncated);
        assert_eq!(
            big_inl.total_exception_count,
            big_batch.total_exception_count
        );
        assert_eq!(
            big_inl.exceptions.len(),
            MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS
        );
        assert_eq!(
            big_inl.exception_counts_by_kind,
            big_batch.exception_counts_by_kind
        );
        assert_eq!(big_inl.exceptions, big_batch.exceptions);
    }

    #[expect(clippy::too_many_arguments)]
    fn run_streamed_fixture(
        scenario_id: usize,
        block_id: &str,
        month: u32,
        bases: &[&str],
        expected: &[ExpectedReserveUnit],
        produced: &[ProducedReserveObservation],
        bridges: &[ReportedBlockReserveBridge],
        portfolio_totals: &[ReportedPortfolioReserveTotal],
        np: &NumericalPolicy,
        chunk_size: usize,
    ) -> ReserveCoverageVerificationReport {
        let table = ReserveCoverageBasisTable::new(bases.to_vec());
        let num_slots = table.len();
        let slot_of = |b: &str| bases.iter().position(|&x| x == b).unwrap();

        // Preserve unsorted input discovery order so chunks evaluate unsorted
        // policies and then fold via a sorted-ID permutation matching batch order.
        let mut pids: Vec<&str> = Vec::new();
        let mut seen_pids: BTreeSet<&str> = BTreeSet::new();
        for e in expected {
            if seen_pids.insert(e.policy_id.as_str()) {
                pids.push(e.policy_id.as_str());
            }
        }
        for p in produced {
            if seen_pids.insert(p.policy_id.as_str()) {
                pids.push(p.policy_id.as_str());
            }
        }
        let mut amounts = vec![f64::NAN; pids.len() * num_slots];
        let mut partials = Vec::new();
        let mut scratch = ReserveCoveragePolicyScratch::with_slots(num_slots);
        let mut exp_buf = Vec::new();
        let mut prod_buf = Vec::new();

        for (ci, chunk) in pids.chunks(chunk_size.max(1)).enumerate() {
            let mut partial = ReserveCoverageChunkPartial::new(num_slots);
            for (li, &pid) in chunk.iter().enumerate() {
                let pol_idx = ci * chunk_size.max(1) + li;
                exp_buf.clear();
                prod_buf.clear();
                for e in expected.iter().filter(|e| e.policy_id == pid) {
                    exp_buf.push((slot_of(&e.basis), ExpectedReserveRef::from(e)));
                }
                for p in produced.iter().filter(|p| p.policy_id == pid) {
                    prod_buf.push((slot_of(&p.basis), ProducedReserveRef::from(p)));
                }
                let rs = pol_idx * num_slots;
                partial
                    .evaluate_policy(
                        scenario_id,
                        block_id,
                        month,
                        pid,
                        Some(pol_idx),
                        &table,
                        &exp_buf,
                        &prod_buf,
                        Some(&mut amounts[rs..rs + num_slots]),
                        &mut scratch,
                    )
                    .unwrap();
            }
            partials.push(partial);
        }

        let mut dup_map: BTreeMap<(usize, usize), Vec<f64>> = BTreeMap::new();
        for p in &partials {
            for &(pidx, slot, amt) in &p.duplicate_amounts {
                dup_map.entry((pidx, slot)).or_default().push(amt);
            }
        }
        let mut perm: Vec<usize> = (0..pids.len()).collect();
        perm.sort_by(|&a, &b| pids[a].cmp(pids[b]));
        let mut sums = vec![(0.0_f64, 0usize); num_slots];
        for pol_idx in perm {
            let rs = pol_idx * num_slots;
            for (slot, &v) in amounts[rs..rs + num_slots].iter().enumerate() {
                if v.is_finite() {
                    sums[slot].0 += v;
                    sums[slot].1 += 1;
                }
                if let Some(extras) = dup_map.get(&(pol_idx, slot)) {
                    for &extra in extras {
                        sums[slot].0 += extra;
                        sums[slot].1 += 1;
                    }
                }
            }
        }

        let mut acc = ReserveCoverageInlineAccumulator::new();
        acc.absorb_streamed_block_month(
            scenario_id,
            block_id,
            month,
            &table,
            partials,
            &sums,
            bridges,
            np,
        )
        .unwrap();
        acc.finish(portfolio_totals, np).unwrap()
    }

    #[test]
    fn streamed_block_month_matches_absorb_block_month_for_all_exception_kinds() {
        use ExpectedReserveKind as EK;
        use ProducedReserveKind as PK;
        let np = NumericalPolicy::default_policy();
        let (d0, d3, d12) = (dt(0), dt(3), dt(12));
        let efv = |pid: &str, basis: &str| ExpectedReserveUnit {
            scenario_id: 0,
            block_id: "BLK_A".into(),
            month: 12,
            policy_id: pid.into(),
            basis: basis.into(),
            expected_kind: EK::FreshValuation,
            expected_source_month: Some(12),
            expected_source_date: Some(d12),
            expected_method: "net_level".into(),
            expected_edition: "2027".into(),
            expected_execution_path: "cpu_sequential".into(),
            exemption_reason: None,
            allow_zero: true,
            allow_negative: false,
        };
        let pfv = |pid: &str, basis: &str, amt: f64| ProducedReserveObservation {
            scenario_id: 0,
            block_id: "BLK_A".into(),
            month: 12,
            policy_id: pid.into(),
            basis: basis.into(),
            produced_kind: PK::FreshValuation,
            amount: amt,
            source_month: Some(12),
            source_date: Some(d12),
            method: "net_level".into(),
            edition: "2027".into(),
            execution_path: "cpu_sequential".into(),
        };
        let expected = vec![
            efv("P_DUP_EXP", "statutory"),
            ExpectedReserveUnit {
                allow_negative: true,
                ..efv("P_DUP_EXP", "statutory")
            }, // last-wins
            efv("P_MISS", "statutory"),
            efv("P_DUP_OBS", "statutory"),
            ExpectedReserveUnit {
                expected_kind: EK::ExplicitExemption,
                expected_source_month: None,
                expected_source_date: None,
                exemption_reason: Some("exited".into()),
                ..efv("P_EXIT", "statutory")
            },
            ExpectedReserveUnit {
                expected_kind: EK::ExplicitExemption,
                expected_source_month: None,
                expected_source_date: None,
                exemption_reason: Some("before_first_firing".into()),
                ..efv("P_EARLY", "statutory")
            },
            ExpectedReserveUnit {
                expected_kind: EK::ValidCarry,
                expected_source_month: None,
                expected_source_date: None,
                ..efv("P_BAD_RULE", "statutory")
            },
            ExpectedReserveUnit {
                expected_kind: EK::ValidCarry,
                expected_source_month: Some(3),
                expected_source_date: Some(d3),
                ..efv("P_STALE", "statutory")
            },
            ExpectedReserveUnit {
                expected_kind: EK::ValidCarry,
                expected_source_month: Some(3),
                expected_source_date: Some(d3),
                ..efv("P_PREM", "statutory")
            },
            ExpectedReserveUnit {
                allow_zero: false,
                ..efv("P_ZERO", "statutory")
            },
            efv("P_NEG", "statutory"),
            efv("P_NAN", "statutory"),
            efv("P_META", "statutory"),
            efv("P_MB", "gaap"),
            ExpectedReserveUnit {
                expected_kind: EK::AggregateOnly,
                allow_negative: true,
                ..efv("__aggregate__", "adj_basis")
            },
        ];
        let produced = vec![
            pfv("P_DUP_EXP", "statutory", -50.0),
            pfv("P_DUP_OBS", "statutory", 100.0),
            ProducedReserveObservation {
                method: "other".into(),
                ..pfv("P_DUP_OBS", "statutory", -10.0)
            },
            pfv("P_UNEXP", "statutory", 75.0),
            pfv("P_EXIT", "statutory", 25.0),
            ProducedReserveObservation {
                produced_kind: PK::Carried,
                source_month: Some(0),
                source_date: Some(d0),
                ..pfv("P_EARLY", "statutory", 15.0)
            },
            ProducedReserveObservation {
                produced_kind: PK::Carried,
                source_month: Some(0),
                source_date: Some(d0),
                ..pfv("P_BAD_RULE", "statutory", 10.0)
            },
            ProducedReserveObservation {
                produced_kind: PK::Carried,
                source_month: Some(0),
                source_date: Some(d0),
                ..pfv("P_STALE", "statutory", 10.0)
            },
            ProducedReserveObservation {
                produced_kind: PK::Carried,
                ..pfv("P_PREM", "statutory", 10.0)
            },
            pfv("P_ZERO", "statutory", 0.0),
            pfv("P_NEG", "statutory", -5.0),
            pfv("P_NAN", "statutory", f64::NAN),
            ProducedReserveObservation {
                source_date: Some(d0),
                method: "wrong".into(),
                execution_path: "gpu_wgpu".into(),
                ..pfv("P_META", "statutory", 30.0)
            },
            ProducedReserveObservation {
                produced_kind: PK::AggregateOnly,
                ..pfv("__aggregate__", "adj_basis", 200.0)
            },
        ];

        let mut br_stat = br(
            0,
            "statutory",
            999.0,
            vec![
                AggregateOverlayItem {
                    kind: AggregateOverlayKind::Adjustment,
                    item_id: "a".into(),
                    amount: 200.0,
                },
                AggregateOverlayItem {
                    kind: AggregateOverlayKind::Floor,
                    item_id: "f".into(),
                    amount: 50.0,
                },
                AggregateOverlayItem {
                    kind: AggregateOverlayKind::Diversification,
                    item_id: "d".into(),
                    amount: -30.0,
                },
                AggregateOverlayItem {
                    kind: AggregateOverlayKind::Adjustment,
                    item_id: "bad".into(),
                    amount: f64::NAN,
                },
            ],
        );
        br_stat.block_id = "BLK_A".into();
        br_stat.month = 12;
        let mut br_adj = br(
            0,
            "adj_basis",
            200.0,
            vec![AggregateOverlayItem {
                kind: AggregateOverlayKind::Adjustment,
                item_id: "adj_basis".into(),
                amount: 200.0,
            }],
        );
        br_adj.block_id = "BLK_A".into();
        br_adj.month = 12;
        let bridges = vec![br_stat, br_adj];
        let pts = vec![ReportedPortfolioReserveTotal {
            scenario_id: 0,
            month: 12,
            basis: "adj_basis".into(),
            reported_portfolio_total: 1234.0,
        }];

        let mut batch_acc = ReserveCoverageInlineAccumulator::new();
        batch_acc
            .absorb_block_month(&expected, &produced, &bridges, &np)
            .unwrap();
        let batch = batch_acc.finish(&pts, &np).unwrap();

        for chunk_sz in [1, 100] {
            let streamed = run_streamed_fixture(
                0,
                "BLK_A",
                12,
                &["adj_basis", "gaap", "statutory"],
                &expected,
                &produced,
                &bridges,
                &pts,
                &np,
                chunk_sz,
            );
            assert_eq!(
                format!("{streamed:?}"),
                format!("{batch:?}"),
                "mismatch at chunk_size={chunk_sz}"
            );
        }
        for k in [
            K::MissingBasis,
            K::InvalidInventoryRule,
            K::MissingPolicyReserve,
            K::DuplicatePolicyReserve,
            K::UnexpectedReserve,
            K::PrematureCarry,
            K::StaleCarry,
            K::SourceDateMismatch,
            K::MethodOrEditionMismatch,
            K::ExecutionPathMismatch,
            K::NonFiniteReserve,
            K::DisallowedNegativeReserve,
            K::BlockBridgeMismatch,
            K::PortfolioBridgeMismatch,
        ] {
            assert!(
                batch.exception_counts_by_kind.contains_key(&k),
                "fixture missing {k:?}"
            );
        }
    }

    #[test]
    fn streamed_exact_order_matches_batch_on_unsorted_cancellation_and_tolerance_boundary() {
        let np = NumericalPolicy::default_policy();
        let dmap = BTreeMap::from([(0, dt(0))]);
        let r = [rl("statutory", ReserveScheduleRule::Monthly)];
        // Deliberately unsorted policy IDs spanning >2 64-policy chunks with
        // cancellation-sensitive values where addition order changes the sum.
        let mut expected = Vec::new();
        let mut produced = Vec::new();
        for i in (0..130usize).rev() {
            let pid = format!("P{:03}", (i * 37) % 130);
            expected.extend(inv(0, 0, &dmap, &[ct(&pid)], &r));
            let amt = match pid.as_str() {
                "P000" => 1.0e16,
                "P001" => 1.0,
                "P002" => -1.0e16,
                _ => (i as f64) * 0.125,
            };
            produced.push(fv(0, &pid, "statutory", 0, amt));
        }
        // In sorted order: 1e16 + 1.0 - 1e16 = 0.0 (exact cancellation of 1.0).
        let mut sorted_sum = 0.0_f64;
        let mut sorted_amts: Vec<(&str, f64)> = produced
            .iter()
            .map(|p| (p.policy_id.as_str(), p.amount))
            .collect();
        sorted_amts.sort_by(|a, b| a.0.cmp(b.0));
        for (_, a) in sorted_amts {
            sorted_sum += a;
        }
        let rule = get_rule(&np, RESERVE_COVERAGE_STAT_METRIC_ID).unwrap().0;
        let boundary_total = sorted_sum + rule.abs_tol + rule.rel_tol * sorted_sum.abs();
        let bridges = vec![br(0, "statutory", boundary_total, vec![])];

        let mut batch_acc = ReserveCoverageInlineAccumulator::new();
        batch_acc
            .absorb_block_month(&expected, &produced, &bridges, &np)
            .unwrap();
        let batch = batch_acc.finish(&[], &np).unwrap();

        let streamed = run_streamed_fixture(
            0,
            "BLK",
            0,
            &["statutory"],
            &expected,
            &produced,
            &bridges,
            &[],
            &np,
            64,
        );
        assert_eq!(
            streamed.basis_scopes[0].policy_sum.to_bits(),
            batch.basis_scopes[0].policy_sum.to_bits()
        );
        assert_eq!(
            streamed.basis_scopes[0].abs_bridge_diff.to_bits(),
            batch.basis_scopes[0].abs_bridge_diff.to_bits()
        );
        assert_eq!(streamed.rsv03_passed, batch.rsv03_passed);
        assert_eq!(streamed.cohort_bias, batch.cohort_bias);
        assert_eq!(streamed, batch);

        // Missing metric fails loudly.
        let empty_np = NumericalPolicy {
            metrics: BTreeMap::new(),
            ..NumericalPolicy::default_policy()
        };
        let mut err_acc = ReserveCoverageInlineAccumulator::new();
        let err = err_acc.absorb_streamed_block_month(
            0,
            "BLK_A",
            0,
            &ReserveCoverageBasisTable::new(vec!["statutory"]),
            [],
            &[(0.0, 0)],
            &[],
            &empty_np,
        );
        assert!(err.is_err());
    }

    #[test]
    fn absorb_streamed_block_month_rejects_mismatched_inputs_fail_closed() {
        let np = NumericalPolicy::default_policy();
        let dmap = BTreeMap::from([(0, dt(0))]);
        let table = ReserveCoverageBasisTable::new(vec!["statutory"]);
        assert_eq!(table.get(0), Some("statutory"));
        assert_eq!(table.as_slice(), ["statutory"]);
        let exp = inv(
            0,
            0,
            &dmap,
            &[ct("P1")],
            &[rl("statutory", ReserveScheduleRule::Monthly)],
        );
        let obs = fv(0, "P1", "statutory", 0, 100.0);
        assert_eq!(
            ExpectedReserveRef::from(&exp[0]).to_owned_unit(0, "BLK", 0, "P1", "statutory"),
            exp[0]
        );
        assert_eq!(
            ProducedReserveRef::from(&obs).to_owned_obs(0, "BLK", 0, "P1", "statutory"),
            obs
        );
        let bridges = vec![br(0, "statutory", 0.0, vec![])];
        let eval = |pidx, prods: &[_], use_row: bool| {
            let (mut p, mut s, mut row) = (
                ReserveCoverageChunkPartial::new(1),
                ReserveCoveragePolicyScratch::with_slots(1),
                [f64::NAN],
            );
            let r = use_row.then_some(&mut row[..]);
            p.evaluate_policy(
                0,
                "BLK",
                0,
                "P1",
                pidx,
                &table,
                &[(0, ExpectedReserveRef::from(&exp[0]))],
                prods,
                r,
                &mut s,
            )
            .unwrap();
            p
        };
        let one = [(0, ProducedReserveRef::from(&obs))];
        let dup = [
            (0, ProducedReserveRef::from(&obs)),
            (0, ProducedReserveRef::from(&obs)),
        ];
        let p_ok = eval(Some(0), &one, true);
        assert!(p_ok.scope_touched(0) && !p_ok.scope_touched(99));

        // Batch fails RSV-03; streaming must reject missing/contradictory sums without mutating `acc`.
        let mut batch_acc = ReserveCoverageInlineAccumulator::new();
        batch_acc
            .absorb_block_month(&exp, std::slice::from_ref(&obs), &bridges, &np)
            .unwrap();
        assert!(!batch_acc.finish(&[], &np).unwrap().rsv03_passed);
        let mut acc = ReserveCoverageInlineAccumulator::new();
        for (tbl, parts, sums) in [
            (&table, vec![p_ok.clone()], vec![]),         // empty sums
            (&table, vec![p_ok.clone()], vec![(0.0, 0)]), // zero-filled sum
            (&table, vec![p_ok.clone()], vec![(100.0, 1), (0.0, 0)]), // over-long
            (&table, vec![p_ok.clone()], vec![(f64::NAN, 1)]), // NaN sentinel
            (&table, vec![eval(Some(0), &one, false)], vec![(0.0, 1)]), // None row dropped
            (&table, vec![eval(None, &dup, true)], vec![(100.0, 1)]), // duplicate dropped (policy_idx None)
            (&table, vec![], vec![(10.0, 0)]),                        // non-zero sum on unseen slot
            (&table, vec![], vec![(-0.0, 0)]), // negative zero on zero-contribution slot
            (
                &table,
                vec![ReserveCoverageChunkPartial::new(0)],
                vec![(100.0, 1)],
            ), // short partial
        ] {
            assert!(
                acc.absorb_streamed_block_month(0, "BLK", 0, tbl, parts, &sums, &bridges, &np)
                    .is_err()
            );
        }
        let mut stale_br = br(0, "statutory", 0.0, vec![]);
        stale_br.month = 11;
        let gaap_tbl = ReserveCoverageBasisTable::new(vec!["gaap"]);
        let dup_tbl = ReserveCoverageBasisTable::new(vec!["statutory", "statutory"]);
        let mut s1 = ReserveCoveragePolicyScratch::with_slots(1);
        assert!(
            p_ok.clone()
                .evaluate_policy(0, "BLK", 1, "P2", Some(1), &table, &[], &[], None, &mut s1)
                .is_err()
        );
        assert!(
            p_ok.clone()
                .evaluate_policy(
                    0,
                    "BLK",
                    0,
                    "P2",
                    Some(1),
                    &gaap_tbl,
                    &[],
                    &[],
                    None,
                    &mut s1
                )
                .is_err()
        );
        for (m, tbl, parts, sums, brs) in [
            (
                0,
                &table,
                vec![p_ok.clone()],
                vec![(100.0, 1)],
                vec![stale_br],
            ),
            (1, &table, vec![p_ok.clone()], vec![(100.0, 1)], vec![]),
            (
                0,
                &gaap_tbl,
                vec![p_ok.clone()],
                vec![(100.0, 1)],
                vec![br(0, "gaap", 100.0, vec![])],
            ),
            (
                0,
                &dup_tbl,
                vec![],
                vec![(0.0, 0), (0.0, 0)],
                bridges.clone(),
            ),
        ] {
            assert!(
                acc.absorb_streamed_block_month(0, "BLK", m, tbl, parts, &sums, &brs, &np)
                    .is_err()
            );
        }
        let empty = acc.finish(&[], &np).unwrap();
        assert_eq!(
            (
                empty.expected_units_checked,
                empty.produced_observations_checked,
                empty.block_bridges_checked
            ),
            (0, 0, 0)
        );
    }

    #[test]
    fn clean_worst_record_id_is_input_order_invariant_batch_and_inline() {
        let np = NumericalPolicy::default_policy();
        let (mut expected, mut produced, mut bridges, mut totals) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        // Months 2 and 10 catch lexical sorting; "gaap" < "stat" checks canonical basis order.
        for &m in &[10u32, 2u32] {
            let d = NaiveDate::from_ymd_opt(2026, m, 1).unwrap();
            for &(basis, amt) in &[("stat", 100.0), ("gaap", 80.0)] {
                for &(bid, pid) in &[("B1", "P1"), ("B0", "P0")] {
                    expected.push(ExpectedReserveUnit {
                        scenario_id: 0,
                        block_id: bid.into(),
                        month: m,
                        policy_id: pid.into(),
                        basis: basis.into(),
                        expected_kind: ExpectedReserveKind::FreshValuation,
                        expected_source_month: Some(m),
                        expected_source_date: Some(d),
                        expected_method: "vm20".into(),
                        expected_edition: "2026".into(),
                        expected_execution_path: "cpu".into(),
                        exemption_reason: None,
                        allow_zero: true,
                        allow_negative: false,
                    });
                    produced.push(ProducedReserveObservation {
                        scenario_id: 0,
                        block_id: bid.into(),
                        month: m,
                        policy_id: pid.into(),
                        basis: basis.into(),
                        produced_kind: ProducedReserveKind::FreshValuation,
                        amount: amt,
                        source_month: Some(m),
                        source_date: Some(d),
                        method: "vm20".into(),
                        edition: "2026".into(),
                        execution_path: "cpu".into(),
                    });
                    bridges.push(ReportedBlockReserveBridge {
                        scenario_id: 0,
                        block_id: bid.into(),
                        month: m,
                        basis: basis.into(),
                        reported_block_total: amt,
                        overlays: Vec::new(),
                    });
                }
                totals.push(ReportedPortfolioReserveTotal {
                    scenario_id: 0,
                    month: m,
                    basis: basis.into(),
                    reported_portfolio_total: amt * 2.0,
                });
            }
        }
        let r_batch_1 =
            reconcile_reserve_coverage(&expected, &produced, &bridges, &totals, &np).unwrap();
        let (mut exp_rev, mut prod_rev, mut br_rev, mut tot_rev) = (
            expected.clone(),
            produced.clone(),
            bridges.clone(),
            totals.clone(),
        );
        exp_rev.reverse();
        prod_rev.reverse();
        br_rev.reverse();
        tot_rev.reverse();
        let r_batch_2 =
            reconcile_reserve_coverage(&exp_rev, &prod_rev, &br_rev, &tot_rev, &np).unwrap();
        assert_eq!(r_batch_1, r_batch_2);
        assert_eq!(
            serde_json::to_vec(&r_batch_1).unwrap(),
            serde_json::to_vec(&r_batch_2).unwrap()
        );
        assert_eq!(
            r_batch_1.cohort_bias.worst_record_id.as_deref(),
            Some("0:B0:2:gaap")
        );

        let table = ReserveCoverageBasisTable::new(vec!["stat", "gaap"]);
        let (mut ns_b1, mut ns_b0) = (
            ReserveCoverageInlineAccumulator::new(),
            ReserveCoverageInlineAccumulator::new(),
        );
        let (mut s_b1, mut s_b0) = (
            ReserveCoverageInlineAccumulator::new(),
            ReserveCoverageInlineAccumulator::new(),
        );
        for (ns_acc, s_acc, bid, pid) in [
            (&mut ns_b1, &mut s_b1, "B1", "P1"),
            (&mut ns_b0, &mut s_b0, "B0", "P0"),
        ] {
            for &m in &[10u32, 2u32] {
                let e_bm: Vec<_> = expected
                    .iter()
                    .filter(|u| u.block_id == bid && u.month == m)
                    .cloned()
                    .collect();
                let p_bm: Vec<_> = produced
                    .iter()
                    .filter(|o| o.block_id == bid && o.month == m)
                    .cloned()
                    .collect();
                let b_bm: Vec<_> = bridges
                    .iter()
                    .filter(|b| b.block_id == bid && b.month == m)
                    .cloned()
                    .collect();
                ns_acc.absorb_block_month(&e_bm, &p_bm, &b_bm, &np).unwrap();
                let e_refs: Vec<_> = e_bm
                    .iter()
                    .enumerate()
                    .map(|(i, e)| (i, ExpectedReserveRef::from(e)))
                    .collect();
                let p_refs: Vec<_> = p_bm
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (i, ProducedReserveRef::from(p)))
                    .collect();
                let mut part = ReserveCoverageChunkPartial::new(2);
                let mut scratch = ReserveCoveragePolicyScratch::with_slots(2);
                let mut row = [f64::NAN; 2];
                part.evaluate_policy(
                    0,
                    bid,
                    m,
                    pid,
                    Some(0),
                    &table,
                    &e_refs,
                    &p_refs,
                    Some(&mut row),
                    &mut scratch,
                )
                .unwrap();
                s_acc
                    .absorb_streamed_block_month(
                        0,
                        bid,
                        m,
                        &table,
                        vec![part],
                        &[(row[0], 1), (row[1], 1)],
                        &b_bm,
                        &np,
                    )
                    .unwrap();
            }
        }
        ns_b1.merge(ns_b0);
        s_b1.merge(s_b0);
        let r_inl_nonstream = ns_b1.finish(&tot_rev, &np).unwrap();
        let r_inl_stream = s_b1.finish(&tot_rev, &np).unwrap();
        assert_eq!(r_inl_stream, r_inl_nonstream);
        assert_eq!(
            r_inl_stream.cohort_bias.worst_record_id.as_deref(),
            Some("0:B0:2:gaap")
        );
        assert_eq!(
            r_inl_stream.cohort_bias.worst_record_id,
            r_batch_1.cohort_bias.worst_record_id
        );
    }

    #[test]
    fn portfolio_total_ties_are_input_order_invariant() {
        let np = NumericalPolicy::default_policy();
        let pt = |m, b: &str| ReportedPortfolioReserveTotal {
            scenario_id: 0,
            month: m,
            basis: b.into(),
            reported_portfolio_total: 5.0,
        };
        let totals = vec![pt(10, "stat"), pt(2, "stat"), pt(10, "gaap"), pt(2, "gaap")];
        let mut rev = totals.clone();
        rev.reverse();
        let b1 = reconcile_reserve_coverage(&[], &[], &[], &totals, &np).unwrap();
        let b2 = reconcile_reserve_coverage(&[], &[], &[], &rev, &np).unwrap();
        assert_eq!(b1, b2);
        assert_eq!(
            b1.cohort_bias.worst_record_id.as_deref(),
            Some("0:__portfolio__:2:gaap")
        );
        let i1 = ReserveCoverageInlineAccumulator::new()
            .finish(&totals, &np)
            .unwrap();
        let i2 = ReserveCoverageInlineAccumulator::new()
            .finish(&rev, &np)
            .unwrap();
        assert_eq!(i1, i2);
        assert_eq!(
            i1.cohort_bias.worst_record_id,
            b1.cohort_bias.worst_record_id
        );
    }

    #[test]
    fn fractional_bridge_overlay_permutation_is_invariant_across_all_paths() {
        let np = NumericalPolicy::default_policy();
        let d = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let exp = vec![ExpectedReserveUnit {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 2,
            policy_id: "P0".into(),
            basis: "stat".into(),
            expected_kind: ExpectedReserveKind::FreshValuation,
            expected_source_month: Some(2),
            expected_source_date: Some(d),
            expected_method: "vm20".into(),
            expected_edition: "2026".into(),
            expected_execution_path: "cpu".into(),
            exemption_reason: None,
            allow_zero: true,
            allow_negative: false,
        }];
        let prod = vec![ProducedReserveObservation {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 2,
            policy_id: "P0".into(),
            basis: "stat".into(),
            produced_kind: ProducedReserveKind::FreshValuation,
            amount: 100.0,
            source_month: Some(2),
            source_date: Some(d),
            method: "vm20".into(),
            edition: "2026".into(),
            execution_path: "cpu".into(),
        }];
        let mut overlays: Vec<AggregateOverlayItem> = [1.0, 0.1, 0.1, 0.1]
            .into_iter()
            .enumerate()
            .map(|(i, amount)| AggregateOverlayItem {
                kind: AggregateOverlayKind::Adjustment,
                item_id: format!("ov{i}"),
                amount,
            })
            .collect();
        let br_fwd = vec![ReportedBlockReserveBridge {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 2,
            basis: "stat".into(),
            reported_block_total: 101.3,
            overlays: overlays.clone(),
        }];
        overlays.reverse();
        let br_rev = vec![ReportedBlockReserveBridge {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 2,
            basis: "stat".into(),
            reported_block_total: 101.3,
            overlays,
        }];
        let totals = vec![ReportedPortfolioReserveTotal {
            scenario_id: 0,
            month: 2,
            basis: "stat".into(),
            reported_portfolio_total: 101.3,
        }];

        // Batch path.
        let bf = reconcile_reserve_coverage(&exp, &prod, &br_fwd, &totals, &np).unwrap();
        let br = reconcile_reserve_coverage(&exp, &prod, &br_rev, &totals, &np).unwrap();
        assert_eq!(bf.total_exception_count, 0);
        assert_eq!(br.total_exception_count, 0);
        assert_eq!(bf.basis_scopes[0].aggregate_adjustments, 1.3);
        assert_eq!(
            serde_json::to_vec(&bf).unwrap(),
            serde_json::to_vec(&br).unwrap()
        );

        // Non-streamed inline path.
        let mut nsf = ReserveCoverageInlineAccumulator::new();
        nsf.absorb_block_month(&exp, &prod, &br_fwd, &np).unwrap();
        let mut nsr = ReserveCoverageInlineAccumulator::new();
        nsr.absorb_block_month(&exp, &prod, &br_rev, &np).unwrap();
        let nsf = nsf.finish(&totals, &np).unwrap();
        let nsr = nsr.finish(&totals, &np).unwrap();
        assert_eq!(nsf.total_exception_count, 0);
        assert_eq!(
            serde_json::to_vec(&nsf).unwrap(),
            serde_json::to_vec(&nsr).unwrap()
        );

        // Streamed inline path.
        let table = ReserveCoverageBasisTable::new(vec!["stat"]);
        let run_streamed = |br: &[ReportedBlockReserveBridge]| {
            let mut part = ReserveCoverageChunkPartial::new(1);
            let mut scratch = ReserveCoveragePolicyScratch::with_slots(1);
            let mut row = [0.0_f64; 1];
            let e_refs = [(0usize, ExpectedReserveRef::from(&exp[0]))];
            let p_refs = [(0usize, ProducedReserveRef::from(&prod[0]))];
            part.evaluate_policy(
                0,
                "B0",
                2,
                "P0",
                Some(0),
                &table,
                &e_refs,
                &p_refs,
                Some(&mut row),
                &mut scratch,
            )
            .unwrap();
            let mut acc = ReserveCoverageInlineAccumulator::new();
            acc.absorb_streamed_block_month(
                0,
                "B0",
                2,
                &table,
                vec![part],
                &[(row[0], 1)],
                br,
                &np,
            )
            .unwrap();
            acc.finish(&totals, &np).unwrap()
        };
        let sf = run_streamed(&br_fwd);
        let sr = run_streamed(&br_rev);
        assert_eq!(sf.total_exception_count, 0);
        assert_eq!(sf, nsf);
        assert_eq!(
            serde_json::to_vec(&sf).unwrap(),
            serde_json::to_vec(&sr).unwrap()
        );
    }

    #[test]
    fn merge_scenario_reserve_coverage_reports_sorts_and_truncates_canonically() {
        let np = NumericalPolicy::default_policy();
        let d = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let make = |sid: usize, n: usize| {
            let exp: Vec<_> = (0..n)
                .map(|i| ExpectedReserveUnit {
                    scenario_id: sid,
                    block_id: "B0".into(),
                    month: 1,
                    policy_id: format!("P{i:03}"),
                    basis: "stat".into(),
                    expected_kind: ExpectedReserveKind::FreshValuation,
                    expected_source_month: Some(1),
                    expected_source_date: Some(d),
                    expected_method: "vm20".into(),
                    expected_edition: "2026".into(),
                    expected_execution_path: "cpu".into(),
                    exemption_reason: None,
                    allow_zero: true,
                    allow_negative: false,
                })
                .collect();
            reconcile_reserve_coverage(&exp, &[], &[], &[], &np).unwrap()
        };
        let r0 = make(0, 200);
        let r1 = make(1, 200);
        let m_rev = merge_scenario_reserve_coverage_reports(&[&r1, &r0], &np).unwrap();
        let m_fwd = merge_scenario_reserve_coverage_reports(&[&r0, &r1], &np).unwrap();
        // 200 missing policy reserves + 1 missing basis per scenario = 402 total.
        assert_eq!(m_rev.total_exception_count, 402);
        assert!(m_rev.exceptions_truncated);
        assert_eq!(
            m_rev.exceptions.len(),
            MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS
        );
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
        let m_trunc = merge_scenario_reserve_coverage_reports(&[&r1, &r0_big], &np).unwrap();
        assert!(m_trunc.exceptions_truncated);
        assert_eq!(
            m_trunc.exceptions.len(),
            MAX_STORED_RESERVE_COVERAGE_EXCEPTIONS
        );
        assert_eq!(
            m_trunc.first_differing_event.as_ref().unwrap().scenario_id,
            0
        );
    }
}
