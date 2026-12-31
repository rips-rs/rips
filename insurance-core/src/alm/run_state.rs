//! Lifetime-separated mutable state for [`super::AlmOrchestrator`] (`#601`).
//!
//! Splits orchestrator state into two explicit lifetimes:
//! - [`AlmRunCaches`]: immutable-key caches and counters preserved across
//!   scenarios during [`super::AlmOrchestrator::run_preserving_caches`] and
//!   cleared only on full [`super::AlmOrchestrator::reset_run_state`].
//! - [`ScenarioRunState`]: fresh per-scenario mutable state replaced atomically
//!   via `Arc::new(ScenarioRunState::default())` at the start of every scenario
//!   run, making cross-scenario state leakage unrepresentable without a manual
//!   field-by-field reset checklist.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use actuarial_math::common::{
    GpuRoutingReport, PolicyMonthContractValueObservation, PolicyMonthPopulationObservation,
    PolicyMonthReinsuranceObservation,
};
use actuarial_math::gpu::KernelId;
use actuarial_math::gpvad::AggregateReserveProvenance;
use chrono::NaiveDate;
use flexible_engine::commutation::UnitCommutation;
use flexible_engine::dispatch::AtIssueSolve;
use flexible_engine::reserve_grading::GradeAnchors;
use flexible_engine::{GroupExclusionDecision, MonthlyPeriod, Vm20ReservingCategory};

use super::carry::BlockCarryStore;
use super::inner_loop::{
    AtIssueSolveKey, GpuCellCacheKey, GpuCellValidationMeta, UnitCommutationKey,
};
use super::reserve_dispatch::{BatchAssumptionCell, TableSet};
use super::types::{UlBlockGreeks, VaBlockGreeks};
use super::va_inner_loop::{PrecomputedVaBlockResult, VaScenarioCache};
use crate::diagnostics::{
    Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};

/// Typed identifier for every per-scenario ALM assurance-evidence mutex (`#764`).
///
/// Matches are exhaustive with no wildcard arm so adding a new evidence mutex
/// forces explicit naming and dependency wiring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AlmEvidence {
    PopulationObservations,
    InlinePopulation,
    ContractValueObservations,
    InlineContractValue,
    ReinsuranceObservations,
    ReinsuranceRoster,
    ReinsuranceCredits,
    ReserveMonthDates,
    ReserveCoverageCaptures,
    InlineReserveCoverage,
    InlineReinsurance,
    AssetBlockTrackers,
    AssetCaptures,
    StochasticReserveProvenance,
    GpuRouting,
}

impl AlmEvidence {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::PopulationObservations => "population_observations",
            Self::InlinePopulation => "inline_population",
            Self::ContractValueObservations => "contract_value_observations",
            Self::InlineContractValue => "inline_contract_value",
            Self::ReinsuranceObservations => "reinsurance_observations",
            Self::ReinsuranceRoster => "reinsurance_roster",
            Self::ReinsuranceCredits => "reinsurance_credits_by_treaty",
            Self::ReserveMonthDates => "reserve_month_dates",
            Self::ReserveCoverageCaptures => "reserve_coverage_captures",
            Self::InlineReserveCoverage => "inline_reserve_coverage",
            Self::InlineReinsurance => "inline_reinsurance",
            Self::AssetBlockTrackers => "asset_block_trackers",
            Self::AssetCaptures => "asset_captures",
            Self::StochasticReserveProvenance => "stochastic_reserve_provenance",
            Self::GpuRouting => "gpu_routing",
        }
    }

    const fn bit(self) -> u32 {
        match self {
            Self::PopulationObservations => 1 << 0,
            Self::InlinePopulation => 1 << 12,
            Self::ContractValueObservations => 1 << 1,
            Self::InlineContractValue => 1 << 13,
            Self::ReinsuranceObservations => 1 << 2,
            Self::ReinsuranceRoster => 1 << 14,
            Self::ReinsuranceCredits => 1 << 3,
            Self::ReserveMonthDates => 1 << 4,
            Self::ReserveCoverageCaptures => 1 << 5,
            Self::InlineReserveCoverage => 1 << 10,
            Self::InlineReinsurance => 1 << 11,
            Self::AssetBlockTrackers => 1 << 6,
            Self::AssetCaptures => 1 << 7,
            Self::StochasticReserveProvenance => 1 << 8,
            Self::GpuRouting => 1 << 9,
        }
    }

    const fn depends_on(self) -> &'static [Self] {
        match self {
            Self::ReserveCoverageCaptures | Self::InlineReserveCoverage => {
                &[Self::ReserveMonthDates]
            }
            Self::AssetCaptures => &[Self::AssetBlockTrackers],
            Self::PopulationObservations
            | Self::InlinePopulation
            | Self::ContractValueObservations
            | Self::InlineContractValue
            | Self::ReinsuranceObservations
            | Self::ReinsuranceRoster
            | Self::ReinsuranceCredits
            | Self::InlineReinsurance
            | Self::ReserveMonthDates
            | Self::AssetBlockTrackers
            | Self::StochasticReserveProvenance
            | Self::GpuRouting => &[],
        }
    }
}

