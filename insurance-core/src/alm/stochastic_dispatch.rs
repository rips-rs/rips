//! Shared stochastic inner-loop reserve dispatch shell (`#600`).
//!
//! Consolidates the common invariants shared across `KernelId::UlStandard`,
//! `KernelId::VariableAnnuity`, `KernelId::Rila`, and `KernelId::Iul`:
//! - All-or-nothing block CTE eligibility gating (`CteAggregationGrouping`) that
//!   remains invariant to dispatch order and `already_dispatched` state.
//! - Subgroup basis discovery and deterministic provenance key formatting.
//! - All-or-nothing staged commit into `pre_reserves`, orchestrator provenance,
//!   and a single unified [`StochasticDispatchOutcome`].
//! - Local-GPU dispatch with structured `KernelFallback` warning and IR CPU
//!   mirror fallback.
//!
//! Product-specific packing, table construction, remote `ReserveDispatcher`
//! transport (UL), and cross-block precompute / AD Greeks hooks (VA) stay in
//! their respective product adapters behind this shell.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use actuarial_math::common::GpuRoutingBucket;
use actuarial_math::gpvad::{AggregateReserveProvenance, CteAggregationGrouping, ReserveModelTier};
use chrono::NaiveDate;
use flexible_engine::InnerLoopConfig;

use super::inner_loop::ReserveComputeContext;
use super::reserve_backstops::{
    GpuRoutingRefusal, KernelRefusalReason, StochasticCoverageTracker, StochasticKernelFamily,
};
use super::reserve_dispatch::BatchGpuExecution;
use super::va_inner_loop::VaCarrySeed;
use super::{AlmOrchestrator, PolicyStateEntry};
use crate::diagnostics::{
    Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};

/// Routing outcome from one simplified-kernel dispatcher for a block-month (`#751`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum FamilyRouting {
    #[default]
    NotPresent,
    Refused(GpuRoutingRefusal),
    Executed(BTreeMap<String, GpuRoutingBucket>),
}

/// Precedence: `dispatch_failed` > other refusal > `CpuMirror` > `Dispatched` (`#751`).
pub(super) fn merge_routing_bucket(existing: &mut GpuRoutingBucket, incoming: GpuRoutingBucket) {
    let sev = |b: &GpuRoutingBucket| match b {
        GpuRoutingBucket::Dispatched(_) => 0_u8,
        GpuRoutingBucket::CpuMirror => 1,
        GpuRoutingBucket::Refused(r) if r == "dispatch_failed" => 3,
        GpuRoutingBucket::Refused(_) => 2,
    };
    if sev(&incoming) > sev(existing) {
        *existing = incoming;
    }
}

fn refused_bucket(r: GpuRoutingRefusal) -> GpuRoutingBucket {
    GpuRoutingBucket::Refused(r.key().into_owned())
}

/// Pure classifier for local kernel execution (`VA`, `RILA`, `IUL`) (`#751`).
pub(super) fn classify_execution(
    prefer_gpu: bool,
    used_gpu: bool,
    gpu_compiled: bool,
    executor: &str,
) -> GpuRoutingBucket {
    if used_gpu {
        GpuRoutingBucket::Dispatched(executor.to_string())
    } else if !prefer_gpu {
        GpuRoutingBucket::CpuMirror
    } else if !gpu_compiled {
        refused_bucket(GpuRoutingRefusal::GpuNotCompiled)
    } else {
        refused_bucket(GpuRoutingRefusal::DispatchFailed)
    }
}

/// Pure classifier for UL `BatchResult`; returns `None` when explicit
/// [`BatchGpuExecution`] evidence contradicts `used_gpu` (`#751`).
pub(super) fn classify_ul_batch_execution(
    executor: &str,
    dispatcher_has_gpu: bool,
    dispatcher_has_local_gpu: bool,
    used_gpu: bool,
    gpu_execution: Option<BatchGpuExecution>,
    local_gpu_compiled: bool,
) -> Option<GpuRoutingBucket> {
    use BatchGpuExecution as Ev;
    use GpuRoutingBucket as B;
    use GpuRoutingRefusal as R;
    if let Some(ev) = gpu_execution {
        return ev.matches_used_gpu(used_gpu).then(|| match ev {
            Ev::GpuDispatched => B::Dispatched(executor.to_string()),
            Ev::CpuMirror => B::CpuMirror,
            Ev::GpuNotCompiled => refused_bucket(R::GpuNotCompiled),
            Ev::DispatchFailed => refused_bucket(R::DispatchFailed),
        });
    }
    if !dispatcher_has_local_gpu {
        return Some(if used_gpu {
            B::Dispatched(executor.to_string())
        } else {
            B::CpuMirror
        });
    }
    Some(classify_execution(
        dispatcher_has_gpu,
        used_gpu,
        local_gpu_compiled,
        executor,
    ))
}

/// Validate that a UL `BatchResult`'s `"stochastic"` reserves are finite,
/// free of duplicate `policy_id`s, and match `basis_eligible` 1-to-1 (`#751`).
pub(super) fn validate_ul_batch_reserves<'a>(
    reserves: &'a [(String, f64)],
    basis_eligible: &[&PolicyStateEntry],
) -> Option<HashMap<&'a str, f64>> {
    let mut by_id = HashMap::with_capacity(reserves.len());
    for (id, r) in reserves {
        if !r.is_finite() || by_id.insert(id.as_str(), *r).is_some() {
            return None;
        }
    }
    let mut matched = HashSet::with_capacity(basis_eligible.len());
    for entry in basis_eligible {
        let id = entry.policy_id.as_str();
        if !by_id.contains_key(id) || !matched.insert(id) {
            return None;
        }
    }
    (matched.len() == by_id.len()).then_some(by_id)
}

