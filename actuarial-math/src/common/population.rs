//! Policy Population & Termination Reconciliation (`spec/population-reconciliation/`, `#633`).
//!
//! Verifies policy-month exposure conservation (`POP-01`), structural invariants
//! including continuity, fractional survivor eligibility, no double termination,
//! and post-exit cash-flow boundaries (`POP-02`), and strictly non-netting
//! multi-scope rollups across block-months, blocks, scenarios, and portfolio
//! totals integrated with `#642` [`NumericalPolicy`] (`POP-03`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::policy_month::conventions::INFORCE_FLOOR;

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::{
    CohortBiasAccumulator, CohortBiasSummary, DeterministicPointOutcome, DeterministicRule,
    ExactF64Sum, NumericalPolicy, check_consistent_policy_hashes, compare_deterministic_value,
    compare_exact_count, copy_str_reuse, evaluate_cohort_bias_by, merge_cohort_bias_summaries,
};

/// Required evidence key registered in `EvidenceBag` for `POP-01..03`.
pub const POPULATION_EVIDENCE_KEY: &str = "population_reconciliation";
/// Default cohort identifier passed to [`super::numerical::evaluate_cohort_bias`] for `POP-03`.
pub const POPULATION_COHORT_ID: &str = "population_eom_inforce";
/// Metric identifier in [`NumericalPolicy`] used for continuous exposure checks.
pub const INFORCE_EXPOSURE_METRIC_ID: &str = "inforce_exposure";
/// Metric identifier in [`NumericalPolicy`] used for discrete contract counts.
pub const POLICY_COUNT_METRIC_ID: &str = "policy_count";
/// Maximum detailed exceptions serialized inline on [`PopulationVerificationReport`].
pub const MAX_STORED_POPULATION_EXCEPTIONS: usize = 256;

/// Product decrement ordering within a policy month (`POP-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecrementTiming {
    /// `deaths = avail * q_m`, `lapses = (avail - deaths) * w_m`.
    DeathBeforeLapse,
    /// `lapses = avail * w_m`, `deaths = (avail - lapses) * q_m`.
    LapseBeforeDeath,
    /// Explicit mutually exclusive exits (`explicit_deaths`, `explicit_lapses`).
    ExplicitCounts,
}

/// Named non-mortality/non-lapse/non-maturity termination cause (`POP-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OtherExitKind {
    LapseBeforeCycle,
    Overloan,
    StepError,
    ContractExpired,
    Other,
}

/// Authorized population adjustment category disclosed before aggregation (`POP-01`, `POP-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PopulationAdjustmentKind {
    FloorRetirement,
    DeclaredRounding,
}

/// Classification of cash flows touching an exited policy unit (`POP-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostExitCashFlowKind {
    None,
    ContractualSettlement,
    NewActiveCashFlow,
}

/// Aggregation hierarchy level in [`PopulationScopeSummary`] (`POP-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PopulationScopeKind {
    BlockMonth,
    Block,
    Scenario,
    Portfolio,
}

/// Observed population movement record for one policy/unit in one projection month.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyMonthPopulationObservation {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub policy_id: String,
    pub product_family: String,
    pub timing: DecrementTiming,
    pub is_anniversary: bool,
    pub is_issue_month: bool,
    pub bom_inforce: f64,
    pub entries: f64,
    pub reinstatements: f64,
    pub mortality_rate: f64,
    pub lapse_rate: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_deaths: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_lapses: Option<f64>,
    pub maturities: f64,
    pub other_exits: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_exit_kind: Option<OtherExitKind>,
    pub adjustment: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjustment_kind: Option<PopulationAdjustmentKind>,
    pub observed_eom_inforce: f64,
    pub bom_active_contracts: u64,
    pub entry_contracts: u64,
    pub reinstatement_contracts: u64,
    pub terminated_contracts: u64,
    pub eom_active_contracts: u64,
    pub has_exit_settlement_flow: bool,
    pub post_exit_cash_flow_kind: PostExitCashFlowKind,
    pub post_exit_active_flow_amount: f64,
}

/// Borrowed zero-allocation view of one policy-month population observation (`#790`).
#[derive(Debug, Clone, Copy)]
pub struct PopulationRecordView<'a> {
    pub scenario_id: usize,
    pub block_id: &'a str,
    pub month: u32,
    pub policy_id: &'a str,
    pub product_family: &'a str,
    pub timing: DecrementTiming,
    pub is_anniversary: bool,
    pub is_issue_month: bool,
    pub bom_inforce: f64,
    pub entries: f64,
    pub reinstatements: f64,
    pub mortality_rate: f64,
    pub lapse_rate: f64,
    pub explicit_deaths: Option<f64>,
    pub explicit_lapses: Option<f64>,
    pub maturities: f64,
    pub other_exits: f64,
    pub other_exit_kind: Option<OtherExitKind>,
    pub adjustment: f64,
    pub adjustment_kind: Option<PopulationAdjustmentKind>,
    pub observed_eom_inforce: f64,
    pub bom_active_contracts: u64,
    pub entry_contracts: u64,
    pub reinstatement_contracts: u64,
    pub terminated_contracts: u64,
    pub eom_active_contracts: u64,
    pub has_exit_settlement_flow: bool,
    pub post_exit_cash_flow_kind: PostExitCashFlowKind,
    pub post_exit_active_flow_amount: f64,
}

impl PolicyMonthPopulationObservation {
    /// Borrow this observation as a [`PopulationRecordView`] without allocating.
    pub fn view(&self) -> PopulationRecordView<'_> {
        PopulationRecordView {
            scenario_id: self.scenario_id,
            block_id: &self.block_id,
            month: self.month,
            policy_id: &self.policy_id,
            product_family: &self.product_family,
            timing: self.timing,
            is_anniversary: self.is_anniversary,
            is_issue_month: self.is_issue_month,
            bom_inforce: self.bom_inforce,
            entries: self.entries,
            reinstatements: self.reinstatements,
            mortality_rate: self.mortality_rate,
            lapse_rate: self.lapse_rate,
            explicit_deaths: self.explicit_deaths,
            explicit_lapses: self.explicit_lapses,
            maturities: self.maturities,
            other_exits: self.other_exits,
            other_exit_kind: self.other_exit_kind,
            adjustment: self.adjustment,
            adjustment_kind: self.adjustment_kind,
            observed_eom_inforce: self.observed_eom_inforce,
            bom_active_contracts: self.bom_active_contracts,
            entry_contracts: self.entry_contracts,
            reinstatement_contracts: self.reinstatement_contracts,
            terminated_contracts: self.terminated_contracts,
            eom_active_contracts: self.eom_active_contracts,
            has_exit_settlement_flow: self.has_exit_settlement_flow,
            post_exit_cash_flow_kind: self.post_exit_cash_flow_kind,
            post_exit_active_flow_amount: self.post_exit_active_flow_amount,
        }
    }
}

impl PopulationRecordView<'_> {
    /// Materialize an owned [`PolicyMonthPopulationObservation`] (used for `FullAudit` and audit selections).
    pub fn to_observation(&self) -> PolicyMonthPopulationObservation {
        PolicyMonthPopulationObservation {
            scenario_id: self.scenario_id,
            block_id: self.block_id.to_string(),
            month: self.month,
            policy_id: self.policy_id.to_string(),
            product_family: self.product_family.to_string(),
            timing: self.timing,
            is_anniversary: self.is_anniversary,
            is_issue_month: self.is_issue_month,
            bom_inforce: self.bom_inforce,
            entries: self.entries,
            reinstatements: self.reinstatements,
            mortality_rate: self.mortality_rate,
            lapse_rate: self.lapse_rate,
            explicit_deaths: self.explicit_deaths,
            explicit_lapses: self.explicit_lapses,
            maturities: self.maturities,
            other_exits: self.other_exits,
            other_exit_kind: self.other_exit_kind,
            adjustment: self.adjustment,
            adjustment_kind: self.adjustment_kind,
            observed_eom_inforce: self.observed_eom_inforce,
            bom_active_contracts: self.bom_active_contracts,
            entry_contracts: self.entry_contracts,
            reinstatement_contracts: self.reinstatement_contracts,
            terminated_contracts: self.terminated_contracts,
            eom_active_contracts: self.eom_active_contracts,
            has_exit_settlement_flow: self.has_exit_settlement_flow,
            post_exit_cash_flow_kind: self.post_exit_cash_flow_kind,
            post_exit_active_flow_amount: self.post_exit_active_flow_amount,
        }
    }
}

/// Last valid policy-month continuity state carried across projection months (`#812`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopulationValidState {
    pub month: u32,
    pub eom: f64,
    pub was_terminated: bool,
}

/// Per-policy sequencing and continuity cursor carried across projection months (`#790`, `#812`).
///
/// Tracks `last_seen_month` independently from `last_valid` so invalid (non-finite,
/// negative, or out-of-range) observations advance month sequencing without erasing
/// valid continuity history or causing false interior-month gaps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopulationCursor {
    pub last_seen_month: u32,
    pub last_valid: Option<PopulationValidState>,
}

/// Named reconciliation failure categories (`POP-01..03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PopulationExceptionKind {
    NonFiniteValue,
    NegativeExposure,
    OutOfBoundsProbability,
    ExitsExceedAvailable,
    UnbalancedConservation,
    ContractCountMismatch,
    ContinuityBreak,
    DoubleTermination,
    PrematureFloorRetirement,
    UnauthorizedAdjustment,
    PostExitActiveCashFlow,
    BlockRollupMismatch,
    DuplicatePolicyMonth,
    MissingInteriorMonth,
}

/// Structured exception entry retained on [`PopulationVerificationReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PopulationException {
    pub control_id: String,
    pub kind: PopulationExceptionKind,
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<f64>,
    pub abs_residual: f64,
    pub detail: String,
}

/// Block-month totals reported by the execution engine for `POP-03` rollup checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportedBlockMonthTotals {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub reported_policy_count: usize,
    pub reported_total_eom_inforce: f64,
}

/// Non-netting population summary at block-month, block, scenario, or portfolio scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PopulationScopeSummary {
    pub scope_kind: PopulationScopeKind,
    pub scope_id: String,
    pub policy_month_count: usize,
    pub bom_inforce_sum: f64,
    pub entries_sum: f64,
    pub reinstatements_sum: f64,
    pub deaths_sum: f64,
    pub lapses_sum: f64,
    pub maturities_sum: f64,
    pub other_exits_sum: f64,
    pub adjustment_sum: f64,
    pub expected_eom_sum: f64,
    pub observed_eom_sum: f64,
    pub bom_active_contracts_sum: u64,
    pub terminated_contracts_sum: u64,
    pub eom_active_contracts_sum: u64,
    /// Strictly unsigned sum of exception magnitudes; errors of opposite sign never net.
    pub unauthorized_residual_abs_sum: f64,
    pub exception_count: usize,
}

impl PopulationScopeSummary {
    fn new(scope_kind: PopulationScopeKind, scope_id: String) -> Self {
        Self {
            scope_kind,
            scope_id,
            policy_month_count: 0,
            bom_inforce_sum: 0.0,
            entries_sum: 0.0,
            reinstatements_sum: 0.0,
            deaths_sum: 0.0,
            lapses_sum: 0.0,
            maturities_sum: 0.0,
            other_exits_sum: 0.0,
            adjustment_sum: 0.0,
            expected_eom_sum: 0.0,
            observed_eom_sum: 0.0,
            bom_active_contracts_sum: 0,
            terminated_contracts_sum: 0,
            eom_active_contracts_sum: 0,
            unauthorized_residual_abs_sum: 0.0,
            exception_count: 0,
        }
    }

    fn add_from(&mut self, other: &Self) {
        self.policy_month_count += other.policy_month_count;
        self.bom_inforce_sum += other.bom_inforce_sum;
        self.entries_sum += other.entries_sum;
        self.reinstatements_sum += other.reinstatements_sum;
        self.deaths_sum += other.deaths_sum;
        self.lapses_sum += other.lapses_sum;
        self.maturities_sum += other.maturities_sum;
        self.other_exits_sum += other.other_exits_sum;
        self.adjustment_sum += other.adjustment_sum;
        self.expected_eom_sum += other.expected_eom_sum;
        self.observed_eom_sum += other.observed_eom_sum;
        self.bom_active_contracts_sum += other.bom_active_contracts_sum;
        self.terminated_contracts_sum += other.terminated_contracts_sum;
        self.eom_active_contracts_sum += other.eom_active_contracts_sum;
        self.unauthorized_residual_abs_sum += other.unauthorized_residual_abs_sum;
        self.exception_count += other.exception_count;
    }

    fn add_flows(&mut self, obs: PopulationRecordView<'_>, deaths: f64, lapses: f64, exp_eom: f64) {
        self.policy_month_count += 1;
        self.bom_inforce_sum += obs.bom_inforce;
        self.entries_sum += obs.entries;
        self.reinstatements_sum += obs.reinstatements;
        self.deaths_sum += deaths;
        self.lapses_sum += lapses;
        self.maturities_sum += obs.maturities;
        self.other_exits_sum += obs.other_exits;
        self.adjustment_sum += obs.adjustment;
        self.expected_eom_sum += exp_eom;
        self.observed_eom_sum += obs.observed_eom_inforce;
        self.bom_active_contracts_sum += obs.bom_active_contracts;
        self.terminated_contracts_sum += obs.terminated_contracts;
        self.eom_active_contracts_sum += obs.eom_active_contracts;
    }

    fn add_exception(&mut self, abs_residual: f64) {
        self.exception_count += 1;
        if abs_residual.is_finite() {
            self.unauthorized_residual_abs_sum += abs_residual.abs();
        }
    }
}

/// Complete verification artifact stored on [`super::manifest::RunManifest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PopulationVerificationReport {
    pub numerical_policy_hash: String,
    pub portfolio: PopulationScopeSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scenarios: Vec<PopulationScopeSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<PopulationScopeSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_months: Vec<PopulationScopeSummary>,
    pub cohort_bias: CohortBiasSummary,
    pub contractual_settlement_count: usize,
    pub total_exception_count: usize,
    pub exceptions_truncated: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exception_counts_by_kind: BTreeMap<PopulationExceptionKind, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<PopulationException>,
    /// Earliest retained exception in canonical `pop_exception_sort_key` order (`exceptions.first()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_differing_event: Option<PopulationException>,
    pub pop01_passed: bool,
    pub pop02_passed: bool,
    pub pop03_passed: bool,
}