#[derive(Default)]
pub(super) struct InlinePopulationBlock {
    pub(super) cursors: Option<super::population::PopulationCursorSet>,
    pub(super) acc: actuarial_math::common::PopulationInlineAccumulator,
}

#[derive(Default)]
pub(super) struct InlineContractValueBlock {
    pub(super) cursors: Option<super::population::ContractValueCursorSet>,
    pub(super) acc: actuarial_math::common::ContractValueInlineAccumulator,
}

#[derive(Default)]
pub(super) struct InlineReinsuranceBlock {
    pub(super) acc: actuarial_math::common::ReinsuranceInlineAccumulator,
    pub(super) prev_stat_credit: f64,
}

/// Returned when an ALM assurance-evidence mutex is poisoned or tainted (`#764`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceLockPoisoned {
    pub evidence: &'static str,
}

impl EvidenceLockPoisoned {
    pub(crate) const fn new(evidence: AlmEvidence) -> Self {
        Self {
            evidence: evidence.as_str(),
        }
    }
}

impl fmt::Display for EvidenceLockPoisoned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "assurance evidence lock poisoned: {}", self.evidence)
    }
}

impl std::error::Error for EvidenceLockPoisoned {}

/// Emit a `Severity::Critical` diagnostic naming the actually poisoned evidence
/// mutex and context (`#764`). Never called for a healthy dependent mutex that
/// is merely withheld due to upstream taint.
pub(super) fn record_evidence_poisoned(
    collector: &DiagnosticCollector,
    err: &EvidenceLockPoisoned,
    block_id: &str,
    month: u32,
) {
    collector.record(Diagnostic {
        severity: Severity::Critical,
        category: DiagnosticCategory::UnexpectedCalculationResult,
        context: DiagnosticContext::alm(block_id, month),
        message: format!(
            "{err}; assurance verification or provenance for {} will be withheld",
            err.evidence
        ),
    });
}