/// Economic-input firing gate matching the four dispatchers (`#751`): UL/IUL
/// require CIR `factor_values`; VA uses `risk_free_rate`/fallback; RILA always
/// enters its dispatcher (refusing on missing factors).
pub(super) fn family_can_fire(family: StochasticKernelFamily, has_factor_values: bool) -> bool {
    match family {
        StochasticKernelFamily::UlStandard | StochasticKernelFamily::Iul => has_factor_values,
        StochasticKernelFamily::VariableAnnuity | StochasticKernelFamily::Rila => true,
    }
}

/// Unified outcome returned by every block-level stochastic reserve dispatcher
/// (`UlStandard`, `VariableAnnuity`, `Rila`, `Iul`, and `FullEngine` VA/RILA
/// passes).
#[derive(Default)]
pub(super) struct StochasticDispatchOutcome {
    /// Policy IDs completely valued by this pass (skipped by downstream loops).
    pub dispatched_ids: HashSet<String>,
    /// Policy IDs whose `FullEngine` valuation explicitly failed (#496 / H5).
    /// Skipped by the UL `eval_policy` loop so they never log spurious
    /// `"Product key not found"` errors, while remaining unrecorded in
    /// `StochasticCoverageTracker` so completeness diagnostics fire loudly.
    pub failed_ids: HashSet<String>,
    /// Basis names evaluated on `ReserveModelTier::SimplifiedKernel`.
    pub gpu_bases: HashSet<String>,
    /// Per-policy carry seeds to record into the block's `CarryStore`.
    pub carry_seeds: Vec<VaCarrySeed>,
    /// Derived reserve observations emitted by dispatched policies (`#641`).
    pub derived_observations: Vec<actuarial_math::common::ProducedReserveObservation>,
    /// Compact derived reserve observations for `InlineInvariants` (`#797b`).
    pub derived_compact_observations: Vec<super::reserve_coverage::CompactReserveObs>,
    /// Typed GPU routing telemetry outcome for simplified-kernel passes (`#751`).
    pub routing: FamilyRouting,
}

impl StochasticDispatchOutcome {
    pub(super) fn refused(refusal: GpuRoutingRefusal) -> Self {
        Self {
            routing: FamilyRouting::Refused(refusal),
            ..Default::default()
        }
    }

    pub(super) fn refused_mech(key: &'static str) -> Self {
        Self::refused(GpuRoutingRefusal::IneligibleMechanic(key))
    }

    pub(super) fn refused_r(reason: KernelRefusalReason) -> Self {
        Self::refused_mech(reason.key())
    }

    pub(super) fn record_executed_basis(&mut self, basis: String, bucket: GpuRoutingBucket) {
        if let FamilyRouting::Executed(m) = &mut self.routing {
            insert_routing_bucket(m, basis, bucket);
        } else {
            self.routing = FamilyRouting::Executed(BTreeMap::from([(basis, bucket)]));
        }
    }
}

pub(super) fn insert_routing_bucket(
    map: &mut BTreeMap<String, GpuRoutingBucket>,
    basis: String,
    bucket: GpuRoutingBucket,
) {
    map.entry(basis)
        .and_modify(|e| merge_routing_bucket(e, bucket.clone()))
        .or_insert(bucket);
}

/// All-or-nothing staging buffer for per-subgroup / per-basis reserve outputs.
///
/// Product adapters push each computed `(basis_name, provenance_key, reserve,
/// provenance)` plus its carry seeds and policy IDs into this buffer; if any
/// later basis or subgroup fails or falls back, dropping the buffer leaves
/// `pre_reserves` and `stochastic_reserve_provenance` untouched.
#[derive(Default)]
pub(super) struct StagedDispatchCommit {
    reserves: Vec<(String, String, f64, AggregateReserveProvenance)>,
    carry: Vec<VaCarrySeed>,
    ids: HashSet<String>,
    routing: BTreeMap<String, GpuRoutingBucket>,
}

impl StagedDispatchCommit {
    /// Stage one subgroup/basis reserve calculation for atomic commit.
    pub(super) fn push_basis(
        &mut self,
        basis_name: String,
        provenance_key: String,
        total_reserve: f64,
        provenance: AggregateReserveProvenance,
        carry_seeds: Vec<VaCarrySeed>,
        policy_ids: impl IntoIterator<Item = String>,
    ) {
        self.reserves
            .push((basis_name, provenance_key, total_reserve, provenance));
        self.carry.extend(carry_seeds);
        self.ids.extend(policy_ids);
    }

    pub(super) fn push_basis_routing(&mut self, basis_name: String, bucket: GpuRoutingBucket) {
        insert_routing_bucket(&mut self.routing, basis_name, bucket);
    }

    /// Atomically commit all staged reserves, provenance entries, carry seeds,
    /// and dispatched policy IDs into `pre_reserves` and `orchestrator`.
    ///
    /// When `tag_gpu_bases` is `true` (`SimplifiedKernel` paths), every
    /// committed basis is added to `outcome.gpu_bases` and `outcome.routing`
    /// receives `FamilyRouting::Executed(self.routing)`.
    pub(super) fn commit(
        self,
        orchestrator: &AlmOrchestrator,
        pre_reserves: &mut HashMap<String, f64>,
        tag_gpu_bases: bool,
        collector: &DiagnosticCollector,
        block_id: &str,
        alm_month: u32,
    ) -> StochasticDispatchOutcome {
        let mut outcome = StochasticDispatchOutcome::default();
        let mut prov_entries = Vec::with_capacity(self.reserves.len());
        for (basis_name, prov_key, total_reserve, prov) in self.reserves {
            *pre_reserves.entry(basis_name.clone()).or_insert(0.0) += total_reserve;
            prov_entries.push((prov_key, prov));
            if tag_gpu_bases {
                outcome.gpu_bases.insert(basis_name);
            }
        }
        if !prov_entries.is_empty() {
            orchestrator.record_provenance_entries(prov_entries, collector, block_id, alm_month);
        }
        outcome.carry_seeds = self.carry;
        outcome.dispatched_ids = self.ids;
        if tag_gpu_bases {
            outcome.routing = FamilyRouting::Executed(self.routing);
        }
        outcome
    }
}