impl PopulationVerificationReport {
    #[inline]
    pub fn all_passed(&self) -> bool {
        self.pop01_passed && self.pop02_passed && self.pop03_passed
    }
}

#[derive(Clone, Copy)]
struct ExceptionSite<'a> {
    scenario_id: usize,
    block_id: &'a str,
    month: u32,
    policy_id: Option<&'a str>,
}

impl<'a> ExceptionSite<'a> {
    fn policy(obs: PopulationRecordView<'a>) -> Self {
        Self {
            scenario_id: obs.scenario_id,
            block_id: obs.block_id,
            month: obs.month,
            policy_id: Some(obs.policy_id),
        }
    }

    fn block_month(scenario_id: usize, block_id: &'a str, month: u32) -> Self {
        Self {
            scenario_id,
            block_id,
            month,
            policy_id: None,
        }
    }
}

trait PopulationSink {
    fn flag(
        &mut self,
        site: ExceptionSite<'_>,
        control_id: &str,
        kind: PopulationExceptionKind,
        expected_observed_mag: (Option<f64>, Option<f64>, f64),
        detail: String,
    );
    fn add_flows(&mut self, obs: PopulationRecordView<'_>, deaths: f64, lapses: f64, exp_eom: f64);
    fn record_bias(&mut self, obs: PopulationRecordView<'_>, exp_eom: f64, passed: bool);
    fn inc_settlement(&mut self);
}

#[derive(Debug, Clone, Default)]
struct PopExceptionCounters {
    total_exception_count: usize,
    exceptions_truncated: bool,
    exception_counts_by_kind: BTreeMap<PopulationExceptionKind, usize>,
    pop01_exceptions: usize,
    pop02_exceptions: usize,
    pop03_exceptions: usize,
    exceptions: Vec<PopulationException>,
}

impl PopExceptionCounters {
    fn push(&mut self, exc: PopulationException) {
        self.total_exception_count += 1;
        *self.exception_counts_by_kind.entry(exc.kind).or_insert(0) += 1;
        match exc.control_id.as_str() {
            "POP-01" => self.pop01_exceptions += 1,
            "POP-02" => self.pop02_exceptions += 1,
            "POP-03" => self.pop03_exceptions += 1,
            _ => {}
        }
        self.exceptions.push(exc);
        trim_exceptions(
            &mut self.exceptions,
            &mut self.exceptions_truncated,
            MAX_STORED_POPULATION_EXCEPTIONS * 2,
        );
    }

    fn merge(&mut self, other: Self) {
        self.total_exception_count += other.total_exception_count;
        self.exceptions_truncated |= other.exceptions_truncated;
        self.pop01_exceptions += other.pop01_exceptions;
        self.pop02_exceptions += other.pop02_exceptions;
        self.pop03_exceptions += other.pop03_exceptions;
        for (k, v) in other.exception_counts_by_kind {
            *self.exception_counts_by_kind.entry(k).or_insert(0) += v;
        }
        self.exceptions.extend(other.exceptions);
        trim_exceptions(
            &mut self.exceptions,
            &mut self.exceptions_truncated,
            MAX_STORED_POPULATION_EXCEPTIONS * 2,
        );
    }

    fn finalize(&mut self) -> Option<PopulationException> {
        if !self.exceptions.is_empty() {
            self.exceptions
                .sort_by(|a, b| pop_exception_sort_key(a).cmp(&pop_exception_sort_key(b)));
            if self.exceptions.len() > MAX_STORED_POPULATION_EXCEPTIONS {
                self.exceptions.truncate(MAX_STORED_POPULATION_EXCEPTIONS);
                self.exceptions_truncated = true;
            }
        }
        self.exceptions.first().cloned()
    }
}

fn pop_exception_sort_key(e: &PopulationException) -> impl Ord + '_ {
    (
        e.policy_id.is_none(),
        e.scenario_id,
        e.block_id.as_str(),
        e.policy_id.as_deref().unwrap_or(""),
        e.month,
        e.kind,
        e.control_id.as_str(),
        e.detail.as_str(),
    )
}

fn trim_exceptions(excs: &mut Vec<PopulationException>, truncated: &mut bool, limit: usize) {
    if excs.len() > limit {
        excs.sort_by(|a, b| pop_exception_sort_key(a).cmp(&pop_exception_sort_key(b)));
        excs.truncate(MAX_STORED_POPULATION_EXCEPTIONS);
        *truncated = true;
    }
}

fn mk_exception(
    site: ExceptionSite<'_>,
    control_id: &str,
    kind: PopulationExceptionKind,
    expected: Option<f64>,
    observed: Option<f64>,
    mag: f64,
    detail: String,
) -> PopulationException {
    PopulationException {
        control_id: control_id.to_string(),
        kind,
        scenario_id: site.scenario_id,
        block_id: site.block_id.to_string(),
        month: site.month,
        policy_id: site.policy_id.map(str::to_string),
        expected,
        observed,
        abs_residual: mag,
        detail,
    }
}

struct ReconcileAcc<'a> {
    portfolio: PopulationScopeSummary,
    scenarios: BTreeMap<usize, PopulationScopeSummary>,
    blocks: BTreeMap<(usize, &'a str), PopulationScopeSummary>,
    block_months: BTreeMap<(usize, &'a str, u32), PopulationScopeSummary>,
    excs: PopExceptionCounters,
}

impl<'a> ReconcileAcc<'a> {
    fn new() -> Self {
        use PopulationScopeKind::Portfolio;
        Self {
            portfolio: PopulationScopeSummary::new(Portfolio, "portfolio".to_string()),
            scenarios: BTreeMap::new(),
            blocks: BTreeMap::new(),
            block_months: BTreeMap::new(),
            excs: PopExceptionCounters::default(),
        }
    }

    fn ensure_scopes(&mut self, scenario_id: usize, block_id: &'a str, month: u32) {
        use PopulationScopeKind::{Block, BlockMonth, Scenario};
        self.scenarios
            .entry(scenario_id)
            .or_insert_with(|| PopulationScopeSummary::new(Scenario, scenario_id.to_string()));
        self.blocks
            .entry((scenario_id, block_id))
            .or_insert_with(|| {
                PopulationScopeSummary::new(Block, format!("{scenario_id}:{block_id}"))
            });
        self.block_months
            .entry((scenario_id, block_id, month))
            .or_insert_with(|| {
                PopulationScopeSummary::new(BlockMonth, format!("{scenario_id}:{block_id}:{month}"))
            });
    }

    fn flag(
        &mut self,
        site: ExceptionSite<'a>,
        control_id: &str,
        kind: PopulationExceptionKind,
        expected_observed_mag: (Option<f64>, Option<f64>, f64),
        detail: String,
    ) {
        self.ensure_scopes(site.scenario_id, site.block_id, site.month);
        self.flag_existing(site, control_id, kind, expected_observed_mag, detail);
    }

    fn flag_existing(
        &mut self,
        site: ExceptionSite<'a>,
        control_id: &str,
        kind: PopulationExceptionKind,
        expected_observed_mag: (Option<f64>, Option<f64>, f64),
        detail: String,
    ) {
        let (expected, observed, abs_residual) = expected_observed_mag;
        let mag = if abs_residual.is_finite() {
            abs_residual.abs()
        } else {
            0.0
        };
        self.portfolio.add_exception(mag);
        if let Some(s) = self.scenarios.get_mut(&site.scenario_id) {
            s.add_exception(mag);
        }
        if let Some(b) = self.blocks.get_mut(&(site.scenario_id, site.block_id)) {
            b.add_exception(mag);
        }
        if let Some(bm) = self
            .block_months
            .get_mut(&(site.scenario_id, site.block_id, site.month))
        {
            bm.add_exception(mag);
        }
        self.excs.push(mk_exception(
            site, control_id, kind, expected, observed, mag, detail,
        ));
    }
}

struct BatchSink<'r, 'a> {
    acc: &'r mut ReconcileAcc<'a>,
    idx: usize,
    key: (usize, &'a str, u32),
    policy_id: &'a str,
    bias_records: &'r mut Vec<(usize, f64, f64, bool)>,
    contractual_settlement_count: &'r mut usize,
}

impl PopulationSink for BatchSink<'_, '_> {
    fn flag(
        &mut self,
        site: ExceptionSite<'_>,
        control_id: &str,
        kind: PopulationExceptionKind,
        expected_observed_mag: (Option<f64>, Option<f64>, f64),
        detail: String,
    ) {
        let fixed = ExceptionSite {
            scenario_id: self.key.0,
            block_id: self.key.1,
            month: self.key.2,
            policy_id: site.policy_id.map(|_| self.policy_id),
        };
        self.acc
            .flag_existing(fixed, control_id, kind, expected_observed_mag, detail);
    }

    fn add_flows(&mut self, obs: PopulationRecordView<'_>, deaths: f64, lapses: f64, exp_eom: f64) {
        self.acc.portfolio.add_flows(obs, deaths, lapses, exp_eom);
        if let Some(s) = self.acc.scenarios.get_mut(&self.key.0) {
            s.add_flows(obs, deaths, lapses, exp_eom);
        }
        if let Some(b) = self.acc.blocks.get_mut(&(self.key.0, self.key.1)) {
            b.add_flows(obs, deaths, lapses, exp_eom);
        }
        if let Some(bm) = self.acc.block_months.get_mut(&self.key) {
            bm.add_flows(obs, deaths, lapses, exp_eom);
        }
    }

    fn record_bias(&mut self, obs: PopulationRecordView<'_>, exp_eom: f64, passed: bool) {
        self.bias_records
            .push((self.idx, exp_eom, obs.observed_eom_inforce, passed));
    }

    fn inc_settlement(&mut self) {
        *self.contractual_settlement_count += 1;
    }
}

fn check_finite_and_bounds<S: PopulationSink>(obs: PopulationRecordView<'_>, acc: &mut S) -> bool {
    use PopulationExceptionKind as K;
    let site = ExceptionSite::policy(obs);
    let all_floats = [
        ("bom_inforce", obs.bom_inforce),
        ("entries", obs.entries),
        ("reinstatements", obs.reinstatements),
        ("mortality_rate", obs.mortality_rate),
        ("lapse_rate", obs.lapse_rate),
        ("maturities", obs.maturities),
        ("other_exits", obs.other_exits),
        ("adjustment", obs.adjustment),
        ("observed_eom_inforce", obs.observed_eom_inforce),
        (
            "post_exit_active_flow_amount",
            obs.post_exit_active_flow_amount,
        ),
        ("explicit_deaths", obs.explicit_deaths.unwrap_or(0.0)),
        ("explicit_lapses", obs.explicit_lapses.unwrap_or(0.0)),
    ];
    for (name, val) in all_floats {
        if !val.is_finite() {
            let msg = format!("non-finite {name} on {}", obs.policy_id);
            acc.flag(site, "POP-02", K::NonFiniteValue, (None, None, 0.0), msg);
            return false;
        }
    }

    let mut ok = true;
    for (name, val) in [
        ("bom_inforce", obs.bom_inforce),
        ("entries", obs.entries),
        ("reinstatements", obs.reinstatements),
        ("maturities", obs.maturities),
        ("other_exits", obs.other_exits),
        ("observed_eom_inforce", obs.observed_eom_inforce),
        ("explicit_deaths", obs.explicit_deaths.unwrap_or(0.0)),
        ("explicit_lapses", obs.explicit_lapses.unwrap_or(0.0)),
    ] {
        if val < 0.0 {
            ok = false;
            let msg = format!("negative {name}={val} on {}", obs.policy_id);
            acc.flag(
                site,
                "POP-02",
                K::NegativeExposure,
                (Some(0.0), Some(val), val.abs()),
                msg,
            );
        }
    }
    for (name, rate) in [
        ("mortality_rate", obs.mortality_rate),
        ("lapse_rate", obs.lapse_rate),
    ] {
        if !(0.0..=1.0).contains(&rate) {
            ok = false;
            let mag = if rate < 0.0 { rate.abs() } else { rate - 1.0 };
            let msg = format!("out-of-bounds {name}={rate} on {}", obs.policy_id);
            acc.flag(
                site,
                "POP-02",
                K::OutOfBoundsProbability,
                (None, Some(rate), mag),
                msg,
            );
        }
    }
    ok
}

fn compute_decrement_exits(obs: PopulationRecordView<'_>) -> (f64, f64) {
    let avail = obs.bom_inforce + obs.entries + obs.reinstatements;
    match obs.timing {
        DecrementTiming::DeathBeforeLapse => {
            let deaths = avail * obs.mortality_rate;
            let lapses = (avail - deaths) * obs.lapse_rate;
            (deaths, lapses)
        }
        DecrementTiming::LapseBeforeDeath => {
            let lapses = avail * obs.lapse_rate;
            let deaths = (avail - lapses) * obs.mortality_rate;
            (deaths, lapses)
        }
        DecrementTiming::ExplicitCounts => (
            obs.explicit_deaths.unwrap_or(0.0),
            obs.explicit_lapses.unwrap_or(0.0),
        ),
    }
}

fn validate_adjustments<S: PopulationSink>(
    obs: PopulationRecordView<'_>,
    post_exits: f64,
    avail_tol: f64,
    inforce_rule: &DeterministicRule,
    acc: &mut S,
) {
    use PopulationAdjustmentKind as A;
    use PopulationExceptionKind as K;
    let site = ExceptionSite::policy(obs);
    if obs.adjustment != 0.0 && obs.adjustment_kind.is_none() {
        let msg = format!(
            "undisclosed non-zero adjustment ({:.12}) on {}",
            obs.adjustment, obs.policy_id
        );
        acc.flag(
            site,
            "POP-01",
            K::UnauthorizedAdjustment,
            (Some(0.0), Some(obs.adjustment), obs.adjustment.abs()),
            msg,
        );
    }
    match obs.adjustment_kind {
        Some(A::FloorRetirement) if post_exits >= INFORCE_FLOOR => {
            let msg = format!(
                "premature floor retirement at {post_exits:.12e} >= {INFORCE_FLOOR:.1e} on {}",
                obs.policy_id
            );
            acc.flag(
                site,
                "POP-02",
                K::PrematureFloorRetirement,
                (Some(post_exits), Some(0.0), post_exits),
                msg,
            );
        }
        Some(A::FloorRetirement)
            if (obs.adjustment + post_exits).abs()
                > inforce_rule.effective_tolerance(post_exits) =>
        {
            let msg = format!(
                "floor retirement adjustment ({:.12e}) != -{post_exits:.12e}",
                obs.adjustment
            );
            acc.flag(
                site,
                "POP-01",
                K::UnauthorizedAdjustment,
                (
                    Some(-post_exits),
                    Some(obs.adjustment),
                    (obs.adjustment + post_exits).abs(),
                ),
                msg,
            );
        }
        Some(A::DeclaredRounding) if obs.adjustment.abs() > avail_tol => {
            let msg = format!(
                "declared rounding ({:.12e}) exceeds tol ({avail_tol:.12e})",
                obs.adjustment
            );
            acc.flag(
                site,
                "POP-01",
                K::UnauthorizedAdjustment,
                (Some(0.0), Some(obs.adjustment), obs.adjustment.abs()),
                msg,
            );
        }
        Some(A::FloorRetirement | A::DeclaredRounding) | None => {}
    }
}

fn validate_contracts<S: PopulationSink>(obs: PopulationRecordView<'_>, acc: &mut S) {
    use PopulationExceptionKind as K;
    let site = ExceptionSite::policy(obs);
    let avail_c = obs.bom_active_contracts + obs.entry_contracts + obs.reinstatement_contracts;
    if obs.terminated_contracts > avail_c {
        let extra = (obs.terminated_contracts - avail_c) as f64;
        let msg = format!(
            "terminated_contracts ({}) > available ({avail_c}) on {}",
            obs.terminated_contracts, obs.policy_id
        );
        acc.flag(
            site,
            "POP-02",
            K::DoubleTermination,
            (
                Some(avail_c as f64),
                Some(obs.terminated_contracts as f64),
                extra,
            ),
            msg,
        );
    } else {
        let expected_c = avail_c - obs.terminated_contracts;
        if !compare_exact_count(expected_c, obs.eom_active_contracts).is_passed() {
            let diff = expected_c.abs_diff(obs.eom_active_contracts) as f64;
            let msg = format!(
                "contract count mismatch on {}: expected={expected_c}, observed={}",
                obs.policy_id, obs.eom_active_contracts
            );
            acc.flag(
                site,
                "POP-01",
                K::ContractCountMismatch,
                (
                    Some(expected_c as f64),
                    Some(obs.eom_active_contracts as f64),
                    diff,
                ),
                msg,
            );
        }
    }
    let bom_mismatch = (obs.bom_inforce >= INFORCE_FLOOR) != (obs.bom_active_contracts > 0);
    let eom_mismatch =
        (obs.observed_eom_inforce >= INFORCE_FLOOR) != (obs.eom_active_contracts > 0);
    if bom_mismatch || eom_mismatch {
        let msg = format!(
            "active contract count inconsistent with INFORCE_FLOOR on {}",
            obs.policy_id
        );
        acc.flag(
            site,
            "POP-01",
            K::ContractCountMismatch,
            (None, None, 1.0),
            msg,
        );
    }
}

/// Reconcile policy-month population movements, invariants, and block/scenario/portfolio
/// rollups against `numerical_policy` (`spec/population-reconciliation/`, `#633`).
pub fn reconcile_population(
    observations: &[PolicyMonthPopulationObservation],
    reported: &[ReportedBlockMonthTotals],
    numerical_policy: &NumericalPolicy,
) -> Result<PopulationVerificationReport, String> {
    reconcile_population_impl(observations, reported, numerical_policy)
}

fn check_policy_month<S: PopulationSink>(
    obs: PopulationRecordView<'_>,
    prev: Option<PopulationCursor>,
    inforce_rule: &DeterministicRule,
    sink: &mut S,
) -> Result<PopulationCursor, String> {
    use PopulationExceptionKind as K;
    let site = ExceptionSite::policy(obs);
    if let Some(prev) = prev {
        if obs.month < prev.last_seen_month {
            return Err(format!(
                "non-monotonic population observation on {}: month {} after {} (chronological stream required)",
                obs.policy_id, obs.month, prev.last_seen_month
            ));
        }
        if obs.month == prev.last_seen_month {
            let msg = format!(
                "duplicate policy-month observation on {} at m{}",
                obs.policy_id, obs.month
            );
            sink.flag(
                site,
                "POP-02",
                K::DuplicatePolicyMonth,
                (Some(1.0), Some(2.0), 0.0),
                msg,
            );
        } else if obs.month - prev.last_seen_month > 1 {
            let expected_month = prev.last_seen_month + 1;
            let msg = format!(
                "missing interior month(s) on {} (m{} -> m{}, expected m{})",
                obs.policy_id, prev.last_seen_month, obs.month, expected_month
            );
            sink.flag(
                site,
                "POP-02",
                K::MissingInteriorMonth,
                (Some(expected_month as f64), Some(obs.month as f64), 0.0),
                msg,
            );
        }
    }
    let prev_valid = prev.and_then(|p| p.last_valid);
    if !check_finite_and_bounds(obs, sink) {
        return Ok(PopulationCursor {
            last_seen_month: obs.month,
            last_valid: prev_valid,
        });
    }

    let avail = obs.bom_inforce + obs.entries + obs.reinstatements;
    let (deaths, lapses) = compute_decrement_exits(obs);
    let total_exits = deaths + lapses + obs.maturities + obs.other_exits;
    let avail_tol = inforce_rule.effective_tolerance(avail);
    if total_exits > avail + avail_tol {
        let msg = format!(
            "exits ({total_exits:.12}) > available ({avail:.12}) on {}",
            obs.policy_id
        );
        sink.flag(
            site,
            "POP-01",
            K::ExitsExceedAvailable,
            (Some(avail), Some(total_exits), total_exits - avail),
            msg,
        );
    }

    let post_exits = (avail - total_exits).max(0.0);
    validate_adjustments(obs, post_exits, avail_tol, inforce_rule, sink);

    let expected_eom = avail - total_exits + obs.adjustment;
    let conservation_passed =
        match compare_deterministic_value(inforce_rule, expected_eom, obs.observed_eom_inforce) {
            DeterministicPointOutcome::Passed { .. } => true,
            DeterministicPointOutcome::FailedTolerance { abs_diff, .. } => {
                let msg = format!(
                    "conservation mismatch on {}: expected={expected_eom:.12}, observed={:.12}",
                    obs.policy_id, obs.observed_eom_inforce
                );
                sink.flag(
                    site,
                    "POP-01",
                    K::UnbalancedConservation,
                    (Some(expected_eom), Some(obs.observed_eom_inforce), abs_diff),
                    msg,
                );
                false
            }
            DeterministicPointOutcome::FailedNonFinite { reason } => {
                sink.flag(
                    site,
                    "POP-01",
                    K::UnbalancedConservation,
                    (Some(expected_eom), Some(obs.observed_eom_inforce), 0.0),
                    reason,
                );
                false
            }
        };
    sink.record_bias(obs, expected_eom, conservation_passed);
    validate_contracts(obs, sink);

    let any_exit = total_exits > 0.0 || obs.terminated_contracts > 0;
    let authorized_reinstatement =
        obs.reinstatement_contracts > 0 && obs.reinstatements >= INFORCE_FLOOR;
    if let Some(valid) = prev_valid {
        if obs.month > valid.month
            && obs.month - valid.month == 1
            && !compare_deterministic_value(inforce_rule, valid.eom, obs.bom_inforce).is_passed()
        {
            let msg = format!(
                "continuity break on {} (m{} -> m{}): prev={:.12}, bom={:.12}",
                obs.policy_id, valid.month, obs.month, valid.eom, obs.bom_inforce
            );
            sink.flag(
                site,
                "POP-02",
                K::ContinuityBreak,
                (
                    Some(valid.eom),
                    Some(obs.bom_inforce),
                    (obs.bom_inforce - valid.eom).abs(),
                ),
                msg,
            );
        }
        if valid.was_terminated && any_exit && !authorized_reinstatement {
            let mag = total_exits.max(obs.terminated_contracts as f64);
            let msg = format!(
                "second termination on exited {} at m{} (offsetting entries cannot mask)",
                obs.policy_id, obs.month
            );
            sink.flag(
                site,
                "POP-02",
                K::DoubleTermination,
                (Some(0.0), Some(mag), mag),
                msg,
            );
        }
    } else if obs.bom_active_contracts == 0
        && obs.entry_contracts == 0
        && obs.reinstatement_contracts == 0
        && any_exit
    {
        let mag = total_exits.max(obs.terminated_contracts as f64);
        let msg = format!(
            "termination without active exposure on {} at m{}",
            obs.policy_id, obs.month
        );
        sink.flag(
            site,
            "POP-02",
            K::DoubleTermination,
            (Some(0.0), Some(mag), mag),
            msg,
        );
    }

    let no_active_pool = obs.bom_active_contracts == 0
        && obs.entry_contracts == 0
        && obs.reinstatement_contracts == 0;
    let active_flow_after_exit = (obs.post_exit_cash_flow_kind
        == PostExitCashFlowKind::NewActiveCashFlow
        && (obs.eom_active_contracts == 0 || no_active_pool))
        || (no_active_pool
            && obs.post_exit_active_flow_amount.abs() > 0.0
            && obs.post_exit_cash_flow_kind != PostExitCashFlowKind::ContractualSettlement);
    if active_flow_after_exit {
        let msg = format!(
            "unauthorized active cash flow on exited {} at m{}",
            obs.policy_id, obs.month
        );
        sink.flag(
            site,
            "POP-02",
            K::PostExitActiveCashFlow,
            (
                Some(0.0),
                Some(obs.post_exit_active_flow_amount),
                obs.post_exit_active_flow_amount.abs().max(1.0),
            ),
            msg,
        );
    } else if obs.has_exit_settlement_flow
        || obs.post_exit_cash_flow_kind == PostExitCashFlowKind::ContractualSettlement
    {
        sink.inc_settlement();
    }

    sink.add_flows(obs, deaths, lapses, expected_eom);
    let next_valid = if prev_valid.is_none_or(|v| obs.month > v.month) {
        Some(PopulationValidState {
            month: obs.month,
            eom: obs.observed_eom_inforce,
            was_terminated: obs.eom_active_contracts == 0
                || obs.observed_eom_inforce < INFORCE_FLOOR,
        })
    } else {
        prev_valid
    };
    Ok(PopulationCursor {
        last_seen_month: obs.month,
        last_valid: next_valid,
    })
}

fn validate_population_policy(
    numerical_policy: &NumericalPolicy,
) -> Result<
    (
        String,
        &super::numerical::MetricComparisonPolicy,
        &DeterministicRule,
    ),
    String,
> {
    let hash = numerical_policy.compute_hash()?;
    let inforce_metric = numerical_policy.metric(INFORCE_EXPOSURE_METRIC_ID)?;
    let _count_metric = numerical_policy.metric(POLICY_COUNT_METRIC_ID)?;
    let inforce_rule = inforce_metric.deterministic.as_ref().ok_or_else(|| {
        format!("metric '{INFORCE_EXPOSURE_METRIC_ID}' must declare deterministic rule")
    })?;
    Ok((hash, inforce_metric, inforce_rule))
}

fn reconcile_population_impl<'a>(
    observations: &'a [PolicyMonthPopulationObservation],
    reported: &'a [ReportedBlockMonthTotals],
    numerical_policy: &NumericalPolicy,
) -> Result<PopulationVerificationReport, String> {
    let (numerical_policy_hash, inforce_metric, inforce_rule) =
        validate_population_policy(numerical_policy)?;

    let mut order: Vec<usize> = (0..observations.len()).collect();
    order.sort_by(|&a, &b| {
        let (oa, ob) = (&observations[a], &observations[b]);
        (
            oa.scenario_id,
            oa.block_id.as_str(),
            oa.policy_id.as_str(),
            oa.month,
        )
            .cmp(&(
                ob.scenario_id,
                ob.block_id.as_str(),
                ob.policy_id.as_str(),
                ob.month,
            ))
    });

    let mut acc = ReconcileAcc::new();
    let mut prev_group: Option<((usize, &'a str, &'a str), PopulationCursor)> = None;
    let mut bias_records: Vec<(usize, f64, f64, bool)> = Vec::new();
    let mut contractual_settlement_count = 0usize;

    for idx in order {
        let obs = &observations[idx];
        let view = obs.view();
        acc.ensure_scopes(obs.scenario_id, &obs.block_id, obs.month);
        let key = (
            obs.scenario_id,
            obs.block_id.as_str(),
            obs.policy_id.as_str(),
        );
        let prev = prev_group
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, h)| *h);
        let mut sink = BatchSink {
            acc: &mut acc,
            idx,
            key: (obs.scenario_id, obs.block_id.as_str(), obs.month),
            policy_id: obs.policy_id.as_str(),
            bias_records: &mut bias_records,
            contractual_settlement_count: &mut contractual_settlement_count,
        };
        let next = check_policy_month(view, prev, inforce_rule, &mut sink)?;
        prev_group = Some((key, next));
    }