/// Cross-scenario immutable-key caches and counters preserved across
/// [`super::AlmOrchestrator::run_preserving_caches`] and cleared by
/// [`super::AlmOrchestrator::reset_run_state`].
#[derive(Default)]
pub(super) struct AlmRunCaches {
    /// Firing-invariant at-issue solve cache (`audit-perf` P3).
    pub(super) at_issue_solve_cache: RwLock<HashMap<AtIssueSolveKey, Arc<AtIssueSolve>>>,
    /// Per-unit commutation functions shared across faces/premiums for the same life & basis.
    pub(super) unit_commutation_cache: Mutex<HashMap<UnitCommutationKey, Arc<UnitCommutation>>>,
    /// Canonical GPU cell assumption tables + F6 coverage metadata keyed by
    /// `(product_key, basis_name, issue_age, assumptions_sig)`.
    pub(super) gpu_cell_table_cache:
        RwLock<HashMap<GpuCellCacheKey, (Arc<BatchAssumptionCell>, GpuCellValidationMeta)>>,
    /// Content-addressed GPU [`TableSet`] bundles + per-cell F6 coverage metadata.
    #[expect(clippy::type_complexity)]
    pub(super) gpu_table_set_cache: RwLock<
        HashMap<
            (KernelId, Vec<GpuCellCacheKey>),
            (String, Arc<TableSet>, Vec<GpuCellValidationMeta>),
        >,
    >,
    /// Bounded cross-block / cross-scenario cache of extracted VA risk-neutral
    /// inner scenario matrices (`rn_returns`, `rn_disc`).
    pub(super) va_scenario_cache: RwLock<VaScenarioCache>,
    /// Number of VA inner-scenario cache hits since the last `reset_run_state`.
    pub(super) va_scenario_cache_hits: AtomicU64,
    /// Number of VA inner-scenario cache misses since the last `reset_run_state`.
    pub(super) va_scenario_cache_misses: AtomicU64,
    /// Count of fused cross-block VA GPU dispatches executed since the last `reset_run_state`.
    pub(super) va_batched_gpu_dispatches: AtomicU64,
    /// Active outer scenario index (0 for single-scenario runs; updated by
    /// `ScenarioRunner` for each outer path) mixed into VA inner-loop seeds
    /// unless `va_common_random_numbers` is explicitly enabled (B2).
    pub(super) outer_scenario_index: AtomicU32,
}