/// Aggregated outcome of running every block-level stochastic pre-pass
/// (`UlStandard`, `VariableAnnuity`, `Rila`, `Iul`, plus `FullEngine` VA/RILA
/// passes) for one `(block_id, alm_month)`.
pub(super) struct BlockStochasticPassOutcome<'p> {
    pub pre_reserves: HashMap<String, f64>,
    pub dispatched_ids: HashSet<String>,
    /// Policy IDs to skip in the per-policy UL `eval_policy` loop
    /// (`dispatched_ids ∪ failed_ids`).
    pub skip_ul_ids: HashSet<String>,
    pub dispatched_bases: Vec<String>,
    pub dispatched_carry_seeds: Vec<(VaCarrySeed, ReserveModelTier)>,
    pub pre_derived_observations: Vec<actuarial_math::common::ProducedReserveObservation>,
    pub pre_derived_compact: Vec<super::reserve_coverage::CompactReserveObs>,
    pub coverage: StochasticCoverageTracker<'p>,
}

impl<'p> BlockStochasticPassOutcome<'p> {
    fn new(
        policies: &'p [PolicyStateEntry],
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
    ) -> Self {
        Self {
            pre_reserves: HashMap::new(),
            dispatched_ids: HashSet::new(),
            skip_ul_ids: HashSet::new(),
            dispatched_bases: Vec::new(),
            dispatched_carry_seeds: Vec::new(),
            pre_derived_observations: Vec::new(),
            pre_derived_compact: Vec::new(),
            coverage: StochasticCoverageTracker::new(policies, inner_loop_configs),
        }
    }

    fn merge_outcome(&mut self, outcome: StochasticDispatchOutcome, tier: ReserveModelTier) {
        self.dispatched_ids.extend(outcome.dispatched_ids);
        self.skip_ul_ids.extend(outcome.failed_ids);
        for b in outcome.gpu_bases {
            if !self.dispatched_bases.contains(&b) {
                self.dispatched_bases.push(b);
            }
        }
        for seed in outcome.carry_seeds {
            self.coverage
                .record_by_idx(seed.policy_idx, &seed.basis_name);
            self.dispatched_carry_seeds.push((seed, tier));
        }
        self.pre_derived_observations
            .extend(outcome.derived_observations);
        self.pre_derived_compact
            .extend(outcome.derived_compact_observations);
    }

    fn finalize_skip_set(&mut self) {
        self.skip_ul_ids.extend(self.dispatched_ids.iter().cloned());
    }
}

impl AlmOrchestrator {
    pub(super) fn dispatcher_name(&self) -> &str {
        self.reserve_dispatcher
            .as_ref()
            .map_or("local", |d| d.name())
    }

    /// Classify a policy into its simplified stochastic kernel family (`#751`).
    pub(super) fn stochastic_kernel_family(
        &self,
        entry: &PolicyStateEntry,
    ) -> Option<StochasticKernelFamily> {
        use StochasticKernelFamily as F;
        let product = self.products.get(&entry.product_key)?;
        if let Some(ul) = product.as_universal_life() {
            return Some(if ul.indexed_crediting.is_some() {
                F::Iul
            } else {
                F::UlStandard
            });
        }
        let da = product.as_deferred_annuity()?;
        da.template
            .as_variable()
            .map(|_| F::VariableAnnuity)
            .or_else(|| da.template.as_rila().map(|_| F::Rila))
    }