    reconcile_block_month_rollups(&mut acc, reported, inforce_rule);

    let cohort_bias = evaluate_cohort_bias_by(
        POPULATION_COHORT_ID,
        &bias_records,
        |r| (r.1, r.2, r.3),
        |r| {
            let o = &observations[r.0];
            format!(
                "{}:{}:{}:{}",
                o.scenario_id, o.block_id, o.month, o.policy_id
            )
        },
        inforce_metric.materiality.as_ref(),
    );
    let first_differing_event = acc.excs.finalize();
    let pop01_passed = acc.excs.pop01_exceptions == 0;
    let pop02_passed = acc.excs.pop02_exceptions == 0;
    let pop03_passed = acc.excs.pop03_exceptions == 0 && !cohort_bias.materiality_breached;

    Ok(PopulationVerificationReport {
        numerical_policy_hash,
        portfolio: acc.portfolio,
        scenarios: acc.scenarios.into_values().collect(),
        blocks: acc.blocks.into_values().collect(),
        block_months: acc.block_months.into_values().collect(),
        cohort_bias,
        contractual_settlement_count,
        total_exception_count: acc.excs.total_exception_count,
        exceptions_truncated: acc.excs.exceptions_truncated,
        exception_counts_by_kind: acc.excs.exception_counts_by_kind,
        exceptions: acc.excs.exceptions,
        first_differing_event,
        pop01_passed,
        pop02_passed,
        pop03_passed,
    })
}