pub(super) fn elapsed_nanos(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

pub(super) fn add_nanos(counter: &AtomicU64, nanos: u64) {
    if nanos > 0 {
        counter.fetch_add(nanos, Ordering::Relaxed);
    }
}

pub(super) fn add_elapsed(counter: &AtomicU64, started: std::time::Instant) {
    add_nanos(counter, elapsed_nanos(started));
}

impl AlmRunCaches {
    /// Clear every cross-scenario cache and reset cross-scenario counters.
    pub(super) fn clear(&self) {
        if let Ok(mut cache) = self.at_issue_solve_cache.write() {
            cache.clear();
        }
        if let Ok(mut cache) = self.unit_commutation_cache.lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.gpu_cell_table_cache.write() {
            cache.clear();
        }
        if let Ok(mut cache) = self.gpu_table_set_cache.write() {
            cache.clear();
        }
        if let Ok(mut cache) = self.va_scenario_cache.write() {
            cache.clear();
        }
        self.va_scenario_cache_hits.store(0, Ordering::Relaxed);
        self.va_scenario_cache_misses.store(0, Ordering::Relaxed);
        self.outer_scenario_index.store(0, Ordering::Relaxed);
        self.va_batched_gpu_dispatches.store(0, Ordering::Relaxed);
    }
}

/// Per-scenario mutable state replaced with a fresh `Arc<ScenarioRunState>`
/// at the start of every scenario run (`#601`).
///
/// Any new per-scenario field added here is automatically zero-initialized for
/// each scenario via `ScenarioRunState::default()` without touching any reset
/// checklist.
/// Deduplication set for first-occurrence per-policy `NlgFailure` and
/// `Tax7702Violation` diagnostics keyed by `(block_id, category, policy_id)`.
///
/// Uses borrowed lookups (`get_mut(&str)` / `contains(&str)`) so persistent
/// `Box<str>` keys are allocated only on first insertion (`#796`).
#[derive(Default)]
pub(super) struct ReportedPolicyDiagnostics {
    by_block: HashMap<Box<str>, [HashSet<Box<str>>; 2]>,
}

impl ReportedPolicyDiagnostics {
    const fn cat_index(cat: DiagnosticCategory) -> Option<usize> {
        match cat {
            DiagnosticCategory::NlgFailure => Some(0),
            DiagnosticCategory::Tax7702Violation => Some(1),
            _ => None,
        }
    }

    pub(super) fn insert_if_new(
        &mut self,
        cat: DiagnosticCategory,
        block_id: &str,
        policy_id: &str,
    ) -> bool {
        let Some(idx) = Self::cat_index(cat) else {
            return false;
        };
        if let Some(sets) = self.by_block.get_mut(block_id) {
            if sets[idx].contains(policy_id) {
                return false;
            }
            sets[idx].insert(Box::<str>::from(policy_id));
            return true;
        }
        let mut sets: [HashSet<Box<str>>; 2] = Default::default();
        sets[idx].insert(Box::<str>::from(policy_id));
        self.by_block.insert(Box::<str>::from(block_id), sets);
        true
    }
}

#[derive(Default)]
pub(super) struct ScenarioRunState {
    /// Per-block flat carry store (`spec/reserve-carry-path` §3.1).
    pub(super) carry: Mutex<HashMap<String, BlockCarryStore>>,
    /// Nanoseconds spent inside reserve firings during this scenario.
    pub(super) reserve_nanos: AtomicU64,
    /// Mutually exclusive reserve timing buckets summing to `reserve_nanos` (`#797c`).
    pub(super) reserve_firing_nanos: AtomicU64,
    pub(super) reserve_carry_nanos: AtomicU64,
    pub(super) reserve_no_work_nanos: AtomicU64,
    /// Counters tracking carry fast-path vs fallback routing (`#797c`).
    pub(super) carry_fast_path_policies: AtomicU64,
    pub(super) carry_fallback_path_policies: AtomicU64,
    /// Nanoseconds spent inside `run_block_month` during this scenario.
    pub(super) block_month_nanos: AtomicU64,
    /// Nanoseconds inside `step_one_policy`, summed across parallel policies.
    pub(super) liability_step_nanos: AtomicU64,
    /// Nanoseconds building and storing per-policy-month assurance observations,
    /// summed across parallel policies.
    pub(super) assurance_capture_nanos: AtomicU64,
    /// Nanoseconds in the single-threaded end-of-run drain and reconciliation.
    pub(super) reconciliation_nanos: AtomicU64,
    /// Per-`(policy_id, basis_name)` reserve-horizon-grading anchors.
    pub(super) grade_anchors: Mutex<HashMap<(String, String), GradeAnchors>>,
    /// Annual VM-20 §6.A.1 group-level SERT cache for this scenario.
    #[expect(clippy::type_complexity)]
    pub(super) group_sert_cache:
        Mutex<HashMap<(String, String, Vm20ReservingCategory), (u32, GroupExclusionDecision)>>,
    /// Count of group-level SERT evaluations executed during this scenario.
    pub(super) group_sert_evaluations: AtomicU64,
    /// Transient month-scoped precomputed VA reserves from fused cross-block GPU dispatch (`#445`).
    pub(super) precomputed_va_month: Mutex<HashMap<String, PrecomputedVaBlockResult>>,
    /// Per-`(block_id, alm_month)` VA pathwise AD Greeks staged during Phase 5.
    pub(super) va_block_greeks: Mutex<HashMap<(String, u32), HashMap<String, VaBlockGreeks>>>,
    /// Per-`(block_id, alm_month)` UL forward-mode AD Greeks staged during Phase 5.
    pub(super) ul_block_greeks: Mutex<HashMap<(String, u32), HashMap<String, UlBlockGreeks>>>,
    /// Per-policy inner-loop guaranteed-basis periods collected for audit policies.
    pub(super) audit_inner_loop_periods: Mutex<HashMap<String, (String, Vec<MonthlyPeriod>)>>,
    /// Aggregate stochastic reserve provenance drained into `RunManifest` (REQ-305).
    pub(super) stochastic_reserve_provenance: Mutex<BTreeMap<String, AggregateReserveProvenance>>,
    /// Per-scenario per-basis, per-family GPU valuation routing telemetry (`#751`).
    pub(super) gpu_routing: Mutex<GpuRoutingReport>,
    /// Deduplication set for structured `LapseTableTailCarryForward` warnings
    /// emitted once per `(block_id, basis_name, lapse_table_name)` per scenario (`#746`).
    pub(super) lapse_tail_carry_forward_notified: Mutex<HashSet<(String, String, String)>>,
    /// Deduplication set for first-occurrence per-policy `NlgFailure` and
    /// `Tax7702Violation` diagnostics keyed by `(block_id, category, policy_id)`
    /// per scenario (`#781`, `#796`).
    pub(super) reported_policy_diagnostics: Mutex<ReportedPolicyDiagnostics>,
    /// Per-`(block_id, alm_month)` Phase-2 population movement observations (`#633`).
    pub(super) population_observations:
        Mutex<BTreeMap<(String, u32), Vec<PolicyMonthPopulationObservation>>>,
    /// Per-block streaming inline `POP-01..03` accumulators and ID-safe cursors (`#790`).
    pub(super) inline_population: Mutex<BTreeMap<String, InlinePopulationBlock>>,
    /// Evaluated population policy-month count in inline mode (`#790`).
    pub(super) inline_population_obs_count: AtomicU64,
    /// First inline population cursor/policy/abort error in this scenario (`#790`).
    pub(super) inline_population_error: Mutex<Option<String>>,
    /// Per-`(block_id, alm_month)` Phase-2 contract-value observations (`#634`).
    pub(super) contract_value_observations:
        Mutex<BTreeMap<(String, u32), Vec<PolicyMonthContractValueObservation>>>,
    /// Per-block streaming inline `AV-01..03` accumulators and ID-safe cursors (`#791`).
    pub(super) inline_contract_value: Mutex<BTreeMap<String, InlineContractValueBlock>>,
    /// Evaluated contract-value policy-month count in inline mode (`#791`).
    pub(super) inline_contract_value_obs_count: AtomicU64,
    /// First inline contract-value cursor/policy/abort error in this scenario (`#791`).
    pub(super) inline_contract_value_error: Mutex<Option<String>>,
    /// Per-`(block_id, alm_month)` reinsurance observations captured across Phase 2/5 (`#636`).
    pub(super) reinsurance_observations:
        Mutex<BTreeMap<(String, u32), Vec<PolicyMonthReinsuranceObservation>>>,
    /// Per-`(block_id, alm_month)` independent reinsurance coverage roster (`#828`).
    pub(super) reinsurance_roster:
        Mutex<BTreeMap<(String, u32), Vec<actuarial_math::common::ReinsuranceCoveredObservation>>>,
    /// Per-`(block_id, alm_month)` per-treaty reserve credits captured in Phase 5 (`#636`).
    pub(super) reinsurance_credits_by_treaty:
        Mutex<super::reinsurance_reconciliation::TreatyCreditsByBlockMonth>,
    /// Per-block streaming inline `REI-01..02` accumulators and ALM posted-credit carry (`#787`).
    pub(super) inline_reinsurance: Mutex<BTreeMap<String, InlineReinsuranceBlock>>,
    /// Evaluated reinsurance policy-month observation count in inline mode (`#787`).
    pub(super) inline_reinsurance_obs_count: AtomicU64,
    /// Nonempty treaty-credit block-month count in inline mode (`#787`).
    pub(super) inline_reinsurance_credit_bm_count: AtomicU64,
    /// First error returned by `ReinsuranceInlineAccumulator::absorb_block_month` (`#787`).
    pub(super) inline_reinsurance_error: Mutex<Option<String>>,
    /// Per-`(block_id, alm_month)` valuation dates for reserve carry provenance (`#641`).
    /// Stored behind `Arc` and updated via `Arc::make_mut` so steady-state months avoid
    /// cloning the full per-block date map (`#758`).
    pub(super) reserve_month_dates: Mutex<BTreeMap<String, Arc<BTreeMap<u32, NaiveDate>>>>,
    /// Test-only count of `Arc::make_mut` full-map copy-on-write clones on `reserve_month_dates`.
    #[cfg(test)]
    pub(super) reserve_month_dates_full_clones: AtomicU64,
    /// Test-only history of `Arc::as_ptr` addresses observed per block (no strong refs retained).
    #[cfg(test)]
    pub(super) reserve_month_dates_ptrs: Mutex<BTreeMap<String, Vec<usize>>>,
    /// Test-only record of `CvScratch` instance IDs observed per Phase-2 chunk (`#796`).
    #[cfg(test)]
    pub(super) phase2_seen_scratch_ids: Mutex<Vec<u64>>,
    /// Test-only record of `DiagnosticCollector` instance IDs observed per Phase-2 chunk (`#796`).
    #[cfg(test)]
    pub(super) phase2_seen_collector_ids: Mutex<Vec<u64>>,
    /// Per-`(block_id, alm_month)` reserve coverage captures across Phase 5 (`#641`).
    pub(super) reserve_coverage_captures:
        Mutex<BTreeMap<(String, u32), super::reserve_coverage::BlockMonthReserveCoverageCapture>>,
    /// Per-block streaming inline `RSV-01..03` accumulators (`#782a`).
    pub(super) inline_reserve_coverage:
        Mutex<BTreeMap<String, actuarial_math::common::ReserveCoverageInlineAccumulator>>,
    /// Reusable per-block scratch buffers for inline streaming `reserve_coverage` (`#797b`).
    pub(super) inline_reserve_coverage_scratch:
        Mutex<HashMap<String, super::reserve_coverage::InlineReserveCoverageScratch>>,
    /// Test-only count of reserve-coverage records materialized for `audit_policy_ids` (`#797b`).
    #[cfg(test)]
    pub(super) inline_materialized_reserve_records: AtomicU64,
    /// Number of block-month captures absorbed into `inline_reserve_coverage` (`#782a`).
    pub(super) inline_reserve_coverage_count: AtomicU64,
    /// First error returned by `ReserveCoverageInlineAccumulator::absorb_block_month` (`#782a`).
    pub(super) inline_reserve_coverage_error: Mutex<Option<String>>,
    /// Production selected `audit_policy_ids` expected reserve units (`#782a`).
    pub(super) audit_expected_reserve_units:
        Mutex<BTreeMap<(String, u32), Vec<actuarial_math::common::ExpectedReserveUnit>>>,
    /// Production selected `audit_policy_ids` produced reserve observations (`#782a`).
    pub(super) audit_produced_reserve_observations:
        Mutex<BTreeMap<(String, u32), Vec<actuarial_math::common::ProducedReserveObservation>>>,
    /// Test-only flattened copy of `ProducedReserveObservation`s retained at
    /// end-of-run drain so pin tests can inspect actual `source_month` values (`#768`).
    #[cfg(test)]
    pub(super) retained_produced_reserve_observations:
        Mutex<Vec<actuarial_math::common::ProducedReserveObservation>>,
    /// Test-only flattened copy of `ExpectedReserveUnit`s retained before by-value drain (`#758`).
    #[cfg(test)]
    pub(super) retained_expected_reserve_units:
        Mutex<Vec<actuarial_math::common::ExpectedReserveUnit>>,
    /// Test-only record of `(month, parallel_policies)` executed inside `capture_block_month_reserve_coverage`.
    #[cfg(test)]
    pub(super) reserve_coverage_capture_modes: Mutex<Vec<(u32, bool)>>,
    /// Per-block asset holding continuity trackers across marched months (`#638`).
    pub(super) asset_block_trackers:
        Mutex<HashMap<String, super::asset_reconciliation::BlockAssetTracker>>,
    /// Per-`(block_id, alm_month)` Phase-3/3a/4/6 asset captures (`#638`).
    pub(super) asset_captures:
        Mutex<BTreeMap<(String, u32), super::asset_reconciliation::BlockMonthAssetCapture>>,
    /// Bitmask of [`AlmEvidence`] mutexes poisoned or tainted during this scenario (`#764`).
    pub(super) evidence_poisoned: AtomicU32,
    /// Bitmask of [`AlmEvidence`] mutexes for which a `Critical` diagnostic has
    /// already been emitted during this scenario (`#764`).
    pub(super) evidence_diag_emitted: AtomicU32,
    /// Dedupe set so repeated insertions for the same `(evidence, block_id, month)`
    /// (e.g. multiple VA cohorts) emit exactly one `Critical` diagnostic (`#764`).
    pub(super) evidence_diag_keys: Mutex<HashSet<(AlmEvidence, String, u32)>>,
}

impl ScenarioRunState {
    /// Returns true on first taint.
    pub(super) fn taint(&self, evidence: AlmEvidence) -> bool {
        (self
            .evidence_poisoned
            .fetch_or(evidence.bit(), Ordering::AcqRel)
            & evidence.bit())
            == 0
    }
    pub(super) fn record_evidence_poison(
        &self,
        collector: &DiagnosticCollector,
        err: &EvidenceLockPoisoned,
        ev: AlmEvidence,
        block_id: &str,
        month: u32,
    ) {
        self.evidence_diag_emitted
            .fetch_or(ev.bit(), Ordering::AcqRel);
        if let Ok(mut seen) = self.evidence_diag_keys.lock()
            && !seen.insert((ev, block_id.to_string(), month))
        {
            return;
        }
        record_evidence_poisoned(collector, err, block_id, month);
    }
    /// True if `ev` already emitted a diagnostic during this scenario.
    pub(super) fn has_emitted_diagnostic(&self, ev: AlmEvidence) -> bool {
        (self.evidence_diag_emitted.load(Ordering::Acquire) & ev.bit()) != 0
    }
    pub(super) fn is_directly_poisoned(&self, ev: AlmEvidence) -> bool {
        (self.evidence_poisoned.load(Ordering::Acquire) & ev.bit()) != 0
    }
    pub(super) fn is_tainted(&self, ev: AlmEvidence) -> bool {
        self.is_directly_poisoned(ev) || ev.depends_on().iter().any(|&dep| self.is_tainted(dep))
    }
    /// Insert into a `(block_id, month)` evidence map, failing closed on poison.
    pub(super) fn insert_bm<V>(
        &self,
        mutex: &Mutex<BTreeMap<(String, u32), V>>,
        ev: AlmEvidence,
        bm: (&str, u32),
        value: V,
        collector: &DiagnosticCollector,
    ) {
        match self.lock_evidence(mutex, ev) {
            Ok(mut map) => {
                map.insert((bm.0.to_string(), bm.1), value);
            }
            Err(err) => self.record_evidence_poison(collector, &err, ev, bm.0, bm.1),
        }
    }
    /// Lock an evidence mutex without `into_inner()`, tainting on poison.
    pub(super) fn lock_evidence<'s, T>(
        &'s self,
        mutex: &'s Mutex<T>,
        ev: AlmEvidence,
    ) -> Result<MutexGuard<'s, T>, EvidenceLockPoisoned> {
        mutex.lock().map_err(|_| {
            self.taint(ev);
            EvidenceLockPoisoned::new(ev)
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::AlmOrchestrator;
    use super::*;
    use actuarial_math::gpvad::{AccumulationMode, ReserveModelTier};

    pub(in crate::alm) fn dummy_prov() -> AggregateReserveProvenance {
        AggregateReserveProvenance {
            regulatory_basis: "vm21_ag43".to_string(),
            starting_asset_basis: "account_value".to_string(),
            starting_assets: 1000.0,
            discount_path_source: "risk_free".to_string(),
            cash_flow_timing: "end_of_month".to_string(),
            cte_level: 0.70,
            num_scenarios: 4,
            allocation_basis: "account_value".to_string(),
            num_tiles: 1,
            accumulation_mode: AccumulationMode::ExactCpuF64,
            post_cte_adjustment: 0.0,
            earned_rate_source: None,
            model_tier: ReserveModelTier::SimplifiedKernel,
        }
    }

    #[test]
    fn begin_scenario_run_replaces_scenario_state_while_preserving_run_caches() {
        let orch = AlmOrchestrator::new(HashMap::new());
        // Populate both per-scenario state and cross-scenario caches.
        let s1 = orch.scenario_state();
        s1.reserve_nanos.store(1234, Ordering::Relaxed);
        s1.reserve_firing_nanos.store(1000, Ordering::Relaxed);
        s1.reserve_carry_nanos.store(200, Ordering::Relaxed);
        s1.reserve_no_work_nanos.store(34, Ordering::Relaxed);
        s1.carry_fast_path_policies.store(77, Ordering::Relaxed);
        s1.carry_fallback_path_policies.store(5, Ordering::Relaxed);
        s1.block_month_nanos.store(5678, Ordering::Relaxed);
        s1.liability_step_nanos.store(11, Ordering::Relaxed);
        s1.assurance_capture_nanos.store(22, Ordering::Relaxed);
        s1.reconciliation_nanos.store(33, Ordering::Relaxed);
        s1.group_sert_evaluations.store(3, Ordering::Relaxed);
        orch.record_provenance_entries(
            [("BLK_m1".to_string(), dummy_prov())],
            &DiagnosticCollector::new(),
            "BLK",
            1,
        );
        s1.gpu_routing.lock().unwrap().record(
            "statutory",
            "ul_standard",
            actuarial_math::common::GpuRoutingBucket::CpuMirror,
        );
        orch.caches
            .va_scenario_cache_hits
            .store(7, Ordering::Relaxed);
        orch.caches
            .va_batched_gpu_dispatches
            .store(2, Ordering::Relaxed);
        orch.set_outer_scenario_index(5);

        // Starting a new scenario allocates a fresh ScenarioRunState (distinct Arc)
        // while keeping cross-scenario caches intact.
        orch.begin_scenario_run();
        let s2 = orch.scenario_state();
        assert!(!Arc::ptr_eq(&s1, &s2));
        assert_eq!(s2.reserve_nanos.load(Ordering::Relaxed), 0);
        assert_eq!(s2.reserve_firing_nanos.load(Ordering::Relaxed), 0);
        assert_eq!(s2.reserve_carry_nanos.load(Ordering::Relaxed), 0);
        assert_eq!(s2.reserve_no_work_nanos.load(Ordering::Relaxed), 0);
        assert_eq!(s2.carry_fast_path_policies.load(Ordering::Relaxed), 0);
        assert_eq!(s2.carry_fallback_path_policies.load(Ordering::Relaxed), 0);
        assert_eq!(s2.block_month_nanos.load(Ordering::Relaxed), 0);
        assert_eq!(s2.liability_step_nanos.load(Ordering::Relaxed), 0);
        assert_eq!(s2.assurance_capture_nanos.load(Ordering::Relaxed), 0);
        assert_eq!(s2.reconciliation_nanos.load(Ordering::Relaxed), 0);
        assert_eq!(s2.group_sert_evaluations.load(Ordering::Relaxed), 0);
        assert!(orch.stochastic_reserve_provenance().unwrap().is_empty());
        assert_eq!(s2.gpu_routing.lock().unwrap().total_units(), 0);
        assert_eq!(s2.evidence_poisoned.load(Ordering::Acquire), 0);
        assert_eq!(orch.va_scenario_cache_stats(), (7, 0));
        assert_eq!(orch.va_batched_gpu_dispatch_count(), 2);
        assert_eq!(orch.current_outer_scenario_index(), 5);

        // Poisoning taint is also cleared on begin_scenario_run.
        s2.taint(AlmEvidence::StochasticReserveProvenance);
        s2.taint(AlmEvidence::GpuRouting);
        assert!(orch.stochastic_reserve_provenance().is_err());
        orch.begin_scenario_run();
        assert!(orch.stochastic_reserve_provenance().unwrap().is_empty());
        assert!(!orch.scenario_state().is_tainted(AlmEvidence::GpuRouting));

        // Full reset clears cross-scenario caches too.
        orch.reset_run_state();
        assert_eq!(orch.va_scenario_cache_stats(), (0, 0));
        assert_eq!(orch.va_batched_gpu_dispatch_count(), 0);
        assert_eq!(orch.current_outer_scenario_index(), 0);
    }
}