    /// Enumerate distinct firing `(family, basis_name)` units for one block-month (`#751`).
    pub(super) fn firing_kernel_units<'a>(
        &self,
        policies: &[PolicyStateEntry],
        alm_month: u32,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        has_factor_values: bool,
    ) -> BTreeSet<(StochasticKernelFamily, String)> {
        let mut units = BTreeSet::new();
        for entry in policies {
            let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
                continue;
            };
            if !entry.state.is_inforce()
                || cfg.stochastic.is_none()
                || !cfg
                    .frequency
                    .should_fire_for(alm_month, entry.state.policy_month)
            {
                continue;
            }
            if let Some(family) = self.stochastic_kernel_family(entry)
                && family_can_fire(family, has_factor_values)
            {
                units.extend(
                    cfg.valuations
                        .iter()
                        .map(|v| (family, v.basis_name.clone())),
                );
            }
        }
        units
    }

    pub(super) fn record_pass_gpu_routing(
        &self,
        firing_units: BTreeSet<(StochasticKernelFamily, String)>,
        family_routings: Option<[FamilyRouting; 4]>,
        block_id: &str,
        alm_month: u32,
        collector: &DiagnosticCollector,
    ) {
        if firing_units.is_empty() {
            return;
        }
        let scenario = self.scenario_state();
        let mut report = match scenario.lock_evidence(
            &scenario.gpu_routing,
            super::run_state::AlmEvidence::GpuRouting,
        ) {
            Ok(guard) => guard,
            Err(err) => {
                scenario.record_evidence_poison(
                    collector,
                    &err,
                    super::run_state::AlmEvidence::GpuRouting,
                    block_id,
                    alm_month,
                );
                return;
            }
        };
        let inc = || refused_bucket(GpuRoutingRefusal::IncompleteDispatch);
        for (family, basis) in firing_units {
            let bucket = match &family_routings {
                None => refused_bucket(GpuRoutingRefusal::HorizonFullEngine),
                Some(rs) => match &rs[family as usize] {
                    FamilyRouting::Refused(x) => refused_bucket(*x),
                    FamilyRouting::Executed(m) => m.get(&basis).cloned().unwrap_or_else(inc),
                    FamilyRouting::NotPresent => {
                        debug_assert!(
                            false,
                            "gpu_routing wiring bug: {family:?} '{basis}' on '{block_id}' m{alm_month}"
                        );
                        inc()
                    }
                },
            };
            report.record(basis, family.key(), bucket);
        }
    }

    /// Execute all registered block-level stochastic reserve dispatchers for one
    /// `(block_id, alm_month)` in canonical order (`#600`):
    /// 1. When `selected_tier == SimplifiedKernel` and a `reserve_dispatcher` is
    ///    attached: UL (`&dyn ReserveDispatcher`, local or remote), VA (local GPU
    ///    or fused cross-block precompute + AD Greeks), RILA, and IUL.
    /// 2. Always: `FullEngine` VA (+ VA Greeks CPU fallback hook) and `FullEngine`
    ///    RILA for any firing VA/RILA policies not dispatched above.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn run_stochastic_dispatch_pass<'a, 'p>(
        &self,
        policies: &'p [PolicyStateEntry],
        alm_month: u32,
        valuation_date: NaiveDate,
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
        block_id: &str,
        collector: &DiagnosticCollector,
        reserve_ctx: &ReserveComputeContext<'_>,
    ) -> BlockStochasticPassOutcome<'p> {
        let mut pass = BlockStochasticPassOutcome::new(policies, inner_loop_configs);

        // Horizon-based tier selection (spec/gpu-kernel-parity A6): inside the
        // liquidity-planning window (`alm_month <= full_mechanics_horizon_months`)
        // reserves run through `ReserveModelTier::FullEngine` regardless of
        // whether a GPU/remote `reserve_dispatcher` is configured.
        let selected_tier = super::reserve_dispatch::select_reserve_model_tier(
            alm_month,
            self.full_mechanics_horizon_months,
            self.reserve_dispatcher.is_some(),
        );

        let firing_units = if self.reserve_dispatcher.is_some() {
            self.firing_kernel_units(
                policies,
                alm_month,
                inner_loop_configs,
                reserve_ctx.econ.factor_values.is_some(),
            )
        } else {
            BTreeSet::new()
        };

        if selected_tier == ReserveModelTier::SimplifiedKernel
            && let Some(dispatcher) = &self.reserve_dispatcher
        {
            let ul_outcome = self.dispatch_stochastic_reserves(
                dispatcher.as_ref(),
                policies,
                alm_month,
                valuation_date,
                inner_loop_configs,
                block_id,
                collector,
                reserve_ctx,
                &mut pass.pre_reserves,
            );
            let ul_r = ul_outcome.routing.clone();
            pass.merge_outcome(ul_outcome, ReserveModelTier::SimplifiedKernel);

            let va_outcome = self.dispatch_va_stochastic_reserves(
                policies,
                alm_month,
                inner_loop_configs,
                block_id,
                selected_tier,
                reserve_ctx,
                &pass.dispatched_ids,
                collector,
                &mut pass.pre_reserves,
            );
            let va_r = va_outcome.routing.clone();
            pass.merge_outcome(va_outcome, ReserveModelTier::SimplifiedKernel);

            let rila_outcome = self.dispatch_rila_stochastic_reserves(
                policies,
                alm_month,
                inner_loop_configs,
                block_id,
                selected_tier,
                reserve_ctx,
                &pass.dispatched_ids,
                collector,
                &mut pass.pre_reserves,
            );
            let rila_r = rila_outcome.routing.clone();
            pass.merge_outcome(rila_outcome, ReserveModelTier::SimplifiedKernel);

            let iul_outcome = self.dispatch_iul_stochastic_reserves(
                policies,
                alm_month,
                valuation_date,
                inner_loop_configs,
                block_id,
                selected_tier,
                reserve_ctx,
                &pass.dispatched_ids,
                collector,
                &mut pass.pre_reserves,
            );
            let iul_r = iul_outcome.routing.clone();
            pass.merge_outcome(iul_outcome, ReserveModelTier::SimplifiedKernel);

            self.record_pass_gpu_routing(
                firing_units,
                Some([ul_r, va_r, rila_r, iul_r]),
                block_id,
                alm_month,
                collector,
            );
        } else if self.reserve_dispatcher.is_some() {
            self.record_pass_gpu_routing(firing_units, None, block_id, alm_month, collector);
        }

        // FullEngine VA stochastic reserve path (B4) + VA Greeks CPU fallback hook.
        let va_full_outcome = self.compute_va_full_engine_stochastic_reserves(
            policies,
            alm_month,
            inner_loop_configs,
            block_id,
            reserve_ctx,
            &pass.dispatched_ids,
            collector,
            &mut pass.pre_reserves,
        );
        if self.active_va_greeks_config().is_some()
            && !va_full_outcome.dispatched_ids.is_empty()
            && !self.has_va_block_greeks(block_id, alm_month)
        {
            self.compute_va_block_greeks_cpu_fallback(
                policies,
                alm_month,
                inner_loop_configs,
                block_id,
                reserve_ctx,
                collector,
            );
        }
        pass.merge_outcome(va_full_outcome, ReserveModelTier::FullEngine);

        // FullEngine RILA stochastic reserve path (F1/F2).
        let rila_full_outcome = self.compute_rila_full_engine_stochastic_reserves(
            policies,
            alm_month,
            inner_loop_configs,
            block_id,
            reserve_ctx,
            &pass.dispatched_ids,
            collector,
            &mut pass.pre_reserves,
        );
        pass.merge_outcome(rila_full_outcome, ReserveModelTier::FullEngine);

        pass.finalize_skip_set();
        pass
    }
}