fn check_reported_rollup_pair(
    key: (usize, &str, u32),
    bm: Option<&PopulationScopeSummary>,
    rep: Option<&ReportedBlockMonthTotals>,
    inforce_rule: &DeterministicRule,
    mut on_flag: impl FnMut(
        ExceptionSite<'_>,
        &str,
        PopulationExceptionKind,
        (Option<f64>, Option<f64>, f64),
        String,
    ),
) {
    use PopulationExceptionKind::BlockRollupMismatch as Mismatch;
    let site = ExceptionSite::block_month(key.0, key.1, key.2);
    let Some(bm) = bm else {
        if let Some(rep) = rep
            && (rep.reported_policy_count > 0 || rep.reported_total_eom_inforce.abs() > 0.0)
        {
            let msg = format!(
                "reported non-zero block-month totals with no observations ({}, {}, {})",
                key.0, key.1, key.2
            );
            on_flag(
                site,
                "POP-03",
                Mismatch,
                (
                    Some(0.0),
                    Some(rep.reported_total_eom_inforce),
                    rep.reported_total_eom_inforce
                        .abs()
                        .max(rep.reported_policy_count as f64),
                ),
                msg,
            );
        }
        return;
    };
    let (observed_count, observed_eom) = (bm.eom_active_contracts_sum, bm.observed_eom_sum);
    let Some(rep) = rep else {
        let msg = format!(
            "missing reported totals for ({}, {}, {})",
            key.0, key.1, key.2
        );
        on_flag(
            site,
            "POP-03",
            Mismatch,
            (
                Some(observed_eom),
                None,
                observed_eom.abs().max(observed_count as f64),
            ),
            msg,
        );
        return;
    };
    if !compare_exact_count(observed_count, rep.reported_policy_count as u64).is_passed() {
        let diff = observed_count.abs_diff(rep.reported_policy_count as u64) as f64;
        let msg = format!(
            "block-month policy_count mismatch ({}, {}, {}): sum={observed_count}, reported={}",
            key.0, key.1, key.2, rep.reported_policy_count
        );
        on_flag(
            site,
            "POP-03",
            Mismatch,
            (
                Some(observed_count as f64),
                Some(rep.reported_policy_count as f64),
                diff,
            ),
            msg,
        );
    }
    match compare_deterministic_value(inforce_rule, observed_eom, rep.reported_total_eom_inforce) {
        DeterministicPointOutcome::Passed { .. } => {}
        DeterministicPointOutcome::FailedTolerance { abs_diff, .. } => {
            let msg = format!(
                "block-month eom mismatch ({}, {}, {}): sum={observed_eom:.12}, reported={:.12}",
                key.0, key.1, key.2, rep.reported_total_eom_inforce
            );
            on_flag(
                site,
                "POP-03",
                Mismatch,
                (
                    Some(observed_eom),
                    Some(rep.reported_total_eom_inforce),
                    abs_diff,
                ),
                msg,
            );
        }
        DeterministicPointOutcome::FailedNonFinite { reason } => {
            on_flag(
                site,
                "POP-03",
                Mismatch,
                (
                    Some(observed_eom),
                    Some(rep.reported_total_eom_inforce),
                    0.0,
                ),
                reason,
            );
        }
    }
}

fn reconcile_block_month_rollups<'a>(
    acc: &mut ReconcileAcc<'a>,
    reported: &'a [ReportedBlockMonthTotals],
    inforce_rule: &DeterministicRule,
) {
    use PopulationExceptionKind::BlockRollupMismatch as Mismatch;
    let mut rep_map: BTreeMap<(usize, &'a str, u32), &'a ReportedBlockMonthTotals> =
        BTreeMap::new();
    for r in reported {
        let key = (r.scenario_id, r.block_id.as_str(), r.month);
        if rep_map.insert(key, r).is_some() {
            let site = ExceptionSite::block_month(r.scenario_id, &r.block_id, r.month);
            let msg = format!(
                "duplicate reported block-month totals for ({}, {}, {})",
                r.scenario_id, r.block_id, r.month
            );
            acc.flag(
                site,
                "POP-03",
                Mismatch,
                (None, Some(r.reported_total_eom_inforce), 0.0),
                msg,
            );
        }
    }

    let bm_keys: Vec<(usize, &'a str, u32)> = acc.block_months.keys().copied().collect();
    for key in bm_keys {
        let rep = rep_map.remove(&key);
        let bm = acc.block_months.get(&key).cloned();
        check_reported_rollup_pair(key, bm.as_ref(), rep, inforce_rule, |_, c, k, e, m| {
            acc.flag_existing(ExceptionSite::block_month(key.0, key.1, key.2), c, k, e, m);
        });
    }

    for (key, rep) in rep_map {
        check_reported_rollup_pair(key, None, Some(rep), inforce_rule, |s, c, k, e, m| {
            acc.flag(
                ExceptionSite::block_month(s.scenario_id, key.1, s.month),
                c,
                k,
                e,
                m,
            );
        });
    }
}

/// Order-independent `ExactF64Sum` scope accumulator for inline `POP-01..03` (`#809`).
#[derive(Debug, Clone, Default)]
struct PopulationScopeExact {
    policy_month_count: usize,
    bom_active_contracts_sum: u64,
    terminated_contracts_sum: u64,
    eom_active_contracts_sum: u64,
    exception_count: usize,
    sums: [ExactF64Sum; 11],
}

impl PopulationScopeExact {
    fn add_flows(&mut self, obs: PopulationRecordView<'_>, deaths: f64, lapses: f64, exp_eom: f64) {
        self.policy_month_count += 1;
        let vals = [
            obs.bom_inforce,
            obs.entries,
            obs.reinstatements,
            deaths,
            lapses,
            obs.maturities,
            obs.other_exits,
            obs.adjustment,
            exp_eom,
            obs.observed_eom_inforce,
        ];
        for (dst, v) in self.sums[..10].iter_mut().zip(vals) {
            dst.add(v);
        }
        self.bom_active_contracts_sum += obs.bom_active_contracts;
        self.terminated_contracts_sum += obs.terminated_contracts;
        self.eom_active_contracts_sum += obs.eom_active_contracts;
    }

    fn add_exception(&mut self, abs_residual: f64) {
        self.exception_count += 1;
        if abs_residual.is_finite() {
            self.sums[10].add(abs_residual.abs());
        }
    }

    fn merge_from(&mut self, other: &Self) {
        self.policy_month_count += other.policy_month_count;
        self.bom_active_contracts_sum += other.bom_active_contracts_sum;
        self.terminated_contracts_sum += other.terminated_contracts_sum;
        self.eom_active_contracts_sum += other.eom_active_contracts_sum;
        self.exception_count += other.exception_count;
        for (dst, src) in self.sums.iter_mut().zip(&other.sums) {
            dst.merge(src);
        }
    }

    fn to_summary(
        &self,
        scope_kind: PopulationScopeKind,
        scope_id: String,
    ) -> PopulationScopeSummary {
        PopulationScopeSummary {
            scope_kind,
            scope_id,
            policy_month_count: self.policy_month_count,
            bom_inforce_sum: self.sums[0].to_f64(),
            entries_sum: self.sums[1].to_f64(),
            reinstatements_sum: self.sums[2].to_f64(),
            deaths_sum: self.sums[3].to_f64(),
            lapses_sum: self.sums[4].to_f64(),
            maturities_sum: self.sums[5].to_f64(),
            other_exits_sum: self.sums[6].to_f64(),
            adjustment_sum: self.sums[7].to_f64(),
            expected_eom_sum: self.sums[8].to_f64(),
            observed_eom_sum: self.sums[9].to_f64(),
            bom_active_contracts_sum: self.bom_active_contracts_sum,
            terminated_contracts_sum: self.terminated_contracts_sum,
            eom_active_contracts_sum: self.eom_active_contracts_sum,
            unauthorized_residual_abs_sum: self.sums[10].to_f64(),
            exception_count: self.exception_count,
        }
    }
}

/// Canonical worst-record tie-breaker matching batch `(scenario_id, block_id, policy_id, month)` order.
#[derive(Debug, Clone, Default)]
struct PopWorstRecord {
    max_abs_error: f64,
    has_key: bool,
    scenario_id: usize,
    block_id: String,
    policy_id: String,
    month: u32,
}

impl PopWorstRecord {
    #[inline]
    fn observe_key(&mut self, abs_err: f64, key: (usize, &str, &str, u32)) {
        let replace = !self.has_key
            || abs_err > self.max_abs_error
            || (abs_err == self.max_abs_error
                && key
                    < (
                        self.scenario_id,
                        self.block_id.as_str(),
                        self.policy_id.as_str(),
                        self.month,
                    ));
        if replace {
            self.max_abs_error = abs_err;
            self.has_key = true;
            self.scenario_id = key.0;
            copy_str_reuse(&mut self.block_id, key.1);
            copy_str_reuse(&mut self.policy_id, key.2);
            self.month = key.3;
        }
    }

    #[inline]
    fn observe(&mut self, abs_err: f64, obs: PopulationRecordView<'_>) {
        self.observe_key(
            abs_err,
            (obs.scenario_id, obs.block_id, obs.policy_id, obs.month),
        );
    }

    fn merge(&mut self, other: Self) {
        if other.has_key {
            self.observe_key(
                other.max_abs_error,
                (
                    other.scenario_id,
                    &other.block_id,
                    &other.policy_id,
                    other.month,
                ),
            );
        }
    }

    fn format_id(&self) -> Option<String> {
        self.has_key.then(|| {
            format!(
                "{}:{}:{}:{}",
                self.scenario_id, self.block_id, self.month, self.policy_id
            )
        })
    }
}

/// Deterministic chunk-local partial accumulator for Phase-2 inline `POP-01..02` checks (`#790`).
///
/// Tracks exact scope totals, exception counts, and unsigned residual sums independently
/// of the bounded exception preview.
#[derive(Debug, Clone)]
pub struct PopulationChunkPartial {
    scope: PopulationScopeExact,
    bias: CohortBiasAccumulator,
    worst: PopWorstRecord,
    contractual_settlement_count: usize,
    excs: PopExceptionCounters,
    has_nonfinite_activity: bool,
}

impl Default for PopulationChunkPartial {
    fn default() -> Self {
        Self::new()
    }
}

impl PopulationChunkPartial {
    pub fn new() -> Self {
        Self {
            scope: PopulationScopeExact::default(),
            bias: CohortBiasAccumulator::new(false),
            worst: PopWorstRecord::default(),
            contractual_settlement_count: 0,
            excs: PopExceptionCounters::default(),
            has_nonfinite_activity: false,
        }
    }

    pub fn has_activity(&self) -> bool {
        self.scope.policy_month_count > 0
            || self.has_nonfinite_activity
            || self.excs.total_exception_count > 0
    }

    /// Evaluate one policy-month view in chronological per-policy order (`obs.month >= last_seen_month`).
    ///
    /// Invalid observations advance `last_seen_month` while preserving `last_valid`.
    /// Decreasing months return `Err` without rewinding cursor state.
    pub fn push_observation(
        &mut self,
        obs: PopulationRecordView<'_>,
        prev: Option<PopulationCursor>,
        inforce_rule: &DeterministicRule,
    ) -> Result<PopulationCursor, String> {
        check_policy_month(obs, prev, inforce_rule, self)
    }

    /// Fold another chunk partial into `self` with exact counters and bounded sorted preview.
    pub fn merge(&mut self, other: Self) {
        self.scope.merge_from(&other.scope);
        self.bias.merge(&other.bias);
        self.worst.merge(other.worst);
        self.contractual_settlement_count += other.contractual_settlement_count;
        self.has_nonfinite_activity |= other.has_nonfinite_activity;
        self.excs.merge(other.excs);
    }
}

impl PopulationSink for PopulationChunkPartial {
    fn flag(
        &mut self,
        site: ExceptionSite<'_>,
        control_id: &str,
        kind: PopulationExceptionKind,
        expected_observed_mag: (Option<f64>, Option<f64>, f64),
        detail: String,
    ) {
        let (expected, observed, abs_residual) = expected_observed_mag;
        let mag = if abs_residual.is_finite() {
            abs_residual.abs()
        } else {
            0.0
        };
        if kind == PopulationExceptionKind::NonFiniteValue {
            self.has_nonfinite_activity = true;
        }
        self.scope.add_exception(mag);
        self.excs.push(mk_exception(
            site, control_id, kind, expected, observed, mag, detail,
        ));
    }

    fn add_flows(&mut self, obs: PopulationRecordView<'_>, deaths: f64, lapses: f64, exp_eom: f64) {
        self.scope.add_flows(obs, deaths, lapses, exp_eom);
    }

    fn record_bias(&mut self, obs: PopulationRecordView<'_>, exp_eom: f64, passed: bool) {
        self.bias
            .push(exp_eom, obs.observed_eom_inforce, passed, String::new);
        self.worst
            .observe((obs.observed_eom_inforce - exp_eom).abs(), obs);
    }

    fn inc_settlement(&mut self) {
        self.contractual_settlement_count += 1;
    }
}

/// Streaming inline `POP-01..03` accumulator with `O(1)` cohort bias and bounded preview (`#790`).
///
/// Keeps `ExactF64Sum` only at `portfolio`, `scenario`, and `block` granularity;
/// per-block-month entries store the already-reduced `PopulationScopeSummary` so
/// large multi-block/multi-month runs stay compact in memory.
pub struct PopulationInlineAccumulator {
    portfolio: PopulationScopeExact,
    scenarios: BTreeMap<usize, PopulationScopeExact>,
    blocks: BTreeMap<(usize, String), PopulationScopeExact>,
    block_months: BTreeMap<(usize, String, u32), PopulationScopeSummary>,
    bias: CohortBiasAccumulator,
    worst: PopWorstRecord,
    contractual_settlement_count: usize,
    excs: PopExceptionCounters,
    seen_reported_keys: BTreeSet<(usize, String, u32)>,
}

impl Default for PopulationInlineAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl PopulationInlineAccumulator {
    pub fn new() -> Self {
        Self {
            portfolio: PopulationScopeExact::default(),
            scenarios: BTreeMap::new(),
            blocks: BTreeMap::new(),
            block_months: BTreeMap::new(),
            bias: CohortBiasAccumulator::new(false),
            worst: PopWorstRecord::default(),
            contractual_settlement_count: 0,
            excs: PopExceptionCounters::default(),
            seen_reported_keys: BTreeSet::new(),
        }
    }

    fn ensure_scopes(&mut self, scenario_id: usize, block_id: &str, month: u32) {
        self.scenarios.entry(scenario_id).or_default();
        self.blocks
            .entry((scenario_id, block_id.to_string()))
            .or_default();
        self.block_months
            .entry((scenario_id, block_id.to_string(), month))
            .or_insert_with(|| {
                PopulationScopeSummary::new(
                    PopulationScopeKind::BlockMonth,
                    format!("{scenario_id}:{block_id}:{month}"),
                )
            });
    }

    fn flag(
        &mut self,
        site: ExceptionSite<'_>,
        control_id: &str,
        kind: PopulationExceptionKind,
        expected_observed_mag: (Option<f64>, Option<f64>, f64),
        detail: String,
    ) {
        self.ensure_scopes(site.scenario_id, site.block_id, site.month);
        let (expected, observed, abs_residual) = expected_observed_mag;
        let mag = if abs_residual.is_finite() {
            abs_residual.abs()
        } else {
            0.0
        };
        self.portfolio.add_exception(mag);
        if let Some(s) = self.scenarios.get_mut(&site.scenario_id) {
            s.add_exception(mag);
        }
        if let Some(b) = self
            .blocks
            .get_mut(&(site.scenario_id, site.block_id.to_string()))
        {
            b.add_exception(mag);
        }
        if let Some(bm) =
            self.block_months
                .get_mut(&(site.scenario_id, site.block_id.to_string(), site.month))
        {
            bm.exception_count += 1;
            bm.unauthorized_residual_abs_sum += mag;
        }
        self.excs.push(mk_exception(
            site, control_id, kind, expected, observed, mag, detail,
        ));
    }

    /// Absorb one Phase-2 block-month chunk partial and verify its reported Phase-6 totals.
    pub fn absorb_block_month(
        &mut self,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        partial: PopulationChunkPartial,
        reported: Option<&ReportedBlockMonthTotals>,
        numerical_policy: &NumericalPolicy,
    ) -> Result<(), String> {
        let (_, _, inforce_rule) = validate_population_policy(numerical_policy)?;
        let active = partial.has_activity();
        let bm = if active {
            self.ensure_scopes(scenario_id, block_id, month);
            self.portfolio.merge_from(&partial.scope);
            if let Some(s) = self.scenarios.get_mut(&scenario_id) {
                s.merge_from(&partial.scope);
            }
            if let Some(b) = self.blocks.get_mut(&(scenario_id, block_id.to_string())) {
                b.merge_from(&partial.scope);
            }
            let key = (scenario_id, block_id.to_string(), month);
            let bm_ref = self.block_months.entry(key).or_insert_with(|| {
                PopulationScopeSummary::new(
                    PopulationScopeKind::BlockMonth,
                    format!("{scenario_id}:{block_id}:{month}"),
                )
            });
            let summary = partial.scope.to_summary(
                PopulationScopeKind::BlockMonth,
                format!("{scenario_id}:{block_id}:{month}"),
            );
            bm_ref.add_from(&summary);
            self.bias.merge(&partial.bias);
            self.worst.merge(partial.worst);
            self.contractual_settlement_count += partial.contractual_settlement_count;
            self.excs.merge(partial.excs);
            Some(bm_ref.clone())
        } else {
            None
        };

        // Preserve batch duplicate-reported-total check before ordinary rollup checks.
        if let Some(rep) = reported {
            let key = (rep.scenario_id, rep.block_id.clone(), rep.month);
            if !self.seen_reported_keys.insert(key) {
                let site = ExceptionSite::block_month(rep.scenario_id, &rep.block_id, rep.month);
                let msg = format!(
                    "duplicate reported block-month totals for ({}, {}, {})",
                    rep.scenario_id, rep.block_id, rep.month
                );
                self.flag(
                    site,
                    "POP-03",
                    PopulationExceptionKind::BlockRollupMismatch,
                    (None, Some(rep.reported_total_eom_inforce), 0.0),
                    msg,
                );
            }
        }

        let rollup_key = reported
            .map(|r| (r.scenario_id, r.block_id.as_str(), r.month))
            .unwrap_or((scenario_id, block_id, month));
        check_reported_rollup_pair(
            rollup_key,
            bm.as_ref(),
            reported,
            inforce_rule,
            |s, c, k, e, m| self.flag(s, c, k, e, m),
        );
        Ok(())
    }

    /// Merge another per-block accumulator in deterministic order.
    pub fn merge(&mut self, other: Self) {
        self.portfolio.merge_from(&other.portfolio);
        for (k, v) in other.scenarios {
            self.scenarios
                .entry(k)
                .and_modify(|s| s.merge_from(&v))
                .or_insert(v);
        }
        for (k, v) in other.blocks {
            self.blocks
                .entry(k)
                .and_modify(|s| s.merge_from(&v))
                .or_insert(v);
        }
        for (k, v) in other.block_months {
            self.block_months
                .entry(k)
                .and_modify(|s| s.add_from(&v))
                .or_insert(v);
        }
        self.bias.merge(&other.bias);
        self.worst.merge(other.worst);
        self.contractual_settlement_count += other.contractual_settlement_count;
        self.excs.merge(other.excs);
        self.seen_reported_keys.extend(other.seen_reported_keys);
    }

    /// Finalize the bounded inline [`PopulationVerificationReport`].
    pub fn finish(
        mut self,
        numerical_policy: &NumericalPolicy,
    ) -> Result<PopulationVerificationReport, String> {
        let (numerical_policy_hash, inforce_metric, _) =
            validate_population_policy(numerical_policy)?;
        let first_differing_event = self.excs.finalize();
        let mut cohort_bias = self
            .bias
            .finish(POPULATION_COHORT_ID, inforce_metric.materiality.as_ref());
        cohort_bias.worst_record_id = self.worst.format_id();
        let pop01_passed = self.excs.pop01_exceptions == 0;
        let pop02_passed = self.excs.pop02_exceptions == 0;
        let pop03_passed = self.excs.pop03_exceptions == 0 && !cohort_bias.materiality_breached;
        Ok(PopulationVerificationReport {
            numerical_policy_hash,
            portfolio: self
                .portfolio
                .to_summary(PopulationScopeKind::Portfolio, "portfolio".to_string()),
            scenarios: self
                .scenarios
                .into_iter()
                .map(|(s, v)| v.to_summary(PopulationScopeKind::Scenario, s.to_string()))
                .collect(),
            blocks: self
                .blocks
                .into_iter()
                .map(|((s, b), v)| v.to_summary(PopulationScopeKind::Block, format!("{s}:{b}")))
                .collect(),
            block_months: self.block_months.into_values().collect(),
            cohort_bias,
            contractual_settlement_count: self.contractual_settlement_count,
            total_exception_count: self.excs.total_exception_count,
            exceptions_truncated: self.excs.exceptions_truncated,
            exception_counts_by_kind: self.excs.exception_counts_by_kind,
            exceptions: self.excs.exceptions,
            first_differing_event,
            pop01_passed,
            pop02_passed,
            pop03_passed,
        })
    }
}

/// Merge per-scenario [`PopulationVerificationReport`]s from streaming scenario
/// reduction into one portfolio report (`#633` PR 3).
pub fn merge_scenario_population_reports(
    reports: &[&PopulationVerificationReport],
    numerical_policy: &NumericalPolicy,
) -> Result<PopulationVerificationReport, String> {
    if reports.is_empty() {
        return reconcile_population(&[], &[], numerical_policy);
    }
    let numerical_policy_hash = numerical_policy.compute_hash()?;
    check_consistent_policy_hashes(
        "population",
        &numerical_policy_hash,
        reports
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.numerical_policy_hash.as_str())),
    )?;
    if reports.len() == 1 {
        return Ok(reports[0].clone());
    }

    let inforce_metric = numerical_policy.metric(INFORCE_EXPOSURE_METRIC_ID)?;
    let mut portfolio =
        PopulationScopeSummary::new(PopulationScopeKind::Portfolio, "portfolio".to_string());
    let mut float_accs: [ExactF64Sum; 11] = std::array::from_fn(|_| ExactF64Sum::default());
    let mut scenarios = Vec::with_capacity(reports.len());
    let mut blocks = Vec::new();
    let mut block_months = Vec::new();
    let mut contractual_settlement_count = 0usize;
    let mut total_exception_count = 0usize;
    let mut exceptions_truncated = false;
    let mut exception_counts_by_kind = BTreeMap::new();
    let mut exceptions = Vec::new();
    let (mut pop01_passed, mut pop02_passed, mut pop03_passed) = (true, true, true);
    let mut cbs = Vec::with_capacity(reports.len());

    for r in reports {
        let p = &r.portfolio;
        portfolio.policy_month_count += p.policy_month_count;
        for (acc, v) in float_accs.iter_mut().zip([
            p.bom_inforce_sum,
            p.entries_sum,
            p.reinstatements_sum,
            p.deaths_sum,
            p.lapses_sum,
            p.maturities_sum,
            p.other_exits_sum,
            p.adjustment_sum,
            p.expected_eom_sum,
            p.observed_eom_sum,
            p.unauthorized_residual_abs_sum,
        ]) {
            acc.add(v);
        }
        portfolio.bom_active_contracts_sum += p.bom_active_contracts_sum;
        portfolio.terminated_contracts_sum += p.terminated_contracts_sum;
        portfolio.eom_active_contracts_sum += p.eom_active_contracts_sum;
        portfolio.exception_count += p.exception_count;

        scenarios.extend(r.scenarios.iter().cloned());
        blocks.extend(r.blocks.iter().cloned());
        block_months.extend(r.block_months.iter().cloned());
        contractual_settlement_count += r.contractual_settlement_count;
        total_exception_count += r.total_exception_count;
        exceptions_truncated |= r.exceptions_truncated;
        for (&kind, &cnt) in &r.exception_counts_by_kind {
            *exception_counts_by_kind.entry(kind).or_insert(0) += cnt;
        }
        exceptions.extend(r.exceptions.iter().cloned());
        pop01_passed &= r.pop01_passed;
        pop02_passed &= r.pop02_passed;
        pop03_passed &= r.pop03_passed;
        cbs.push(&r.cohort_bias);
    }

    portfolio.bom_inforce_sum = float_accs[0].to_f64();
    portfolio.entries_sum = float_accs[1].to_f64();
    portfolio.reinstatements_sum = float_accs[2].to_f64();
    portfolio.deaths_sum = float_accs[3].to_f64();
    portfolio.lapses_sum = float_accs[4].to_f64();
    portfolio.maturities_sum = float_accs[5].to_f64();
    portfolio.other_exits_sum = float_accs[6].to_f64();
    portfolio.adjustment_sum = float_accs[7].to_f64();
    portfolio.expected_eom_sum = float_accs[8].to_f64();
    portfolio.observed_eom_sum = float_accs[9].to_f64();
    portfolio.unauthorized_residual_abs_sum = float_accs[10].to_f64();

    scenarios.sort_by(|a, b| a.scope_id.cmp(&b.scope_id));
    blocks.sort_by(|a, b| a.scope_id.cmp(&b.scope_id));
    block_months.sort_by(|a, b| a.scope_id.cmp(&b.scope_id));

    let cohort_bias = merge_cohort_bias_summaries(
        POPULATION_COHORT_ID,
        &cbs,
        inforce_metric.materiality.as_ref(),
        Some(portfolio.expected_eom_sum.abs()),
    );
    pop03_passed &= !cohort_bias.materiality_breached;

    exceptions.sort_by(|a, b| pop_exception_sort_key(a).cmp(&pop_exception_sort_key(b)));
    if exceptions.len() > MAX_STORED_POPULATION_EXCEPTIONS {
        exceptions.truncate(MAX_STORED_POPULATION_EXCEPTIONS);
        exceptions_truncated = true;
    }
    let first_differing_event = exceptions.first().cloned();
    Ok(PopulationVerificationReport {
        numerical_policy_hash,
        portfolio,
        scenarios,
        blocks,
        block_months,
        cohort_bias,
        contractual_settlement_count,
        total_exception_count,
        exceptions_truncated,
        exception_counts_by_kind,
        exceptions,
        first_differing_event,
        pop01_passed,
        pop02_passed,
        pop03_passed,
    })
}

/// Built-in `ControlDefinition`s for `#633` (`POP-01`, `POP-02`, `POP-03`),
/// activated in `ControlCatalog` `v2026.12.5` (PR 3).
pub fn population_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::EndOfRun;
    use ControlScope::{Policy, Run};
    [
        (
            "POP-01",
            "valuation_actuary",
            "Reconcile policy-month opening exposure, entries/reinstatements, product-timed mutually exclusive decrements, explicit adjustments, ending exposure, and distinct contract counts",
            Policy,
            EndOfRun,
            "policy_month_exposure_and_contract_count_conserved",
        ),
        (
            "POP-02",
            "valuation_actuary",
            "Enforce non-negative exposures, bounded decrement probabilities, month continuity, fractional survivor eligibility, no double termination, and post-exit cash-flow boundaries",
            Policy,
            EndOfRun,
            "nonnegative_exposures_bounded_rates_continuity_no_double_termination_and_post_exit_boundary",
        ),
        (
            "POP-03",
            "valuation_actuary",
            "Reconcile policy movements across block, scenario, and portfolio rollups separately without netting residuals or systematic cohort bias",
            Run,
            EndOfRun,
            "non_netting_block_scenario_portfolio_rollups_and_bias_within_materiality",
        ),
    ]
    .into_iter()
    .map(|(id, owner, purpose, scope, frequency, rule)| ControlDefinition {
        control_id: id.to_string(),
        owner_role: owner.to_string(),
        business_purpose: purpose.to_string(),
        applicable_products: ProductApplicability::All,
        applicable_bases: BasisApplicability::All,
        scope,
        frequency,
        severity: ControlSeverity::Required,
        comparison_rule: rule.to_string(),
        required_evidence: vec![POPULATION_EVIDENCE_KEY.to_string()],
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

    fn base_obs(
        policy_id: &str,
        month: u32,
        bom: f64,
        eom: f64,
    ) -> PolicyMonthPopulationObservation {
        PolicyMonthPopulationObservation {
            scenario_id: 0,
            block_id: "blk_main".into(),
            month,
            policy_id: policy_id.into(),
            product_family: "fixed".into(),
            timing: DecrementTiming::DeathBeforeLapse,
            is_anniversary: month.is_multiple_of(12),
            is_issue_month: month == 1,
            bom_inforce: bom,
            entries: 0.0,
            reinstatements: 0.0,
            mortality_rate: 0.0,
            lapse_rate: 0.0,
            explicit_deaths: None,
            explicit_lapses: None,
            maturities: 0.0,
            other_exits: 0.0,
            other_exit_kind: None,
            adjustment: 0.0,
            adjustment_kind: None,
            observed_eom_inforce: eom,
            bom_active_contracts: u64::from(bom >= INFORCE_FLOOR),
            entry_contracts: 0,
            reinstatement_contracts: 0,
            terminated_contracts: u64::from(bom >= INFORCE_FLOOR && eom < INFORCE_FLOOR),
            eom_active_contracts: u64::from(eom >= INFORCE_FLOOR),
            has_exit_settlement_flow: false,
            post_exit_cash_flow_kind: PostExitCashFlowKind::None,
            post_exit_active_flow_amount: 0.0,
        }
    }

    fn rep(month: u32, count: usize, total_eom: f64) -> ReportedBlockMonthTotals {
        ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "blk_main".into(),
            month,
            reported_policy_count: count,
            reported_total_eom_inforce: total_eom,
        }
    }

    #[test]
    fn explicit_counts_100_to_90_reconciles_cleanly() {
        let policy = NumericalPolicy::default_policy();
        let mut obs = base_obs("COHORT_100", 1, 100.0, 90.0);
        obs.timing = DecrementTiming::ExplicitCounts;
        obs.explicit_deaths = Some(2.0);
        obs.explicit_lapses = Some(3.0);
        obs.maturities = 5.0;
        obs.bom_active_contracts = 100;
        obs.terminated_contracts = 10;
        obs.eom_active_contracts = 90;
        obs.has_exit_settlement_flow = true;

        let report = reconcile_population(&[obs], &[rep(1, 90, 90.0)], &policy).unwrap();
        assert!(report.all_passed(), "{:?}", report.exceptions);
        assert_eq!(report.portfolio.deaths_sum, 2.0);
        assert_eq!(report.portfolio.lapses_sum, 3.0);
        assert_eq!(report.portfolio.maturities_sum, 5.0);
        assert_eq!(report.portfolio.observed_eom_sum, 90.0);
        assert_eq!(report.portfolio.eom_active_contracts_sum, 90);
        assert_eq!(report.contractual_settlement_count, 1);
    }

    #[test]
    fn double_termination_fails_even_with_offsetting_entry() {
        let policy = NumericalPolicy::default_policy();

        let mut m1_p1 = base_obs("P1", 1, 1.0, 0.0);
        m1_p1.timing = DecrementTiming::ExplicitCounts;
        m1_p1.explicit_deaths = Some(1.0);
        m1_p1.has_exit_settlement_flow = true;
        let m1_p2 = base_obs("P2", 1, 1.0, 1.0);

        let mut m2_p1 = base_obs("P1", 2, 0.0, 0.0);
        m2_p1.timing = DecrementTiming::ExplicitCounts;
        m2_p1.entries = 1.0;
        m2_p1.entry_contracts = 1;
        m2_p1.explicit_lapses = Some(1.0);
        m2_p1.terminated_contracts = 1;
        let m2_p2 = base_obs("P2", 2, 1.0, 1.0);

        let reported = vec![rep(1, 1, 1.0), rep(2, 1, 1.0)];
        let report =
            reconcile_population(&[m1_p1, m1_p2, m2_p1, m2_p2], &reported, &policy).unwrap();
        assert!(!report.pop02_passed);
        assert!(!report.all_passed());
        assert_eq!(
            report
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::DoubleTermination)
                .copied(),
            Some(1)
        );
    }

    #[test]
    fn fractional_survivor_lifecycle_and_premature_retirement_rejection() {
        let policy = NumericalPolicy::default_policy();

        let mut obs = Vec::new();
        let mut reported = Vec::new();

        let mut p_issue = base_obs("FRAC_MAT", 1, 0.75, 0.75);
        p_issue.is_issue_month = true;
        obs.push(p_issue);
        reported.push(rep(1, 1, 0.75));
        for m in 2..=11 {
            obs.push(base_obs("FRAC_MAT", m, 0.75, 0.75));
            reported.push(rep(m, 1, 0.75));
        }

        let mut p_anniv = base_obs("FRAC_MAT", 12, 0.75, 0.75 * 0.96 * 0.90);
        p_anniv.is_anniversary = true;
        p_anniv.mortality_rate = 0.04;
        p_anniv.lapse_rate = 0.10;
        let mat_bom = p_anniv.observed_eom_inforce;
        obs.push(p_anniv);
        reported.push(rep(12, 1, mat_bom));

        for m in 13..=23 {
            obs.push(base_obs("FRAC_MAT", m, mat_bom, mat_bom));
            reported.push(rep(m, 1, mat_bom));
        }

        let mut p_mat = base_obs("FRAC_MAT", 24, mat_bom, 0.0);
        p_mat.maturities = mat_bom;
        p_mat.terminated_contracts = 1;
        p_mat.has_exit_settlement_flow = true;
        obs.push(p_mat);
        reported.push(rep(24, 0, 0.0));

        let mut p_exit = base_obs("FRAC_EXIT", 1, 0.40, 0.0);
        p_exit.other_exits = 0.40;
        p_exit.other_exit_kind = Some(OtherExitKind::LapseBeforeCycle);
        p_exit.terminated_contracts = 1;
        obs.push(p_exit);

        let report = reconcile_population(&obs, &reported, &policy).unwrap();
        assert!(report.all_passed(), "{:?}", report.exceptions);

        let mut bad = base_obs("FRAC_BAD", 1, 0.25, 0.0);
        bad.adjustment = -0.25;
        bad.adjustment_kind = Some(PopulationAdjustmentKind::FloorRetirement);
        bad.terminated_contracts = 1;
        let bad_report = reconcile_population(&[bad], &[rep(1, 0, 0.0)], &policy).unwrap();
        assert!(!bad_report.pop02_passed);
        assert!(
            bad_report
                .exception_counts_by_kind
                .contains_key(&PopulationExceptionKind::PrematureFloorRetirement)
        );
    }

    #[test]
    fn death_before_lapse_lapse_before_death_and_true_floor_retirement() {
        let policy = NumericalPolicy::default_policy();

        let mut ul = base_obs("UL_1", 1, 1.0, 0.8 * 0.9);
        ul.product_family = "universal_life".into();
        ul.timing = DecrementTiming::LapseBeforeDeath;
        ul.lapse_rate = 0.2;
        ul.mortality_rate = 0.1;

        let mut dust = base_obs("DUST", 1, 2e-12, 0.0);
        dust.mortality_rate = 0.75; // post_exits = 5e-13 < 1e-12
        dust.adjustment = -5e-13;
        dust.adjustment_kind = Some(PopulationAdjustmentKind::FloorRetirement);
        dust.terminated_contracts = 1;

        let report = reconcile_population(&[ul, dust], &[rep(1, 1, 0.8 * 0.9)], &policy).unwrap();
        assert!(report.all_passed(), "{:?}", report.exceptions);
        assert_eq!(report.portfolio.lapses_sum, 0.2);
        assert!((report.portfolio.deaths_sum - (0.8 * 0.1 + 2e-12 * 0.75)).abs() < 1e-15);
    }

    #[test]
    fn post_exit_settlement_permitted_but_active_cash_flow_rejected() {
        let policy = NumericalPolicy::default_policy();

        let mut settled = base_obs("SETTLED", 1, 1.0, 0.0);
        settled.maturities = 1.0;
        settled.terminated_contracts = 1;
        settled.post_exit_cash_flow_kind = PostExitCashFlowKind::ContractualSettlement;

        let mut active_bad = base_obs("BAD_CF", 1, 0.0, 0.0);
        active_bad.post_exit_cash_flow_kind = PostExitCashFlowKind::NewActiveCashFlow;
        active_bad.post_exit_active_flow_amount = 250.0;

        let report =
            reconcile_population(&[settled, active_bad], &[rep(1, 0, 0.0)], &policy).unwrap();
        assert!(!report.pop02_passed);
        assert_eq!(report.contractual_settlement_count, 1);
        assert_eq!(
            report
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::PostExitActiveCashFlow)
                .copied(),
            Some(1)
        );
    }

    #[test]
    fn non_netting_residuals_and_block_rollup_mismatch_detected() {
        let policy = NumericalPolicy::default_policy();
        let pa = base_obs("PA", 1, 10.0, 11.0); // residual +1.0
        let pb = base_obs("PB", 1, 10.0, 9.0); // residual -1.0

        let report = reconcile_population(&[pa, pb], &[rep(1, 3, 20.0)], &policy).unwrap();
        assert!(!report.pop01_passed);
        assert!(!report.pop03_passed);
        assert_eq!(report.portfolio.unauthorized_residual_abs_sum, 3.0);
        assert_eq!(
            report
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::UnbalancedConservation)
                .copied(),
            Some(2)
        );
        assert_eq!(
            report
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::BlockRollupMismatch)
                .copied(),
            Some(1)
        );
    }

    #[test]
    fn missing_population_evidence_forces_not_evaluated_and_blocked() {
        let catalog =
            ControlCatalog::try_new("2026.12.5-test", population_control_definitions()).unwrap();
        let inputs: BTreeMap<String, ControlCheckInput> = catalog
            .controls
            .iter()
            .map(|c| {
                (
                    c.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();

        let empty = EvidenceBag::new();
        let report = catalog.evaluate(&inputs, &empty);
        assert_eq!(report.summary.not_evaluated_required_count, 3);
        assert!(
            report
                .evaluations
                .iter()
                .all(|r| matches!(r.outcome, ControlOutcome::NotEvaluated { .. }))
        );
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &report, None),
            PublicationStatus::Blocked
        );
    }

    #[test]
    fn continuity_tracks_previous_observation_within_policy_group_only() {
        let policy = NumericalPolicy::default_policy();

        let mut pol_a_m1 = base_obs("POL_A", 1, 1.0, 1.0);
        pol_a_m1.block_id = "blk_a".into();
        let mut pol_a_m2_bad = base_obs("POL_A", 2, f64::NAN, 0.0);
        pol_a_m2_bad.block_id = "blk_a".into();
        let mut pol_a_m2_gap = base_obs("POL_A", 2, 0.6, 0.6);
        pol_a_m2_gap.block_id = "blk_a".into();

        let mut pol_b_m1 = base_obs("POL_B", 1, 0.7, 0.7);
        pol_b_m1.block_id = "blk_a".into();

        let mut pol_c_dup1 = base_obs("POL_C", 1, 1.0, 0.0);
        pol_c_dup1.block_id = "blk_a".into();
        pol_c_dup1.maturities = 1.0;
        let mut pol_c_dup2 = base_obs("POL_C", 1, 1.0, 0.0);
        pol_c_dup2.block_id = "blk_a".into();
        pol_c_dup2.maturities = 1.0;

        let report = reconcile_population(
            &[
                pol_b_m1,
                pol_c_dup1,
                pol_a_m1,
                pol_a_m2_bad,
                pol_c_dup2,
                pol_a_m2_gap,
            ],
            &[
                ReportedBlockMonthTotals {
                    scenario_id: 0,
                    block_id: "blk_a".into(),
                    month: 1,
                    reported_policy_count: 2,
                    reported_total_eom_inforce: 1.7,
                },
                ReportedBlockMonthTotals {
                    scenario_id: 0,
                    block_id: "blk_a".into(),
                    month: 2,
                    reported_policy_count: 1,
                    reported_total_eom_inforce: 0.6,
                },
            ],
            &policy,
        )
        .unwrap();

        assert_eq!(
            report
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::ContinuityBreak)
                .copied(),
            Some(1),
            "only POL_A m1->m2 should flag ContinuityBreak: {:?}",
            report.exceptions
        );
        assert_eq!(
            report
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::DoubleTermination)
                .copied(),
            Some(1),
            "duplicate POL_C m1 second row should flag DoubleTermination: {:?}",
            report.exceptions
        );
        assert_eq!(
            report
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::DuplicatePolicyMonth)
                .copied(),
            Some(2),
            "duplicate POL_A m2 and POL_C m1 should flag DuplicatePolicyMonth: {:?}",
            report.exceptions
        );
        assert!(
            report
                .exceptions
                .iter()
                .all(|e| e.policy_id.as_deref() != Some("POL_B")),
            "POL_B should not inherit state from POL_A: {:?}",
            report.exceptions
        );
        assert!(report.exceptions.iter().any(|e| {
            e.kind == PopulationExceptionKind::ContinuityBreak
                && e.policy_id.as_deref() == Some("POL_A")
                && e.month == 2
        }));
    }

    #[test]
    fn inline_population_matches_batch_handles_gaps_truncation_and_cancellation() {
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(INFORCE_EXPOSURE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let mk_obs = |pol: &str, m: u32, bom: f64, eom: f64, q: f64, active: u64| {
            PolicyMonthPopulationObservation {
                scenario_id: 0,
                block_id: "b1".into(),
                month: m,
                policy_id: pol.into(),
                product_family: "ul".into(),
                timing: DecrementTiming::DeathBeforeLapse,
                is_anniversary: false,
                is_issue_month: m == 1,
                bom_inforce: bom,
                entries: 0.0,
                reinstatements: 0.0,
                mortality_rate: q,
                lapse_rate: 0.0,
                explicit_deaths: None,
                explicit_lapses: None,
                maturities: 0.0,
                other_exits: 0.0,
                other_exit_kind: None,
                adjustment: 0.0,
                adjustment_kind: None,
                observed_eom_inforce: eom,
                bom_active_contracts: active,
                entry_contracts: 0,
                reinstatement_contracts: 0,
                terminated_contracts: u64::from(active > 0 && eom == 0.0),
                eom_active_contracts: u64::from(eom >= INFORCE_FLOOR),
                has_exit_settlement_flow: false,
                post_exit_cash_flow_kind: PostExitCashFlowKind::None,
                post_exit_active_flow_amount: 0.0,
            }
        };

        // Non-finite skipped obs advances last_seen_month while preserving last_valid history.
        let mut p1 = PopulationChunkPartial::new();
        let c1 = p1
            .push_observation(mk_obs("P1", 1, 1.0, 1.0, 0.0, 1).view(), None, rule)
            .unwrap();
        let mut p_nan = PopulationChunkPartial::new();
        let mut bad = mk_obs("P1", 2, 1.0, f64::NAN, 0.0, 1);
        bad.observed_eom_inforce = f64::NAN;
        let c2 = p_nan.push_observation(bad.view(), Some(c1), rule).unwrap();
        assert_eq!(c2.last_seen_month, 2);
        assert_eq!(c2.last_valid, c1.last_valid);
        let mut p3 = PopulationChunkPartial::new();
        let _ = p3
            .push_observation(mk_obs("P1", 3, 0.5, 0.5, 0.0, 1).view(), Some(c2), rule)
            .unwrap();
        let mut acc = PopulationInlineAccumulator::new();
        let rep1 = ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "b1".into(),
            month: 1,
            reported_policy_count: 1,
            reported_total_eom_inforce: 1.0,
        };
        acc.absorb_block_month(0, "b1", 1, p1, Some(&rep1), &policy)
            .unwrap();
        // Duplicate reported total flagged before ordinary rollup check.
        acc.absorb_block_month(
            0,
            "b1",
            1,
            PopulationChunkPartial::new(),
            Some(&rep1),
            &policy,
        )
        .unwrap();
        acc.absorb_block_month(0, "b1", 2, p_nan, None, &policy)
            .unwrap();
        let rep3 = ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "b1".into(),
            month: 3,
            reported_policy_count: 1,
            reported_total_eom_inforce: 0.5,
        };
        acc.absorb_block_month(0, "b1", 3, p3, Some(&rep3), &policy)
            .unwrap();
        // Empty block-month with zero reported totals passes cleanly.
        let rep_empty = ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "b1".into(),
            month: 4,
            reported_policy_count: 0,
            reported_total_eom_inforce: 0.0,
        };
        acc.absorb_block_month(
            0,
            "b1",
            4,
            PopulationChunkPartial::new(),
            Some(&rep_empty),
            &policy,
        )
        .unwrap();
        let rep_out = acc.finish(&policy).unwrap();
        assert!(rep_out.cohort_bias.percentiles_omitted);
        assert_eq!(
            rep_out.first_differing_event,
            rep_out.exceptions.first().cloned()
        );
        assert_eq!(
            rep_out
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::NonFiniteValue)
                .copied(),
            Some(1)
        );
        assert!(
            rep_out
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::BlockRollupMismatch)
                .copied()
                .unwrap_or(0)
                >= 2
        );

        // >512 exceptions truncate deterministically while exact counters/residuals survive.
        let mut big_acc = PopulationInlineAccumulator::new();
        let mut big_obs = Vec::new();
        let mut big_part = PopulationChunkPartial::new();
        for i in (0..600).rev() {
            let o = mk_obs(&format!("E_{i:04}"), 1, 1.0, 0.9, 0.0, 1);
            let _ = big_part.push_observation(o.view(), None, rule);
            big_obs.push(o);
        }
        let big_rep = ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "b1".into(),
            month: 1,
            reported_policy_count: 600,
            reported_total_eom_inforce: 540.0,
        };
        big_acc
            .absorb_block_month(0, "b1", 1, big_part, Some(&big_rep), &policy)
            .unwrap();
        let inl_big = big_acc.finish(&policy).unwrap();
        let bat_big = reconcile_population(&big_obs, &[big_rep], &policy).unwrap();
        assert!(inl_big.exceptions_truncated);
        assert_eq!(inl_big.exceptions.len(), MAX_STORED_POPULATION_EXCEPTIONS);
        assert_eq!(inl_big.total_exception_count, bat_big.total_exception_count);
        assert_eq!(
            inl_big.exception_counts_by_kind,
            bat_big.exception_counts_by_kind
        );
        assert_eq!(inl_big.exceptions_truncated, bat_big.exceptions_truncated);
        assert_eq!(inl_big.exceptions, bat_big.exceptions);
        assert_eq!(
            inl_big.first_differing_event,
            inl_big.exceptions.first().cloned()
        );
        assert_eq!(inl_big.first_differing_event, bat_big.first_differing_event);
        assert_eq!(inl_big.portfolio.exception_count, 600);
        assert!((inl_big.portfolio.unauthorized_residual_abs_sum - 60.0).abs() < 1e-9);
        assert!(!inl_big.all_passed());

        // Adversarial cancellation (Option 1): 0.5, 2^-55, -0.5 under tight materiality.
        let tiny = 2.0_f64.powi(-55);
        let c_obs = [
            mk_obs("C_0", 1, 1.0, 1.0 + 0.5, 0.0, 1),
            mk_obs("C_1", 1, 1.0, 1.0 + tiny, 0.0, 1),
            mk_obs("C_2", 1, 1.0, 1.0 - 0.5, 0.0, 1),
        ];
        let mut p_g1 = PopulationChunkPartial::new();
        let _ = p_g1.push_observation(c_obs[0].view(), None, rule);
        let _ = p_g1.push_observation(c_obs[2].view(), None, rule);
        let mut p_g2 = PopulationChunkPartial::new();
        let _ = p_g2.push_observation(c_obs[1].view(), None, rule);
        p_g1.merge(p_g2);
        let mut c_acc = PopulationInlineAccumulator::new();
        let c_rep = ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "b1".into(),
            month: 1,
            reported_policy_count: 3,
            reported_total_eom_inforce: c_obs.iter().map(|o| o.observed_eom_inforce).sum(),
        };
        c_acc
            .absorb_block_month(0, "b1", 1, p_g1, Some(&c_rep), &policy)
            .unwrap();
        let c_inl = c_acc.finish(&policy).unwrap();
        let c_bat = reconcile_population(&c_obs, &[c_rep], &policy).unwrap();
        assert_eq!(c_inl.pop01_passed, c_bat.pop01_passed);
        assert_eq!(c_inl.pop02_passed, c_bat.pop02_passed);
        assert!(
            (c_inl.cohort_bias.signed_aggregate_diff - c_bat.cohort_bias.signed_aggregate_diff)
                .abs()
                <= 1e-9
        );
        assert_eq!(
            c_inl.cohort_bias.materiality_breached,
            c_bat.cohort_bias.materiality_breached
        );
        assert_eq!(c_inl.cohort_bias.sample_size, c_bat.cohort_bias.sample_size);

        // Multi-scenario merge derives first_differing_event from final sorted preview.
        let mut s1 = PopulationInlineAccumulator::new();
        let mut s2 = PopulationInlineAccumulator::new();
        let mut ps1 = PopulationChunkPartial::new();
        let mut ps2 = PopulationChunkPartial::new();
        for i in 0..300 {
            let _ = ps1.push_observation(
                mk_obs(&format!("Z_{i:04}"), 1, 1.0, 0.9, 0.0, 1).view(),
                None,
                rule,
            );
            let _ = ps2.push_observation(
                mk_obs(&format!("A_{i:04}"), 1, 1.0, 0.9, 0.0, 1).view(),
                None,
                rule,
            );
        }
        s1.absorb_block_month(1, "b1", 1, ps1, None, &policy)
            .unwrap();
        s2.absorb_block_month(0, "b1", 1, ps2, None, &policy)
            .unwrap();
        let r1 = s1.finish(&policy).unwrap();
        let r2 = s2.finish(&policy).unwrap();
        let merged = merge_scenario_population_reports(&[&r1, &r2], &policy).unwrap();
        assert_eq!(merged.exceptions.len(), MAX_STORED_POPULATION_EXCEPTIONS);
        assert_eq!(
            merged.first_differing_event,
            merged.exceptions.first().cloned()
        );
        assert_eq!(
            merged
                .first_differing_event
                .as_ref()
                .and_then(|e| e.policy_id.as_deref()),
            Some("A_0000")
        );
    }

    #[test]
    fn inline_worst_record_id_matches_batch_across_shuffles_chunks_months_and_merges() {
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(INFORCE_EXPOSURE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let mk = |bid: &str, pid: &str, month: u32, eom: f64| {
            let mut o = base_obs(pid, month, 1.0, eom);
            o.block_id = bid.into();
            o
        };

        // Two blocks, months 2 and 10 (numeric month order), 4 policies, all 0.0 clean ties.
        let mut obs = Vec::new();
        for bid in ["B0", "B1"] {
            for &m in &[2u32, 10u32] {
                for pid in ["P00", "P01", "P02", "P03"] {
                    obs.push(mk(bid, pid, m, 1.0));
                }
            }
        }
        let batch = reconcile_population(&obs, &[], &policy).unwrap();
        assert_eq!(
            batch.cohort_bias.worst_record_id.as_deref(),
            Some("0:B0:2:P00")
        );

        let run_inline_order =
            |blocks: &[&str], months: &[u32], pids: &[&str], chunk_size: usize, rev_merge: bool| {
                let mut block_accs = Vec::new();
                for &bid in blocks {
                    let mut acc = PopulationInlineAccumulator::new();
                    for &m in months {
                        let mut parts: Vec<PopulationChunkPartial> = pids
                            .chunks(chunk_size)
                            .map(|ch| {
                                let mut p = PopulationChunkPartial::new();
                                for &pid in ch {
                                    let o = mk(bid, pid, m, 1.0);
                                    p.push_observation(o.view(), None, rule).unwrap();
                                }
                                p
                            })
                            .collect();
                        if rev_merge {
                            parts.reverse();
                        }
                        let mut merged_part = parts.remove(0);
                        for p in parts {
                            merged_part.merge(p);
                        }
                        acc.absorb_block_month(0, bid, m, merged_part, None, &policy)
                            .unwrap();
                    }
                    block_accs.push(acc);
                }
                if rev_merge {
                    block_accs.reverse();
                }
                let mut total = PopulationInlineAccumulator::new();
                for a in block_accs {
                    total.merge(a);
                }
                total.finish(&policy).unwrap()
            };

        let inl_canon = run_inline_order(
            &["B0", "B1"],
            &[2, 10],
            &["P00", "P01", "P02", "P03"],
            4,
            false,
        );
        let inl_shuf = run_inline_order(
            &["B1", "B0"],
            &[10, 2],
            &["P03", "P01", "P02", "P00"],
            1,
            true,
        );
        let inl_mid = run_inline_order(
            &["B1", "B0"],
            &[2, 10],
            &["P02", "P00", "P03", "P01"],
            2,
            true,
        );
        assert_eq!(
            serde_json::to_vec(&inl_canon).unwrap(),
            serde_json::to_vec(&inl_shuf).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&inl_canon).unwrap(),
            serde_json::to_vec(&inl_mid).unwrap()
        );
        assert_eq!(
            inl_canon.cohort_bias.worst_record_id,
            batch.cohort_bias.worst_record_id
        );

        // Nonzero tie across months & policies: P01 at m10 ties P02 at m2 (both err=0.05).
        // Batch sort key is (scenario, block, policy, month), so P01:m10 beats P02:m2!
        let tie_obs = vec![
            mk("B0", "P02", 2, 1.05),
            mk("B0", "P01", 10, 1.05),
            mk("B0", "P00", 2, 1.0),
        ];
        let tie_batch = reconcile_population(&tie_obs, &[], &policy).unwrap();
        assert_eq!(
            tie_batch.cohort_bias.worst_record_id.as_deref(),
            Some("0:B0:10:P01")
        );
        let mut tie_acc = PopulationInlineAccumulator::new();
        let mut p_m2 = PopulationChunkPartial::new();
        p_m2.push_observation(tie_obs[0].view(), None, rule)
            .unwrap();
        p_m2.push_observation(tie_obs[2].view(), None, rule)
            .unwrap();
        let mut p_m10 = PopulationChunkPartial::new();
        p_m10
            .push_observation(tie_obs[1].view(), None, rule)
            .unwrap();
        tie_acc
            .absorb_block_month(0, "B0", 2, p_m2, None, &policy)
            .unwrap();
        tie_acc
            .absorb_block_month(0, "B0", 10, p_m10, None, &policy)
            .unwrap();
        let tie_inl = tie_acc.finish(&policy).unwrap();
        assert_eq!(
            tie_inl.cohort_bias.worst_record_id,
            tie_batch.cohort_bias.worst_record_id
        );
    }

    #[test]
    fn inline_fractional_exposure_sum_is_order_invariant() {
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(INFORCE_EXPOSURE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let rows = [("P0", 1.0), ("P1", 0.1), ("P2", 0.1), ("P3", 0.1)];
        let rep = ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "B0".into(),
            month: 1,
            reported_policy_count: 4,
            reported_total_eom_inforce: 1.3,
        };
        let run = |order: &[usize], chunk: usize| {
            let mut parts: Vec<_> = order
                .chunks(chunk)
                .map(|ch| {
                    let mut p = PopulationChunkPartial::new();
                    for &i in ch {
                        let o = base_obs(rows[i].0, 1, rows[i].1, rows[i].1);
                        p.push_observation(o.view(), None, rule).unwrap();
                    }
                    p
                })
                .collect();
            let mut p0 = parts.remove(0);
            for p in parts {
                p0.merge(p);
            }
            let mut acc = PopulationInlineAccumulator::new();
            acc.absorb_block_month(0, "B0", 1, p0, Some(&rep), &policy)
                .unwrap();
            acc.finish(&policy).unwrap()
        };
        let r_fwd = run(&[0, 1, 2, 3], 4);
        let r_rev = run(&[3, 2, 1, 0], 4);
        let r_split = run(&[2, 0, 3, 1], 1);
        assert!(r_fwd.all_passed() && r_rev.all_passed() && r_split.all_passed());
        assert_eq!(r_fwd.portfolio.observed_eom_sum, 1.3);
        let j = serde_json::to_vec(&r_fwd).unwrap();
        assert_eq!(j, serde_json::to_vec(&r_rev).unwrap());
        assert_eq!(j, serde_json::to_vec(&r_split).unwrap());
    }

    #[test]
    fn batch_population_sorts_before_truncating_with_rollup_mismatch() {
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(INFORCE_EXPOSURE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let run_both = |n: usize| {
            let obs: Vec<_> = (0..n)
                .map(|i| {
                    let mut o = base_obs(&format!("P{i:04}"), 1, 1.0, 0.5);
                    o.block_id = "B0".into();
                    o
                })
                .collect();
            let rep = ReportedBlockMonthTotals {
                scenario_id: 0,
                block_id: "B0".into(),
                month: 1,
                reported_policy_count: n,
                reported_total_eom_inforce: (n as f64) * 0.5 + 1.0,
            };
            let bat = reconcile_population(&obs, std::slice::from_ref(&rep), &policy).unwrap();
            let mut p = PopulationChunkPartial::new();
            for o in &obs {
                p.push_observation(o.view(), None, rule).unwrap();
            }
            let mut acc = PopulationInlineAccumulator::new();
            acc.absorb_block_month(0, "B0", 1, p, Some(&rep), &policy)
                .unwrap();
            let inl = acc.finish(&policy).unwrap();
            (bat, inl)
        };

        // 255 policy failures + 1 rollup => rollup retained last, not truncated.
        let (b255, i255) = run_both(255);
        assert!(!b255.exceptions_truncated);
        assert_eq!(b255.total_exception_count, 256);
        assert_eq!(b255.exceptions.len(), 256);
        assert_eq!(
            b255.exceptions.last().unwrap().kind,
            PopulationExceptionKind::BlockRollupMismatch
        );
        assert_eq!(b255.exceptions, i255.exceptions);
        assert_eq!(b255.first_differing_event, i255.first_differing_event);
        assert_eq!(b255.first_differing_event, b255.exceptions.first().cloned());
        assert_eq!(
            b255.exception_counts_by_kind.values().sum::<usize>(),
            b255.total_exception_count
        );

        // 300 policy failures + 1 rollup => 256 policy records stored, rollup counted, pop03 fails.
        let (b300, i300) = run_both(300);
        assert!(b300.exceptions_truncated);
        assert!(!b300.pop03_passed);
        assert_eq!(b300.total_exception_count, 301);
        assert_eq!(b300.exceptions.len(), MAX_STORED_POPULATION_EXCEPTIONS);
        assert_eq!(
            b300.exception_counts_by_kind
                .get(&PopulationExceptionKind::BlockRollupMismatch)
                .copied(),
            Some(1)
        );
        assert_eq!(
            b300.exception_counts_by_kind.values().sum::<usize>(),
            b300.total_exception_count
        );
        assert_eq!(b300.exceptions, i300.exceptions);
        assert_eq!(b300.first_differing_event, i300.first_differing_event);
    }

    #[test]
    fn pop_exception_counters_retains_canonical_lowest_256_on_out_of_order_overflow() {
        let mut excs = PopExceptionCounters::default();
        // Emit rollup + descending IDs out of canonical order (> 512 triggers trim_exceptions).
        excs.push(mk_exception(
            ExceptionSite::block_month(0, "B0", 1),
            "POP-03",
            PopulationExceptionKind::BlockRollupMismatch,
            Some(1.0),
            Some(2.0),
            1.0,
            "rollup".into(),
        ));
        for i in (0..600).rev() {
            let pid = format!("P{i:04}");
            excs.push(mk_exception(
                ExceptionSite {
                    scenario_id: 0,
                    block_id: "B0",
                    month: 1,
                    policy_id: Some(pid.as_str()),
                },
                "POP-01",
                PopulationExceptionKind::UnbalancedConservation,
                Some(1.0),
                Some(0.5),
                0.5,
                format!("err {pid}"),
            ));
        }
        let first = excs.finalize();
        assert!(excs.exceptions_truncated);
        assert_eq!(excs.total_exception_count, 601);
        assert_eq!(excs.exceptions.len(), MAX_STORED_POPULATION_EXCEPTIONS);
        assert_eq!(
            excs.exceptions[0].policy_id.as_deref(),
            Some("P0000"),
            "post-sort truncation must evict high IDs and retain canonical lowest 256"
        );
        assert_eq!(
            excs.exceptions[MAX_STORED_POPULATION_EXCEPTIONS - 1]
                .policy_id
                .as_deref(),
            Some("P0255")
        );
        assert_eq!(first, excs.exceptions.first().cloned());
        assert_eq!(
            excs.exception_counts_by_kind.values().sum::<usize>(),
            excs.total_exception_count
        );
    }

    #[test]
    fn merge_scenario_population_reports_sorts_truncates_and_matches_across_orders() {
        let policy = NumericalPolicy::default_policy();
        let make = |sid: usize, n: usize| {
            let obs: Vec<_> = (0..n)
                .map(|i| {
                    let mut o = base_obs(&format!("P{i:04}"), 1, 1.0, 0.5);
                    o.scenario_id = sid;
                    o
                })
                .collect();
            reconcile_population(&obs, &[], &policy).unwrap()
        };
        let r0 = make(0, 200);
        let r1 = make(1, 200);
        let m_fwd = merge_scenario_population_reports(&[&r0, &r1], &policy).unwrap();
        let m_rev = merge_scenario_population_reports(&[&r1, &r0], &policy).unwrap();
        // 200 policy failures + 1 missing reported-total rollup per scenario = 402 total.
        assert_eq!(m_fwd.total_exception_count, 402);
        assert!(m_fwd.exceptions_truncated);
        assert_eq!(m_fwd.exceptions.len(), MAX_STORED_POPULATION_EXCEPTIONS);
        assert_eq!(m_fwd.exceptions, m_rev.exceptions);
        assert_eq!(
            m_fwd.first_differing_event,
            m_fwd.exceptions.first().cloned()
        );
        assert_eq!(m_fwd.first_differing_event.as_ref().unwrap().scenario_id, 0);
        assert_eq!(
            m_fwd.exception_counts_by_kind.values().sum::<usize>(),
            m_fwd.total_exception_count
        );
        // Already-truncated input preserves truncation flag.
        let r0_big = make(0, 300);
        assert!(r0_big.exceptions_truncated);
        let m_trunc = merge_scenario_population_reports(&[&r1, &r0_big], &policy).unwrap();
        assert!(m_trunc.exceptions_truncated);
        assert_eq!(m_trunc.total_exception_count, 502);
        assert_eq!(m_trunc.exceptions.len(), MAX_STORED_POPULATION_EXCEPTIONS);
        assert_eq!(
            m_trunc.first_differing_event.as_ref().unwrap().scenario_id,
            0
        );
    }

    #[test]
    fn population_sequencing_batch_inline_parity_and_edge_cases() {
        let policy = NumericalPolicy::default_policy();
        let rule = policy
            .metric(INFORCE_EXPOSURE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let mk_rep = |m: u32, n: usize, eom: f64| ReportedBlockMonthTotals {
            scenario_id: 0,
            block_id: "blk_main".into(),
            month: m,
            reported_policy_count: n,
            reported_total_eom_inforce: eom,
        };
        let run_inline = |obs: &[PolicyMonthPopulationObservation],
                          reps: &[ReportedBlockMonthTotals],
                          chunk: usize| {
            let mut by_month: BTreeMap<u32, Vec<&PolicyMonthPopulationObservation>> =
                BTreeMap::new();
            let mut rep_by_month: BTreeMap<u32, &ReportedBlockMonthTotals> = BTreeMap::new();
            for o in obs {
                by_month.entry(o.month).or_default().push(o);
            }
            for r in reps {
                rep_by_month.insert(r.month, r);
            }
            let mut cursors: BTreeMap<&str, Option<PopulationCursor>> = BTreeMap::new();
            let mut acc = PopulationInlineAccumulator::new();
            for (&m, rows) in &by_month {
                let mut parts = Vec::new();
                for ch in rows.chunks(chunk) {
                    let mut p = PopulationChunkPartial::new();
                    for o in ch {
                        let prev = cursors.get(o.policy_id.as_str()).copied().flatten();
                        let next = p.push_observation(o.view(), prev, rule).unwrap();
                        cursors.insert(o.policy_id.as_str(), Some(next));
                    }
                    parts.push(p);
                }
                let mut merged = parts.remove(0);
                for p in parts {
                    merged.merge(p);
                }
                acc.absorb_block_month(
                    0,
                    "blk_main",
                    m,
                    merged,
                    rep_by_month.get(&m).copied(),
                    &policy,
                )
                .unwrap();
            }
            acc.finish(&policy).unwrap()
        };
        let assert_parity = |label: &str,
                             obs: &[PolicyMonthPopulationObservation],
                             reps: &[ReportedBlockMonthTotals]| {
            let bat = reconcile_population(obs, reps, &policy).unwrap();
            for chunk in [1, 2, 64] {
                let inl = run_inline(obs, reps, chunk);
                assert_eq!(
                    (inl.pop01_passed, inl.pop02_passed, inl.pop03_passed),
                    (bat.pop01_passed, bat.pop02_passed, bat.pop03_passed),
                    "{label} chunk={chunk} flags"
                );
                assert_eq!(
                    inl.exception_counts_by_kind, bat.exception_counts_by_kind,
                    "{label} chunk={chunk} counts"
                );
                assert_eq!(
                    inl.total_exception_count, bat.total_exception_count,
                    "{label} chunk={chunk} total"
                );
                assert_eq!(
                    inl.exceptions, bat.exceptions,
                    "{label} chunk={chunk} exceptions"
                );
                assert_eq!(
                    inl.first_differing_event, bat.first_differing_event,
                    "{label} chunk={chunk} first"
                );
                assert_eq!(
                    inl.portfolio.unauthorized_residual_abs_sum,
                    bat.portfolio.unauthorized_residual_abs_sum,
                    "{label} chunk={chunk} resid"
                );
            }
            bat
        };

        // 1. Duplicate with matching inflated reported totals (structural only, 0.0 residual).
        let dup_obs = vec![base_obs("P1", 1, 1.0, 1.0), base_obs("P1", 1, 1.0, 1.0)];
        let dup_rep = vec![mk_rep(1, 2, 2.0)];
        let r_dup = assert_parity("dup_inflated", &dup_obs, &dup_rep);
        assert_eq!(r_dup.total_exception_count, 1);
        assert_eq!(
            r_dup
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::DuplicatePolicyMonth),
            Some(&1)
        );
        assert_eq!(r_dup.portfolio.unauthorized_residual_abs_sum, 0.0);
        assert!(r_dup.pop01_passed && !r_dup.pop02_passed && r_dup.pop03_passed);

        // 2. Triplicate -> 2 DuplicatePolicyMonth exceptions.
        let tri_obs = vec![
            base_obs("P1", 1, 1.0, 1.0),
            base_obs("P1", 1, 1.0, 1.0),
            base_obs("P1", 1, 1.0, 1.0),
        ];
        let r_tri = assert_parity("triplicate", &tri_obs, &[mk_rep(1, 3, 3.0)]);
        assert_eq!(
            r_tri
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::DuplicatePolicyMonth),
            Some(&2)
        );

        // 3. Interior gap with matching balances & reported totals -> exactly 1 MissingInteriorMonth.
        let gap_obs = vec![base_obs("P1", 1, 1.0, 1.0), base_obs("P1", 3, 1.0, 1.0)];
        let r_gap = assert_parity(
            "interior_gap",
            &gap_obs,
            &[mk_rep(1, 1, 1.0), mk_rep(3, 1, 1.0)],
        );
        assert_eq!(r_gap.total_exception_count, 1);
        assert_eq!(
            r_gap
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::MissingInteriorMonth),
            Some(&1)
        );
        assert_eq!(r_gap.portfolio.unauthorized_residual_abs_sum, 0.0);

        // 4. Combined gap + duplicate.
        let gd_obs = vec![
            base_obs("P1", 1, 1.0, 1.0),
            base_obs("P1", 3, 1.0, 1.0),
            base_obs("P1", 3, 1.0, 1.0),
        ];
        let r_gd = assert_parity(
            "gap_and_dup",
            &gd_obs,
            &[mk_rep(1, 1, 1.0), mk_rep(3, 2, 2.0)],
        );
        assert_eq!(
            r_gd.exception_counts_by_kind
                .get(&PopulationExceptionKind::MissingInteriorMonth),
            Some(&1)
        );
        assert_eq!(
            r_gd.exception_counts_by_kind
                .get(&PopulationExceptionKind::DuplicatePolicyMonth),
            Some(&1)
        );

        // 5. Conflicting duplicate: first valid row wins for m+1 continuity.
        let conf_obs = vec![
            base_obs("P1", 1, 1.0, 1.0),
            base_obs("P1", 1, 0.5, 0.5),
            base_obs("P1", 2, 1.0, 1.0),
        ];
        let r_conf = assert_parity(
            "conflicting_dup",
            &conf_obs,
            &[mk_rep(1, 2, 1.5), mk_rep(2, 1, 1.0)],
        );
        assert_eq!(
            r_conf
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::ContinuityBreak),
            None
        );
        assert_eq!(
            r_conf
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::DuplicatePolicyMonth),
            Some(&1)
        );

        // 6. Invalid middle row (m1 valid, m2 NaN, m3 valid): NO false MissingInteriorMonth.
        let mut nan_m2 = base_obs("P1", 2, f64::NAN, 1.0);
        nan_m2.observed_eom_inforce = 1.0;
        let inv_mid = vec![
            base_obs("P1", 1, 1.0, 1.0),
            nan_m2,
            base_obs("P1", 3, 1.0, 1.0),
        ];
        let r_inv = assert_parity(
            "invalid_middle",
            &inv_mid,
            &[mk_rep(1, 1, 1.0), mk_rep(3, 1, 1.0)],
        );
        assert_eq!(
            r_inv
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::MissingInteriorMonth),
            None
        );
        assert_eq!(
            r_inv
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::NonFiniteValue),
            Some(&1)
        );

        // 7. Invalid-first + valid-duplicate establishes continuity state for next month.
        let mut nan_m1 = base_obs("P1", 1, f64::NAN, 1.0);
        nan_m1.observed_eom_inforce = 1.0;
        let inv_first = vec![
            nan_m1,
            base_obs("P1", 1, 0.8, 0.8),
            base_obs("P1", 2, 0.5, 0.5),
        ];
        let r_inv_f = assert_parity(
            "invalid_first_valid_dup",
            &inv_first,
            &[mk_rep(1, 1, 0.8), mk_rep(2, 1, 0.5)],
        );
        assert_eq!(
            r_inv_f
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::NonFiniteValue),
            Some(&1)
        );
        assert_eq!(
            r_inv_f
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::DuplicatePolicyMonth),
            Some(&1)
        );
        assert_eq!(
            r_inv_f
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::ContinuityBreak),
            Some(&1)
        );

        // 8. Exit-month duplicate flags both DuplicatePolicyMonth and DoubleTermination.
        let mut ex1 = base_obs("P1", 1, 1.0, 0.0);
        ex1.maturities = 1.0;
        ex1.terminated_contracts = 1;
        ex1.eom_active_contracts = 0;
        let r_ex = assert_parity("exit_dup", &[ex1.clone(), ex1], &[mk_rep(1, 0, 0.0)]);
        assert_eq!(
            r_ex.exception_counts_by_kind
                .get(&PopulationExceptionKind::DuplicatePolicyMonth),
            Some(&1)
        );
        assert_eq!(
            r_ex.exception_counts_by_kind
                .get(&PopulationExceptionKind::DoubleTermination),
            Some(&1)
        );

        // 9. Decreasing inline month returns Err without rewinding or emitting DuplicatePolicyMonth.
        let mut p_dec = PopulationChunkPartial::new();
        let c3 = p_dec
            .push_observation(base_obs("P1", 3, 1.0, 1.0).view(), None, rule)
            .unwrap();
        let err = p_dec
            .push_observation(base_obs("P1", 2, 1.0, 1.0).view(), Some(c3), rule)
            .unwrap_err();
        assert!(err.contains("non-monotonic"), "unexpected err: {err}");
        assert_eq!(p_dec.excs.total_exception_count, 0);
        assert_eq!(c3.last_seen_month, 3);
    }
}