/// Classification of one firing in-force stochastic policy for a target kernel
/// family.
pub(super) enum FamilyClassification {
    /// Policy belongs to another product family (triggers mixed-family block
    /// refusal under [`CteAggregationGrouping::Block`]).
    Other,
    /// Policy belongs to this kernel family and is either eligible (`Ok(())`)
    /// or refused with a static reason string (`Err(reason)`).
    Member(Result<(), &'static str>),
}

/// Outcome of block-level stochastic kernel eligibility screening.
pub(super) enum BlockEligibility<'p> {
    /// No firing stochastic policies of this family exist in the block.
    Empty,
    /// At least one policy or mixed-family constraint refused kernel dispatch;
    /// a structured `KernelFallback` warning has already been recorded.
    Refused(GpuRoutingRefusal),
    /// All firing stochastic policies of this family are eligible.
    Eligible(Vec<(usize, &'p PolicyStateEntry)>),
}

/// Pure screening result before any caller-specific diagnostic emission.
pub(super) enum ScreenedEligibility<'p> {
    /// No firing stochastic policies of this family exist in the block.
    Empty,
    /// One or more policies or mixed-family rules refused kernel dispatch;
    /// carries deterministic, sorted refusal reason strings plus the typed
    /// [`GpuRoutingRefusal`] (mechanic refusals take precedence over mixed-block).
    Refused {
        reasons: Vec<&'static str>,
        refusal: GpuRoutingRefusal,
    },
    /// All firing stochastic policies of this family are eligible.
    Eligible(Vec<(usize, &'p PolicyStateEntry)>),
}

/// Pure eligibility + mixed-family block CTE screening shared across UL, VA,
/// RILA, and IUL (including VA's cross-block batched precompute and VA Greeks
/// fallbacks).
///
/// Inspects **all** firing stochastic policies *before* filtering
/// `already_dispatched`, so mixed-family detection under
/// `CteAggregationGrouping::Block` is strictly invariant to dispatch order and
/// dispatcher presence (F3).
pub(super) fn screen_block_eligibility<'p, 'a, F>(
    policies: &'p [PolicyStateEntry],
    alm_month: u32,
    inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
    already_dispatched: Option<&HashSet<String>>,
    cte_grouping: CteAggregationGrouping,
    mixed_block_reason: &'static str,
    mut classify: F,
) -> ScreenedEligibility<'p>
where
    F: FnMut(&'p PolicyStateEntry, &InnerLoopConfig<'a>) -> FamilyClassification,
{
    let mut eligible: Vec<(usize, &'p PolicyStateEntry)> = Vec::new();
    let mut has_other_stochastic = false;
    let mut unsupported_reasons: BTreeSet<&'static str> = BTreeSet::new();

    for (idx, entry) in policies.iter().enumerate() {
        if !entry.state.is_inforce() {
            continue;
        }
        let Some(cfg) = inner_loop_configs.get(&entry.product_key) else {
            continue;
        };
        if cfg.stochastic.is_none()
            || !cfg
                .frequency
                .should_fire_for(alm_month, entry.state.policy_month)
        {
            continue;
        }
        match classify(entry, cfg) {
            FamilyClassification::Other => {
                has_other_stochastic = true;
            }
            FamilyClassification::Member(res) => {
                if already_dispatched.is_some_and(|set| set.contains(&entry.policy_id)) {
                    continue;
                }
                match res {
                    Ok(()) => eligible.push((idx, entry)),
                    Err(reason) => {
                        unsupported_reasons.insert(reason);
                    }
                }
            }
        }
    }

    if eligible.is_empty() && unsupported_reasons.is_empty() {
        return ScreenedEligibility::Empty;
    }
    // Mechanic refusals take deterministic precedence (BTreeSet order) over
    // mixed-family block refusals while preserving identical diagnostic text.
    let first_mechanic_reason = unsupported_reasons.iter().next().copied();
    if has_other_stochastic && cte_grouping == CteAggregationGrouping::Block {
        unsupported_reasons.insert(mixed_block_reason);
    }
    if !unsupported_reasons.is_empty() {
        let refusal = match first_mechanic_reason {
            Some(reason) => GpuRoutingRefusal::IneligibleMechanic(reason),
            None => GpuRoutingRefusal::MixedFamilyBlock,
        };
        return ScreenedEligibility::Refused {
            reasons: unsupported_reasons.into_iter().collect(),
            refusal,
        };
    }
    ScreenedEligibility::Eligible(eligible)
}

/// Collect firing in-force policies belonging to one stochastic kernel family
/// while enforcing mixed-family all-or-nothing block CTE invariance (F3) and
/// emitting the canonical `KernelFallback` warning on refusal.
#[expect(clippy::too_many_arguments)]
pub(super) fn collect_block_eligibility<'p, 'a, F>(
    policies: &'p [PolicyStateEntry],
    alm_month: u32,
    inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
    already_dispatched: &HashSet<String>,
    cte_grouping: CteAggregationGrouping,
    family_label: &str,
    kernel_label: &str,
    mixed_block_reason: &'static str,
    block_id: &str,
    collector: &DiagnosticCollector,
    classify: F,
) -> BlockEligibility<'p>
where
    F: FnMut(&'p PolicyStateEntry, &InnerLoopConfig<'a>) -> FamilyClassification,
{
    match screen_block_eligibility(
        policies,
        alm_month,
        inner_loop_configs,
        Some(already_dispatched),
        cte_grouping,
        mixed_block_reason,
        classify,
    ) {
        ScreenedEligibility::Empty => BlockEligibility::Empty,
        ScreenedEligibility::Refused {
            reasons: reasons_str,
            refusal,
        } => {
            record_alm_warning(
                collector,
                DiagnosticCategory::KernelFallback,
                block_id,
                alm_month,
                format!(
                    "routing {family_label} block '{block_id}' to FullEngine instead of {kernel_label} \
                     to preserve block-level CTE ({})",
                    reasons_str.join(", ")
                ),
            );
            BlockEligibility::Refused(refusal)
        }
        ScreenedEligibility::Eligible(eligible) => BlockEligibility::Eligible(eligible),
    }
}

/// Emit a structured ALM warning diagnostic for one `(block_id, alm_month)`.
pub(super) fn record_alm_warning(
    collector: &DiagnosticCollector,
    category: DiagnosticCategory,
    block_id: &str,
    alm_month: u32,
    message: impl Into<String>,
) {
    collector.record(Diagnostic {
        severity: Severity::Warning,
        category,
        context: DiagnosticContext::alm(block_id, alm_month),
        message: message.into(),
    });
}

/// Record a `KernelFallback` warning plus any registered fallback capability
/// gap diagnostic in one step.
pub(super) fn record_kernel_refusal_with_gap(
    collector: &DiagnosticCollector,
    family: StochasticKernelFamily,
    reason: KernelRefusalReason,
    block_id: &str,
    alm_month: u32,
    basis_name: &str,
    message: impl Into<String>,
) {
    record_alm_warning(
        collector,
        DiagnosticCategory::KernelFallback,
        block_id,
        alm_month,
        message,
    );
    super::reserve_backstops::record_fallback_gap_if_any(
        collector, family, reason, block_id, alm_month, basis_name,
    );
}

/// Collect unique valuation basis names in policy-encounter order across a CTE
/// aggregation subgroup.
pub(super) fn collect_subgroup_basis_names<'a>(
    subgroup: &[(usize, &PolicyStateEntry)],
    inner_loop_configs: &HashMap<String, InnerLoopConfig<'a>>,
) -> Vec<String> {
    let mut basis_names: Vec<String> = Vec::new();
    for &(_, e) in subgroup {
        if let Some(cfg) = inner_loop_configs.get(&e.product_key) {
            for v in &cfg.valuations {
                if !basis_names.contains(&v.basis_name) {
                    basis_names.push(v.basis_name.clone());
                }
            }
        }
    }
    basis_names
}

/// Run a local GPU kernel closure when `prefer_gpu` is `true` and the binary
/// was built with `--features gpu` (`run_gpu.is_some()`), falling back to the
/// IR CPU `f64` mirror with a structured `KernelFallback` diagnostic on error
/// or when GPU support is not compiled in.
///
/// Returns `(output, used_gpu)`.
pub(super) fn dispatch_local_gpu_or_cpu_mirror<T, FGpu, FCpu>(
    prefer_gpu: bool,
    kernel_label: &str,
    block_id: &str,
    alm_month: u32,
    collector: &DiagnosticCollector,
    run_gpu: Option<FGpu>,
    run_cpu: FCpu,
) -> (T, bool)
where
    FGpu: FnOnce() -> Result<T, String>,
    FCpu: FnOnce() -> T,
{
    if prefer_gpu {
        if let Some(gpu_fn) = run_gpu {
            match gpu_fn() {
                Ok(out) => return (out, true),
                Err(e) => {
                    record_alm_warning(
                        collector,
                        DiagnosticCategory::KernelFallback,
                        block_id,
                        alm_month,
                        format!(
                            "{kernel_label} GPU dispatch failed for block '{block_id}' ({e}); \
                             falling back to IR CPU f64 mirror"
                        ),
                    );
                }
            }
        } else {
            record_alm_warning(
                collector,
                DiagnosticCategory::KernelFallback,
                block_id,
                alm_month,
                format!(
                    "{kernel_label} requested local GPU for block '{block_id}', \
                     but binary was built without `--features gpu`; falling back \
                     to IR CPU f64 mirror"
                ),
            );
        }
    }
    (run_cpu(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::gpvad::AccumulationMode;
    use actuarial_math::gpvad::ReserveModelTier;
    use actuarial_math::scenario::ScenarioConfig;
    use flexible_engine::{InnerLoopFrequency, PolicyState, StochasticInnerConfig};

    fn dummy_policy(id: &str, product_key: &str) -> PolicyStateEntry {
        let mut state = PolicyState::new(100_000.0);
        state.inforce = 1.0;
        state.policy_month = 1;
        PolicyStateEntry {
            policy_id: id.to_string(),
            product_key: product_key.to_string(),
            product_id: product_key.to_string(),
            state,
            overrides: flexible_engine::PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            issue_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            vul_returns: None,
            contract: super::super::ContractState::None,
        }
    }

    fn dummy_stochastic_cfg() -> InnerLoopConfig<'static> {
        InnerLoopConfig {
            frequency: InnerLoopFrequency::Monthly,
            valuations: Vec::new(),
            stochastic: Some(StochasticInnerConfig {
                num_scenarios: 4,
                seed: 7,
                cte_level: 0.70,
                scenario_template: ScenarioConfig::goes_style_prescribed(),
            }),
        }
    }

    #[test]
    fn collect_block_eligibility_enforces_mixed_family_order_invariance() {
        let policies = vec![
            dummy_policy("UL-1", "UL_PROD"),
            dummy_policy("RILA-1", "RILA_PROD"),
        ];
        let mut cfgs = HashMap::new();
        cfgs.insert("UL_PROD".to_string(), dummy_stochastic_cfg());
        cfgs.insert("RILA_PROD".to_string(), dummy_stochastic_cfg());

        // Even if UL-1 was already dispatched by an earlier pass, Block grouping
        // must still refuse RILA-1 so block-level CTE is never split across kernels.
        let mut already_dispatched = HashSet::new();
        already_dispatched.insert("UL-1".to_string());
        let collector = DiagnosticCollector::new();

        let block_res = collect_block_eligibility(
            &policies,
            1,
            &cfgs,
            &already_dispatched,
            CteAggregationGrouping::Block,
            "RILA",
            "KernelId::Rila",
            "mixed RILA and non-RILA stochastic policies in the same block",
            "BLK_MIX",
            &collector,
            |e, _| {
                if e.product_key == "RILA_PROD" {
                    FamilyClassification::Member(Ok(()))
                } else {
                    FamilyClassification::Other
                }
            },
        );
        assert!(matches!(
            block_res,
            BlockEligibility::Refused(GpuRoutingRefusal::MixedFamilyBlock)
        ));
        let diags = collector.take_diagnostics();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].category, DiagnosticCategory::KernelFallback);
        assert!(diags[0].message.contains("mixed RILA and non-RILA"));

        // Under ProductKey grouping, RILA-1 is allowed cleanly.
        let collector_pk = DiagnosticCollector::new();
        let pk_res = collect_block_eligibility(
            &policies,
            1,
            &cfgs,
            &already_dispatched,
            CteAggregationGrouping::ProductKey,
            "RILA",
            "KernelId::Rila",
            "mixed RILA and non-RILA stochastic policies in the same block",
            "BLK_MIX",
            &collector_pk,
            |e, _| {
                if e.product_key == "RILA_PROD" {
                    FamilyClassification::Member(Ok(()))
                } else {
                    FamilyClassification::Other
                }
            },
        );
        match pk_res {
            BlockEligibility::Eligible(v) => {
                assert_eq!(v.len(), 1);
                assert_eq!(v[0].1.policy_id, "RILA-1");
            }
            _ => panic!("expected Eligible under ProductKey grouping"),
        }
        assert!(collector_pk.take_diagnostics().is_empty());

        // Mechanic refusal takes deterministic BTreeSet precedence over mixed-family refusal.
        let mut pols2 = policies.clone();
        pols2.push(dummy_policy("RILA-2", "RILA_B"));
        cfgs.insert("RILA_B".into(), dummy_stochastic_cfg());
        let ScreenedEligibility::Refused { reasons, refusal } = screen_block_eligibility(
            &pols2,
            1,
            &cfgs,
            None,
            CteAggregationGrouping::Block,
            "mixed block",
            |e, _| match e.product_key.as_str() {
                "RILA_PROD" => FamilyClassification::Member(Err("z_mech")),
                "RILA_B" => FamilyClassification::Member(Err("a_mech")),
                _ => FamilyClassification::Other,
            },
        ) else {
            panic!("expected Refused");
        };
        assert_eq!(reasons, vec!["a_mech", "mixed block", "z_mech"]);
        assert_eq!(refusal, GpuRoutingRefusal::IneligibleMechanic("a_mech"));
    }

    #[test]
    fn staged_dispatch_commit_updates_reserves_provenance_and_gpu_bases() {
        let orch = AlmOrchestrator::new(HashMap::new());
        let mut pre_reserves = HashMap::new();
        let mut staged = StagedDispatchCommit::default();
        let prov = AggregateReserveProvenance {
            regulatory_basis: "vm21_ag43".to_string(),
            starting_asset_basis: "account_value".to_string(),
            starting_assets: 10_000.0,
            discount_path_source: "risk_free".to_string(),
            cash_flow_timing: "end_of_month".to_string(),
            cte_level: 0.70,
            num_scenarios: 8,
            allocation_basis: "account_value".to_string(),
            num_tiles: 1,
            accumulation_mode: AccumulationMode::ExactCpuF64,
            post_cte_adjustment: 0.0,
            earned_rate_source: None,
            model_tier: ReserveModelTier::SimplifiedKernel,
        };
        staged.push_basis(
            "statutory".to_string(),
            "BLK_m1_statutory_rila".to_string(),
            12_345.0,
            prov,
            Vec::new(),
            vec!["P1".to_string()],
        );
        let outcome = staged.commit(
            &orch,
            &mut pre_reserves,
            true,
            &DiagnosticCollector::new(),
            "BLK",
            1,
        );
        assert_eq!(pre_reserves.get("statutory"), Some(&12_345.0));
        assert!(outcome.gpu_bases.contains("statutory"));
        assert!(outcome.dispatched_ids.contains("P1"));
        assert!(
            orch.stochastic_reserve_provenance()
                .expect("provenance lock")
                .contains_key("BLK_m1_statutory_rila")
        );
    }

    #[test]
    fn dispatch_local_gpu_or_cpu_mirror_falls_back_with_warning() {
        let collector = DiagnosticCollector::new();
        let (val, used_gpu) = dispatch_local_gpu_or_cpu_mirror(
            true,
            "KernelId::Rila",
            "BLK_1",
            6,
            &collector,
            Some(|| Err::<u32, String>("adapter lost".to_string())),
            || 42u32,
        );
        assert_eq!(val, 42);
        assert!(!used_gpu);
        let diags = collector.take_diagnostics();
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("adapter lost"));

        let collector2 = DiagnosticCollector::new();
        let (val2, used_gpu2) = dispatch_local_gpu_or_cpu_mirror(
            true,
            "KernelId::Iul",
            "BLK_1",
            6,
            &collector2,
            None::<fn() -> Result<u32, String>>,
            || 99u32,
        );
        assert_eq!(val2, 99);
        assert!(!used_gpu2);
        let diags2 = collector2.take_diagnostics();
        assert_eq!(diags2.len(), 1);
        assert!(diags2[0].message.contains("--features gpu"));
    }

    #[test]
    fn block_stochastic_pass_merges_tiers_bases_and_failed_ids() {
        let policies = vec![
            dummy_policy("UL-1", "UL_PROD"),
            dummy_policy("VA-1", "VA_PROD"),
            dummy_policy("VA-FAIL", "VA_PROD"),
        ];
        let mut cfgs = HashMap::new();
        cfgs.insert("UL_PROD".to_string(), dummy_stochastic_cfg());
        cfgs.insert("VA_PROD".to_string(), dummy_stochastic_cfg());

        let mut pass = BlockStochasticPassOutcome::new(&policies, &cfgs);

        let mut ul_out = StochasticDispatchOutcome::default();
        ul_out.dispatched_ids.insert("UL-1".to_string());
        ul_out.gpu_bases.insert("statutory".to_string());
        ul_out.carry_seeds.push(VaCarrySeed {
            policy_idx: 0,
            basis_idx: 0,
            basis_name: "statutory".to_string(),
            per_unit_reserve: 10.0,
            per_unit_adjusted: 10.0,
            fractional_months: 1.0,
            monthly_rate: 0.003,
        });
        pass.merge_outcome(ul_out, ReserveModelTier::SimplifiedKernel);

        let mut va_full = StochasticDispatchOutcome::default();
        va_full.dispatched_ids.insert("VA-1".to_string());
        va_full.failed_ids.insert("VA-FAIL".to_string());
        // Duplicate basis name should be deduplicated in `dispatched_bases`.
        va_full.gpu_bases.insert("statutory".to_string());
        va_full.carry_seeds.push(VaCarrySeed {
            policy_idx: 1,
            basis_idx: 0,
            basis_name: "statutory".to_string(),
            per_unit_reserve: 20.0,
            per_unit_adjusted: 20.0,
            fractional_months: 1.0,
            monthly_rate: 0.003,
        });
        pass.merge_outcome(va_full, ReserveModelTier::FullEngine);
        pass.finalize_skip_set();

        assert!(pass.dispatched_ids.contains("UL-1"));
        assert!(pass.dispatched_ids.contains("VA-1"));
        assert!(!pass.dispatched_ids.contains("VA-FAIL"));
        // Failed VA/RILA policy must still be skipped by UL `eval_policy`.
        assert!(pass.skip_ul_ids.contains("UL-1"));
        assert!(pass.skip_ul_ids.contains("VA-1"));
        assert!(pass.skip_ul_ids.contains("VA-FAIL"));
        assert_eq!(pass.dispatched_bases, vec!["statutory".to_string()]);
        assert_eq!(pass.dispatched_carry_seeds.len(), 2);
        assert_eq!(
            pass.dispatched_carry_seeds[0].1,
            ReserveModelTier::SimplifiedKernel
        );
        assert_eq!(
            pass.dispatched_carry_seeds[1].1,
            ReserveModelTier::FullEngine
        );
    }

    #[test]
    fn classify_execution_and_ul_batch_and_subgroup_precedence() {
        use BatchGpuExecution as Ev;
        use GpuRoutingBucket as B;
        let g = refused_bucket(GpuRoutingRefusal::GpuNotCompiled);
        let d = refused_bucket(GpuRoutingRefusal::DispatchFailed);
        let r = B::Dispatched("remote".into());
        for f in 0..8_u8 {
            let (p, u, c) = (f & 4 != 0, f & 2 != 0, f & 1 != 0);
            let want = match (p, u, c) {
                (_, true, _) => B::Dispatched("local".into()),
                (false, false, _) => B::CpuMirror,
                (true, false, false) => g.clone(),
                (true, false, true) => d.clone(),
            };
            assert_eq!(classify_execution(p, u, c, "local"), want);
        }
        let cases: [(&str, u8, Option<Ev>, Option<B>); 12] = [
            ("remote", 0b0010, Some(Ev::GpuDispatched), Some(r.clone())),
            ("hybrid", 0b1100, Some(Ev::CpuMirror), Some(B::CpuMirror)),
            ("remote", 0b0001, Some(Ev::GpuNotCompiled), Some(g.clone())),
            ("remote", 0b0000, Some(Ev::DispatchFailed), Some(d.clone())),
            ("remote", 0b1000, None, Some(B::CpuMirror)),
            ("remote", 0b0000, None, Some(B::CpuMirror)),
            ("remote", 0b0010, None, Some(r)),
            ("local", 0b1100, None, Some(g.clone())),
            ("mock", 0b1100, Some(Ev::GpuDispatched), None),
            ("mock", 0b1111, Some(Ev::CpuMirror), None),
            ("mock", 0b1110, Some(Ev::GpuNotCompiled), None),
            ("mock", 0b1111, Some(Ev::DispatchFailed), None),
        ];
        for (e, f, ev, w) in cases {
            assert_eq!(
                classify_ul_batch_execution(e, f & 8 != 0, f & 4 != 0, f & 2 != 0, ev, f & 1 != 0),
                w
            );
        }
        let mut b = B::Dispatched("hybrid".into());
        for (inc, want) in [
            (B::CpuMirror, B::CpuMirror),
            (B::Dispatched("hybrid".into()), B::CpuMirror),
            (g.clone(), g),
            (d.clone(), d.clone()),
            (B::CpuMirror, d),
        ] {
            merge_routing_bucket(&mut b, inc);
            assert_eq!(b, want);
        }
    }
}
