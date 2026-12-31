//! ALM Phase-5 independent reserve inventory, observation capture, and
//! policy-block-portfolio bridge verification (`spec/reserve-coverage-reconciliation/`, `#641`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rayon::prelude::*;

use actuarial_math::common::{
    AggregateOverlayItem, AggregateOverlayKind, ExpectedReserveKind, ExpectedReserveRef,
    ExpectedReserveUnit, NumericalPolicy, ProducedReserveKind, ProducedReserveObservation,
    ProducedReserveRef, ReportedBlockReserveBridge, ReportedPortfolioReserveTotal,
    ReserveCoverageBasisTable, ReserveCoverageChunkPartial, ReserveCoveragePolicyScratch,
    ReserveCoverageVerificationReport, ReserveScheduleRule, reconcile_reserve_coverage,
};
use actuarial_math::gpvad::ReserveModelTier;
use chrono::NaiveDate;
use flexible_engine::{InnerLoopConfig, InnerLoopFrequency};

use crate::diagnostics::{
    Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};

use super::AlmOrchestrator;
use super::block_product::{
    ACCOUNT_VALUE_BASIS, FixedReserveSchedule, IswlReserveSchedule, ParWlReserveSchedule,
    fixed_reserve_for_checked, iswl_policy_reserve, par_wl_policy_reserve,
    schedules_have_cohort_keys,
};
use super::derived_reserve::DerivedReserve;
use super::types::{ContractState, MonthlyEconomicData, PolicyStateEntry};

/// Policy chunk size matching Phase-2 (`liability_step.rs`) and Phase-5 (`inner_loop.rs`).
const CAPTURE_POLICY_CHUNK: usize = 64;

#[derive(Debug, Clone, Copy)]
pub(super) enum ObsBasis {
    Valuation(usize),
    Derived(usize),
}

/// Zero-allocation `Copy` observation emitted by Phase 5 in `InlineInvariants` (`#797b`).
#[derive(Debug, Clone, Copy)]
pub(super) struct CompactReserveObs {
    pub policy_idx: usize,
    pub basis: ObsBasis,
    pub kind: ProducedReserveKind,
    pub amount: f64,
    pub source_month: Option<u32>,
    pub source_date: Option<NaiveDate>,
    pub execution_path: &'static str,
}

#[derive(Debug)]
pub(super) enum Phase5ReserveObs {
    Full(Vec<ProducedReserveObservation>),
    Compact(Vec<CompactReserveObs>),
}

impl Phase5ReserveObs {
    pub(super) fn empty_for(mode: actuarial_math::common::ReconciliationMode) -> Self {
        match mode {
            actuarial_math::common::ReconciliationMode::FullAudit => Self::Full(Vec::new()),
            actuarial_math::common::ReconciliationMode::InlineInvariants => {
                Self::Compact(Vec::new())
            }
        }
    }
    pub(super) fn extend(&mut self, other: Self) {
        match (self, other) {
            (Self::Full(a), Self::Full(b)) => a.extend(b),
            (Self::Compact(a), Self::Compact(b)) => a.extend(b),
            _ => unreachable!("Phase5ReserveObs mode mismatch"),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct BlockMonthReserveCoverageCapture {
    pub expected: Vec<ExpectedReserveUnit>,
    pub produced: Vec<ProducedReserveObservation>,
    pub bridges: Vec<ReportedBlockReserveBridge>,
}

#[derive(Debug, Default)]
pub(super) struct InlineReserveCoverageCapture {
    pub partials: Vec<ReserveCoverageChunkPartial>,
    pub policy_sums_by_slot: Vec<(f64, usize)>,
    pub basis_table_owned: Vec<String>,
    pub bridges: Vec<ReportedBlockReserveBridge>,
    pub audit_expected: Vec<ExpectedReserveUnit>,
    pub audit_produced: Vec<ProducedReserveObservation>,
    pub eval_error: Option<String>,
}

#[derive(Debug)]
pub(super) enum ReserveCoverageCapture {
    Batch(BlockMonthReserveCoverageCapture),
    Inline(InlineReserveCoverageCapture),
}

/// Reusable per-block scratch buffers for inline streaming `reserve_coverage` (`#797b`).
#[derive(Debug, Default)]
pub(super) struct InlineReserveCoverageScratch {
    sorted_indices: Vec<usize>,
    has_dup_ids: bool,
    policy_amounts: Vec<f64>,
    obs_counts: Vec<usize>,
    obs_offsets: Vec<usize>,
    obs_sorted: Vec<CompactReserveObs>,
}

impl InlineReserveCoverageScratch {
    fn ensure_sorted(&mut self, policies: &[PolicyStateEntry]) {
        let len = policies.len();
        if self.sorted_indices.len() == len
            && !self.has_dup_ids
            && self
                .sorted_indices
                .windows(2)
                .all(|w| policies[w[0]].policy_id < policies[w[1]].policy_id)
        {
            return;
        }
        self.sorted_indices.clear();
        self.sorted_indices.extend(0..len);
        self.sorted_indices
            .sort_by(|&a, &b| policies[a].policy_id.cmp(&policies[b].policy_id));
        self.has_dup_ids = self
            .sorted_indices
            .windows(2)
            .any(|w| policies[w[0]].policy_id == policies[w[1]].policy_id);
    }

    fn bucket_obs(&mut self, n: usize, obs: Vec<CompactReserveObs>) -> Result<(), String> {
        self.obs_counts.clear();
        self.obs_counts.resize(n, 0);
        for o in &obs {
            let c = self.obs_counts.get_mut(o.policy_idx).ok_or_else(|| {
                format!(
                    "inline reserve_coverage: policy_idx {} >= {n}",
                    o.policy_idx
                )
            })?;
            *c += 1;
        }
        self.obs_offsets.clear();
        self.obs_offsets.reserve(n + 1);
        let mut cur = 0usize;
        for &c in &self.obs_counts {
            self.obs_offsets.push(cur);
            cur += c;
        }
        self.obs_offsets.push(cur);
        self.obs_counts.copy_from_slice(&self.obs_offsets[..n]);
        self.obs_sorted.clear();
        if let Some(&first) = obs.first() {
            self.obs_sorted.resize(cur, first);
            for o in obs {
                let d = &mut self.obs_counts[o.policy_idx];
                self.obs_sorted[*d] = o;
                *d += 1;
            }
        }
        Ok(())
    }
}

struct ScratchGuard<'a>(&'a AlmOrchestrator, String, InlineReserveCoverageScratch);
impl Drop for ScratchGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut m) = self
            .0
            .scenario_state()
            .inline_reserve_coverage_scratch
            .lock()
        {
            m.insert(std::mem::take(&mut self.1), std::mem::take(&mut self.2));
        }
    }
}

struct CaptureCtx<'a> {
    scenario_id: usize,
    block_id: &'a str,
    month: u32,
    valuation_date: NaiveDate,
    orch: &'a AlmOrchestrator,
    inner_loop_configs: Option<&'a HashMap<String, InnerLoopConfig<'a>>>,
    has_factor_values: bool,
    has_rf: bool,
    dispatched_ids: &'a HashSet<String>,
    month_dates: &'a BTreeMap<u32, NaiveDate>,
}

struct ProductHoist<'a> {
    sched: ReserveScheduleRule,
    eligible_derived: Vec<&'a DerivedReserve>,
}

struct CaptureHoist<'a> {
    by_product: HashMap<&'a str, ProductHoist<'a>>,
    da_product_keys: HashSet<&'a str>,
    has_fixed_cohort: bool,
    has_iswl_cohort: bool,
    has_par_wl_cohort: bool,
}

#[derive(Default)]
struct ChunkCapture {
    il_expected: Vec<ExpectedReserveUnit>,
    fixed_exp: Vec<ExpectedReserveUnit>,
    fixed_prod: Vec<ProducedReserveObservation>,
    iswl_exp: Vec<ExpectedReserveUnit>,
    iswl_prod: Vec<ProducedReserveObservation>,
    par_wl_exp: Vec<ExpectedReserveUnit>,
    par_wl_prod: Vec<ProducedReserveObservation>,
    da_exp: Vec<ExpectedReserveUnit>,
    da_prod: Vec<ProducedReserveObservation>,
}

pub(super) fn schedule_rule_from_frequency(freq: &InnerLoopFrequency) -> ReserveScheduleRule {
    match freq {
        InnerLoopFrequency::Monthly => ReserveScheduleRule::Monthly,
        InnerLoopFrequency::Annual => ReserveScheduleRule::Annual,
        InnerLoopFrequency::EveryN(n) => ReserveScheduleRule::EveryN(*n),
        InnerLoopFrequency::Schedule(ms) => ReserveScheduleRule::Schedule(ms.clone()),
        InnerLoopFrequency::WindowThenAnniversary { monthly_until } => {
            ReserveScheduleRule::WindowThenAnniversary {
                monthly_until: *monthly_until,
            }
        }
    }
}

pub(super) const fn tier_label(tier: ReserveModelTier) -> &'static str {
    match tier {
        ReserveModelTier::FullEngine => "full_engine",
        ReserveModelTier::SimplifiedKernel => "simplified_kernel",
    }
}

#[expect(clippy::too_many_arguments)]
fn push_expected_and_opt_obs(
    expected_out: &mut Vec<ExpectedReserveUnit>,
    produced_out: &mut Vec<ProducedReserveObservation>,
    scenario_id: usize,
    block_id: &str,
    month: u32,
    valuation_date: NaiveDate,
    entry: &PolicyStateEntry,
    basis: &str,
    amount_if_inforce: Option<(f64, ProducedReserveKind, &'static str)>,
) {
    if !entry.state.is_inforce() {
        expected_out.push(ExpectedReserveUnit {
            scenario_id,
            block_id: block_id.to_string(),
            month,
            policy_id: entry.policy_id.clone(),
            basis: basis.to_string(),
            expected_kind: ExpectedReserveKind::ExplicitExemption,
            expected_source_month: None,
            expected_source_date: None,
            expected_method: String::new(),
            expected_edition: String::new(),
            expected_execution_path: String::new(),
            exemption_reason: Some("exited".to_string()),
            allow_zero: true,
            allow_negative: false,
        });
        return;
    }
    expected_out.push(ExpectedReserveUnit {
        scenario_id,
        block_id: block_id.to_string(),
        month,
        policy_id: entry.policy_id.clone(),
        basis: basis.to_string(),
        expected_kind: ExpectedReserveKind::FreshValuation,
        expected_source_month: Some(month),
        expected_source_date: Some(valuation_date),
        expected_method: String::new(),
        expected_edition: String::new(),
        expected_execution_path: String::new(),
        exemption_reason: None,
        allow_zero: true,
        allow_negative: false,
    });
    if let Some((amount, produced_kind, path)) = amount_if_inforce {
        produced_out.push(ProducedReserveObservation {
            scenario_id,
            block_id: block_id.to_string(),
            month,
            policy_id: entry.policy_id.clone(),
            basis: basis.to_string(),
            produced_kind,
            amount,
            source_month: Some(month),
            source_date: Some(valuation_date),
            method: String::new(),
            edition: String::new(),
            execution_path: path.to_string(),
        });
    }
}

fn build_capture_hoist<'a>(
    orch: &'a AlmOrchestrator,
    inner_loop_configs: Option<&'a HashMap<String, InnerLoopConfig<'_>>>,
) -> CaptureHoist<'a> {
    let mut by_product = HashMap::new();
    if let Some(configs) = inner_loop_configs {
        by_product.reserve(configs.len());
        for (prod_key, cfg) in configs {
            let active_bases: HashSet<&str> = cfg
                .valuations
                .iter()
                .map(|v| v.basis_name.as_str())
                .collect();
            let eligible_derived: Vec<&'a DerivedReserve> = orch
                .derived_reserves
                .iter()
                .filter(|dr| {
                    dr.reserve_sources()
                        .iter()
                        .all(|src| active_bases.contains(src))
                })
                .collect();
            by_product.insert(
                prod_key.as_str(),
                ProductHoist {
                    sched: schedule_rule_from_frequency(&cfg.frequency),
                    eligible_derived,
                },
            );
        }
    }
    let da_product_keys: HashSet<&'a str> = orch
        .products
        .iter()
        .filter(|(_, p)| p.as_deferred_annuity().is_some())
        .map(|(k, _)| k.as_str())
        .collect();
    CaptureHoist {
        by_product,
        da_product_keys,
        has_fixed_cohort: !orch.fixed_reserves.is_empty()
            && schedules_have_cohort_keys(&orch.fixed_reserves),
        has_iswl_cohort: !orch.iswl_reserves.is_empty()
            && schedules_have_cohort_keys(&orch.iswl_reserves),
        has_par_wl_cohort: !orch.par_wl_reserves.is_empty()
            && schedules_have_cohort_keys(&orch.par_wl_reserves),
    }
}

fn capture_policy_chunk(
    chunk: &[PolicyStateEntry],
    ctx: &CaptureCtx<'_>,
    hoist: &CaptureHoist<'_>,
) -> ChunkCapture {
    let mut out = ChunkCapture::default();
    if let Some(configs) = ctx.inner_loop_configs {
        for entry in chunk {
            let Some(cfg) = configs.get(&entry.product_key) else {
                continue;
            };
            let prod_hoist = &hoist.by_product[entry.product_key.as_str()];
            // Preserve the contract-state predicate (distinct from DA product registry).
            let is_da = matches!(entry.contract, ContractState::DeferredAnnuity { .. });
            if cfg.stochastic.is_some() && !ctx.has_factor_values && !(is_da && ctx.has_rf) {
                continue;
            }
            let fires_now = cfg
                .frequency
                .should_fire_for(ctx.month, entry.state.policy_month);
            let prior = if fires_now {
                None
            } else {
                prod_hoist
                    .sched
                    .latest_prior_firing_month(ctx.month, entry.state.policy_month)
            };
            for val in &cfg.valuations {
                let (kind, src_m, src_d, ex_reason) = if !entry.state.is_inforce() {
                    (
                        ExpectedReserveKind::ExplicitExemption,
                        None,
                        None,
                        Some("exited".to_string()),
                    )
                } else if fires_now {
                    (
                        ExpectedReserveKind::FreshValuation,
                        Some(ctx.month),
                        Some(ctx.valuation_date),
                        None,
                    )
                } else if let Some(p) = prior {
                    (
                        ExpectedReserveKind::ValidCarry,
                        Some(p),
                        ctx.month_dates.get(&p).copied(),
                        None,
                    )
                } else {
                    (
                        ExpectedReserveKind::ExplicitExemption,
                        None,
                        None,
                        Some("before_first_firing".to_string()),
                    )
                };
                out.il_expected.push(ExpectedReserveUnit {
                    scenario_id: ctx.scenario_id,
                    block_id: ctx.block_id.to_string(),
                    month: ctx.month,
                    policy_id: entry.policy_id.clone(),
                    basis: val.basis_name.clone(),
                    expected_kind: kind,
                    expected_source_month: src_m,
                    expected_source_date: src_d,
                    expected_method: String::new(),
                    expected_edition: String::new(),
                    expected_execution_path: String::new(),
                    exemption_reason: ex_reason,
                    allow_zero: true,
                    allow_negative: !val.floor_at_zero || val.recipe.is_some(),
                });
            }
            if (matches!(entry.contract, ContractState::None)
                || !ctx.dispatched_ids.contains(&entry.policy_id))
                && !prod_hoist.eligible_derived.is_empty()
                && entry.state.is_inforce()
                && (fires_now || prior.is_some())
            {
                for dr in &prod_hoist.eligible_derived {
                    out.il_expected.push(ExpectedReserveUnit {
                        scenario_id: ctx.scenario_id,
                        block_id: ctx.block_id.to_string(),
                        month: ctx.month,
                        policy_id: entry.policy_id.clone(),
                        basis: dr.name.clone(),
                        expected_kind: ExpectedReserveKind::DerivedResult,
                        expected_source_month: Some(ctx.month),
                        expected_source_date: Some(ctx.valuation_date),
                        expected_method: String::new(),
                        expected_edition: String::new(),
                        expected_execution_path: String::new(),
                        exemption_reason: None,
                        allow_zero: true,
                        allow_negative: true,
                    });
                }
            }
        }
    }
    capture_schedule_map(
        &mut out.fixed_exp,
        &mut out.fixed_prod,
        ctx.scenario_id,
        ctx.block_id,
        ctx.month,
        ctx.valuation_date,
        chunk,
        &ctx.orch.fixed_reserves,
        hoist.has_fixed_cohort,
        |s: &FixedReserveSchedule| s.basis.as_str(),
        |s, e| s.policy_reserve(e.overrides.face_amount, &e.state),
    );
    capture_schedule_map(
        &mut out.iswl_exp,
        &mut out.iswl_prod,
        ctx.scenario_id,
        ctx.block_id,
        ctx.month,
        ctx.valuation_date,
        chunk,
        &ctx.orch.iswl_reserves,
        hoist.has_iswl_cohort,
        |s: &IswlReserveSchedule| s.basis.as_str(),
        iswl_policy_reserve,
    );
    capture_schedule_map(
        &mut out.par_wl_exp,
        &mut out.par_wl_prod,
        ctx.scenario_id,
        ctx.block_id,
        ctx.month,
        ctx.valuation_date,
        chunk,
        &ctx.orch.par_wl_reserves,
        hoist.has_par_wl_cohort,
        |s: &ParWlReserveSchedule| s.basis.as_str(),
        |s, e| par_wl_policy_reserve(s, e).statutory(),
    );
    if !hoist.da_product_keys.is_empty() {
        for entry in chunk {
            if hoist.da_product_keys.contains(entry.product_key.as_str()) {
                let amt = entry.state.fund() * entry.state.inforce;
                push_expected_and_opt_obs(
                    &mut out.da_exp,
                    &mut out.da_prod,
                    ctx.scenario_id,
                    ctx.block_id,
                    ctx.month,
                    ctx.valuation_date,
                    entry,
                    ACCOUNT_VALUE_BASIS,
                    Some((
                        amt,
                        ProducedReserveKind::AccountValueLiability,
                        "deferred_annuity",
                    )),
                );
            }
        }
    }
    out
}

#[expect(clippy::too_many_arguments)]
pub(super) fn capture_block_month_reserve_coverage(
    scenario_id: usize,
    block_id: &str,
    month: u32,
    valuation_date: NaiveDate,
    policies: &[PolicyStateEntry],
    orch: &AlmOrchestrator,
    inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'_>>>,
    econ: &MonthlyEconomicData,
    inner_loop_produced: Vec<ProducedReserveObservation>,
    dispatched_ids: &HashSet<String>,
    total_reserves: &HashMap<String, f64>,
    month_dates: &BTreeMap<u32, NaiveDate>,
    parallel_policies: bool,
) -> BlockMonthReserveCoverageCapture {
    let ctx = CaptureCtx {
        scenario_id,
        block_id,
        month,
        valuation_date,
        orch,
        inner_loop_configs,
        has_factor_values: econ.factor_values.is_some(),
        has_rf: econ.risk_free_rate.is_finite() && econ.risk_free_rate > 0.0,
        dispatched_ids,
        month_dates,
    };
    let hoist = build_capture_hoist(orch, inner_loop_configs);
    let mut chunks: Vec<ChunkCapture> = if parallel_policies {
        #[cfg(test)]
        orch.scenario_state()
            .reserve_coverage_capture_modes
            .lock()
            .expect("reserve_coverage_capture_modes lock poisoned")
            .push((month, true));
        policies
            .par_chunks(CAPTURE_POLICY_CHUNK)
            .map(|ch| capture_policy_chunk(ch, &ctx, &hoist))
            .collect()
    } else {
        #[cfg(test)]
        orch.scenario_state()
            .reserve_coverage_capture_modes
            .lock()
            .expect("reserve_coverage_capture_modes lock poisoned")
            .push((month, false));
        vec![capture_policy_chunk(policies, &ctx, &hoist)]
    };

    let exp_total: usize = chunks
        .iter()
        .map(|c| {
            c.il_expected.len()
                + c.fixed_exp.len()
                + c.iswl_exp.len()
                + c.par_wl_exp.len()
                + c.da_exp.len()
        })
        .sum();
    let prod_add: usize = chunks
        .iter()
        .map(|c| c.fixed_prod.len() + c.iswl_prod.len() + c.par_wl_prod.len() + c.da_prod.len())
        .sum();
    let mut expected = Vec::with_capacity(exp_total);
    let mut produced = inner_loop_produced;
    produced.reserve(prod_add);
    for c in &mut chunks {
        expected.append(&mut c.il_expected);
    }
    for c in &mut chunks {
        expected.append(&mut c.fixed_exp);
        produced.append(&mut c.fixed_prod);
    }
    for c in &mut chunks {
        expected.append(&mut c.iswl_exp);
        produced.append(&mut c.iswl_prod);
    }
    for c in &mut chunks {
        expected.append(&mut c.par_wl_exp);
        produced.append(&mut c.par_wl_prod);
    }
    for c in &mut chunks {
        expected.append(&mut c.da_exp);
        produced.append(&mut c.da_prod);
    }

    let mut cap = BlockMonthReserveCoverageCapture {
        expected,
        produced,
        bridges: Vec::new(),
    };
    let mut overlays_by_basis: BTreeMap<String, Vec<AggregateOverlayItem>> = BTreeMap::new();

    if !total_reserves.is_empty()
        && let Some(adj) = orch.block_adjustments.get(block_id)
    {
        for ra in &adj.reserve_adjustments {
            let amount = ra.amount_at(month);
            if amount != 0.0 {
                cap.expected.push(ExpectedReserveUnit {
                    scenario_id,
                    block_id: block_id.to_string(),
                    month,
                    policy_id: "__aggregate__".to_string(),
                    basis: ra.name.clone(),
                    expected_kind: ExpectedReserveKind::AggregateOnly,
                    expected_source_month: Some(month),
                    expected_source_date: Some(valuation_date),
                    expected_method: String::new(),
                    expected_edition: String::new(),
                    expected_execution_path: String::new(),
                    exemption_reason: None,
                    allow_zero: true,
                    allow_negative: true,
                });
                cap.produced.push(ProducedReserveObservation {
                    scenario_id,
                    block_id: block_id.to_string(),
                    month,
                    policy_id: "__aggregate__".to_string(),
                    basis: ra.name.clone(),
                    produced_kind: ProducedReserveKind::AggregateOnly,
                    amount,
                    source_month: Some(month),
                    source_date: Some(valuation_date),
                    method: String::new(),
                    edition: String::new(),
                    execution_path: "block_adjustment".to_string(),
                });
                overlays_by_basis
                    .entry(ra.name.clone())
                    .or_default()
                    .push(AggregateOverlayItem {
                        kind: AggregateOverlayKind::Adjustment,
                        item_id: ra.name.clone(),
                        amount,
                    });
            }
        }
    }

    let mut known_bases: BTreeSet<String> = BTreeSet::new();
    for e in &cap.expected {
        if e.expected_kind != ExpectedReserveKind::ExplicitExemption {
            known_bases.insert(e.basis.clone());
        }
    }
    for p in &cap.produced {
        known_bases.insert(p.basis.clone());
    }
    cap.bridges = build_block_bridges(
        scenario_id,
        block_id,
        month,
        known_bases,
        total_reserves,
        overlays_by_basis,
    );
    cap
}

fn build_block_bridges(
    scenario_id: usize,
    block_id: &str,
    month: u32,
    mut known_bases: BTreeSet<String>,
    total_reserves: &HashMap<String, f64>,
    mut overlays_by_basis: BTreeMap<String, Vec<AggregateOverlayItem>>,
) -> Vec<ReportedBlockReserveBridge> {
    for basis in total_reserves.keys() {
        let is_component = ["_npr", "_dr", "_sr"].iter().any(|suf| {
            basis
                .strip_suffix(suf)
                .is_some_and(|parent| known_bases.contains(parent))
        });
        if !is_component {
            known_bases.insert(basis.clone());
        }
    }
    known_bases
        .into_iter()
        .map(|basis| {
            let reported_block_total = match total_reserves.get(&basis) {
                Some(&v) => v,
                None => 0.0,
            };
            let overlays = overlays_by_basis.remove(&basis).unwrap_or_default();
            ReportedBlockReserveBridge {
                scenario_id,
                block_id: block_id.to_string(),
                month,
                basis,
                reported_block_total,
                overlays,
            }
        })
        .collect()
}

fn er(
    expected_kind: ExpectedReserveKind,
    expected_source_month: Option<u32>,
    expected_source_date: Option<NaiveDate>,
    exemption_reason: Option<&'static str>,
    allow_negative: bool,
) -> ExpectedReserveRef<'static> {
    ExpectedReserveRef {
        expected_kind,
        expected_source_month,
        expected_source_date,
        expected_method: "",
        expected_edition: "",
        expected_execution_path: "",
        exemption_reason,
        allow_zero: true,
        allow_negative,
    }
}

fn pr(
    produced_kind: ProducedReserveKind,
    amount: f64,
    source_month: Option<u32>,
    source_date: Option<NaiveDate>,
    execution_path: &'static str,
) -> ProducedReserveRef<'static> {
    ProducedReserveRef {
        produced_kind,
        amount,
        source_month,
        source_date,
        method: "",
        edition: "",
        execution_path,
    }
}

fn intern<'a>(names: &mut Vec<&'a str>, map: &mut HashMap<&'a str, usize>, s: &'a str) -> usize {
    *map.entry(s).or_insert_with(|| {
        let i = names.len();
        names.push(s);
        i
    })
}

fn intern_sched<'a, S>(
    names: &mut Vec<&'a str>,
    map: &mut HashMap<&'a str, usize>,
    scheds: &'a HashMap<String, std::sync::Arc<S>>,
    basis_of: fn(&S) -> &str,
) -> HashMap<&'a str, usize> {
    scheds
        .values()
        .map(|s| (basis_of(s), intern(names, map, basis_of(s))))
        .collect()
}

struct InlineHoist<'a> {
    base: CaptureHoist<'a>,
    bases: Vec<&'a str>,
    val_slots: HashMap<&'a str, Vec<usize>>,
    drv_slots: Vec<usize>,
    drv_by_name: HashMap<&'a str, usize>,
    fam_slots: [HashMap<&'a str, usize>; 3],
    da_slot: Option<usize>,
    adj_slots: Vec<usize>,
}

impl<'a> InlineHoist<'a> {
    fn build(
        orch: &'a AlmOrchestrator,
        block_id: &str,
        cfgs: Option<&'a HashMap<String, InnerLoopConfig<'_>>>,
    ) -> Self {
        let base = build_capture_hoist(orch, cfgs);
        let (mut bases, mut slots) = (Vec::new(), HashMap::new());
        let drv_slots: Vec<usize> = orch
            .derived_reserves
            .iter()
            .map(|d| intern(&mut bases, &mut slots, &d.name))
            .collect();
        let drv_by_name = orch
            .derived_reserves
            .iter()
            .enumerate()
            .map(|(i, d)| (d.name.as_str(), drv_slots[i]))
            .collect();
        let val_slots = cfgs
            .map(|m| {
                m.iter()
                    .map(|(k, c)| {
                        let vs = c
                            .valuations
                            .iter()
                            .map(|v| intern(&mut bases, &mut slots, &v.basis_name))
                            .collect();
                        (k.as_str(), vs)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let fam_slots = [
            intern_sched(&mut bases, &mut slots, &orch.fixed_reserves, |s| {
                s.basis.as_str()
            }),
            intern_sched(&mut bases, &mut slots, &orch.iswl_reserves, |s| {
                s.basis.as_str()
            }),
            intern_sched(&mut bases, &mut slots, &orch.par_wl_reserves, |s| {
                s.basis.as_str()
            }),
        ];
        let da_slot = (!base.da_product_keys.is_empty())
            .then(|| intern(&mut bases, &mut slots, ACCOUNT_VALUE_BASIS));
        let adj_slots = orch
            .block_adjustments
            .get(block_id)
            .map(|a| {
                a.reserve_adjustments
                    .iter()
                    .map(|r| intern(&mut bases, &mut slots, &r.name))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            base,
            bases,
            val_slots,
            drv_slots,
            drv_by_name,
            fam_slots,
            da_slot,
            adj_slots,
        }
    }

    fn slot_for(&self, o: &CompactReserveObs, e: &PolicyStateEntry) -> Result<usize, String> {
        let s = match o.basis {
            ObsBasis::Valuation(i) => self
                .val_slots
                .get(e.product_key.as_str())
                .and_then(|v| v.get(i).copied()),
            ObsBasis::Derived(i) => self.drv_slots.get(i).copied(),
        };
        s.ok_or_else(|| {
            format!(
                "inline reserve_coverage: unresolved basis {:?} for `{}`",
                o.basis, e.policy_id
            )
        })
    }
}

#[derive(Default)]
struct AuditChunk {
    il_exp: Vec<ExpectedReserveUnit>,
    fam_exp: [Vec<ExpectedReserveUnit>; 4],
    fam_prod: [Vec<ProducedReserveObservation>; 4],
}

struct RefBufs<'a, 'b> {
    exp: &'b mut Vec<(usize, ExpectedReserveRef<'a>)>,
    prod: &'b mut Vec<(usize, ProducedReserveRef<'a>)>,
    aud: Option<&'b mut AuditChunk>,
}

fn push_fam(
    ctx: &CaptureCtx<'_>,
    e: &PolicyStateEntry,
    slot: usize,
    basis: &str,
    kp: (f64, ProducedReserveKind, &'static str),
    b: &mut RefBufs<'_, '_>,
    fi: usize,
) {
    let inf = e.state.is_inforce();
    let x = if inf {
        er(
            ExpectedReserveKind::FreshValuation,
            Some(ctx.month),
            Some(ctx.valuation_date),
            None,
            false,
        )
    } else {
        er(
            ExpectedReserveKind::ExplicitExemption,
            None,
            None,
            Some("exited"),
            false,
        )
    };
    b.exp.push((slot, x));
    let y = inf.then(|| pr(kp.1, kp.0, Some(ctx.month), Some(ctx.valuation_date), kp.2));
    if let Some(y) = y {
        b.prod.push((slot, y));
    }
    if let Some(a) = b.aud.as_deref_mut() {
        a.fam_exp[fi].push(x.to_owned_unit(
            ctx.scenario_id,
            ctx.block_id,
            ctx.month,
            &e.policy_id,
            basis,
        ));
        if let Some(y) = y {
            a.fam_prod[fi].push(y.to_owned_obs(
                ctx.scenario_id,
                ctx.block_id,
                ctx.month,
                &e.policy_id,
                basis,
            ));
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn push_sched<S>(
    ctx: &CaptureCtx<'_>,
    e: &PolicyStateEntry,
    scheds: &HashMap<String, std::sync::Arc<S>>,
    cohort: bool,
    slots: &HashMap<&str, usize>,
    basis_of: fn(&S) -> &str,
    amt_of: fn(&S, &PolicyStateEntry) -> f64,
    b: &mut RefBufs<'_, '_>,
    fi: usize,
) {
    if !scheds.is_empty()
        && let Some(s) = fixed_reserve_for_checked(scheds, e, cohort)
    {
        let basis = basis_of(s);
        push_fam(
            ctx,
            e,
            slots[basis],
            basis,
            (
                amt_of(s, e),
                ProducedReserveKind::Schedule,
                "fixed_schedule",
            ),
            b,
            fi,
        );
    }
}

fn fill_policy_refs(
    e: &PolicyStateEntry,
    pi: usize,
    ctx: &CaptureCtx<'_>,
    h: &InlineHoist<'_>,
    obs_sorted: &[CompactReserveObs],
    obs_offsets: &[usize],
    b: &mut RefBufs<'_, '_>,
) -> Result<(), String> {
    if let (Some(&s), Some(&end)) = (obs_offsets.get(pi), obs_offsets.get(pi + 1)) {
        for o in &obs_sorted[s..end] {
            let slot = h.slot_for(o, e)?;
            let sd = o.source_date.or_else(|| {
                o.source_month
                    .and_then(|m| ctx.month_dates.get(&m).copied())
            });
            b.prod.push((
                slot,
                pr(o.kind, o.amount, o.source_month, sd, o.execution_path),
            ));
        }
    }
    if let Some(cfg) = ctx.inner_loop_configs.and_then(|m| m.get(&e.product_key)) {
        let ph = &h.base.by_product[e.product_key.as_str()];
        let vs = &h.val_slots[e.product_key.as_str()];
        let is_da = matches!(e.contract, ContractState::DeferredAnnuity { .. });
        if !(cfg.stochastic.is_some() && !ctx.has_factor_values && !(is_da && ctx.has_rf)) {
            let fires = cfg
                .frequency
                .should_fire_for(ctx.month, e.state.policy_month);
            let prior = (!fires)
                .then(|| {
                    ph.sched
                        .latest_prior_firing_month(ctx.month, e.state.policy_month)
                })
                .flatten();
            let (kind, sm, sd, ex) = if !e.state.is_inforce() {
                (
                    ExpectedReserveKind::ExplicitExemption,
                    None,
                    None,
                    Some("exited"),
                )
            } else if fires {
                (
                    ExpectedReserveKind::FreshValuation,
                    Some(ctx.month),
                    Some(ctx.valuation_date),
                    None,
                )
            } else if let Some(p) = prior {
                (
                    ExpectedReserveKind::ValidCarry,
                    Some(p),
                    ctx.month_dates.get(&p).copied(),
                    None,
                )
            } else {
                (
                    ExpectedReserveKind::ExplicitExemption,
                    None,
                    None,
                    Some("before_first_firing"),
                )
            };
            let mut push_il = |slot: usize, basis: &str, x: ExpectedReserveRef<'static>| {
                b.exp.push((slot, x));
                if let Some(a) = b.aud.as_deref_mut() {
                    a.il_exp.push(x.to_owned_unit(
                        ctx.scenario_id,
                        ctx.block_id,
                        ctx.month,
                        &e.policy_id,
                        basis,
                    ));
                }
            };
            for (vi, v) in cfg.valuations.iter().enumerate() {
                push_il(
                    vs[vi],
                    &v.basis_name,
                    er(kind, sm, sd, ex, !v.floor_at_zero || v.recipe.is_some()),
                );
            }
            if (matches!(e.contract, ContractState::None)
                || !ctx.dispatched_ids.contains(&e.policy_id))
                && !ph.eligible_derived.is_empty()
                && e.state.is_inforce()
                && (fires || prior.is_some())
            {
                let x = er(
                    ExpectedReserveKind::DerivedResult,
                    Some(ctx.month),
                    Some(ctx.valuation_date),
                    None,
                    true,
                );
                for d in &ph.eligible_derived {
                    push_il(h.drv_by_name[d.name.as_str()], &d.name, x);
                }
            }
        }
    }
    let (o, bh) = (ctx.orch, &h.base);
    push_sched(
        ctx,
        e,
        &o.fixed_reserves,
        bh.has_fixed_cohort,
        &h.fam_slots[0],
        |s: &FixedReserveSchedule| s.basis.as_str(),
        |s, e| s.policy_reserve(e.overrides.face_amount, &e.state),
        b,
        0,
    );
    push_sched(
        ctx,
        e,
        &o.iswl_reserves,
        bh.has_iswl_cohort,
        &h.fam_slots[1],
        |s: &IswlReserveSchedule| s.basis.as_str(),
        iswl_policy_reserve,
        b,
        1,
    );
    push_sched(
        ctx,
        e,
        &o.par_wl_reserves,
        bh.has_par_wl_cohort,
        &h.fam_slots[2],
        |s: &ParWlReserveSchedule| s.basis.as_str(),
        |s, e| par_wl_policy_reserve(s, e).statutory(),
        b,
        2,
    );
    if let Some(slot) = h.da_slot
        && bh.da_product_keys.contains(e.product_key.as_str())
    {
        push_fam(
            ctx,
            e,
            slot,
            ACCOUNT_VALUE_BASIS,
            (
                e.state.fund() * e.state.inforce,
                ProducedReserveKind::AccountValueLiability,
                "deferred_annuity",
            ),
            b,
            3,
        );
    }
    Ok(())
}

/// Zero-allocation parallel streaming `reserve_coverage` capture for
/// `ReconciliationMode::InlineInvariants` (`#797b`), matching batch-order sums.
#[expect(clippy::too_many_arguments)]
pub(super) fn capture_block_month_reserve_coverage_inline(
    scenario_id: usize,
    block_id: &str,
    month: u32,
    valuation_date: NaiveDate,
    policies: &[PolicyStateEntry],
    orch: &AlmOrchestrator,
    inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'_>>>,
    econ: &MonthlyEconomicData,
    compact_obs: Vec<CompactReserveObs>,
    dispatched_ids: &HashSet<String>,
    total_reserves: &HashMap<String, f64>,
    month_dates: &BTreeMap<u32, NaiveDate>,
    parallel_policies: bool,
) -> InlineReserveCoverageCapture {
    let fail = |e: String| InlineReserveCoverageCapture {
        eval_error: Some(e),
        ..Default::default()
    };
    let ctx = CaptureCtx {
        scenario_id,
        block_id,
        month,
        valuation_date,
        orch,
        inner_loop_configs,
        has_factor_values: econ.factor_values.is_some(),
        has_rf: econ.risk_free_rate.is_finite() && econ.risk_free_rate > 0.0,
        dispatched_ids,
        month_dates,
    };
    let h = InlineHoist::build(orch, block_id, inner_loop_configs);
    let table = ReserveCoverageBasisTable::new(h.bases.clone());
    let nslots = table.len();
    let init = orch
        .scenario_state()
        .inline_reserve_coverage_scratch
        .lock()
        .ok()
        .and_then(|mut m| m.remove(block_id))
        .unwrap_or_default();
    let mut guard = ScratchGuard(orch, block_id.to_string(), init);
    let sc = &mut guard.2;
    sc.ensure_sorted(policies);

    let has_audit = !orch.audit_policy_ids.is_empty();
    let mut audit_produced = Vec::new();
    if has_audit {
        for o in &compact_obs {
            let Some(e) = policies.get(o.policy_idx) else {
                return fail(format!(
                    "inline reserve_coverage: policy_idx {} >= {}",
                    o.policy_idx,
                    policies.len()
                ));
            };
            if orch.audit_policy_ids.contains(&e.policy_id) {
                let slot = match h.slot_for(o, e) {
                    Ok(s) => s,
                    Err(err) => return fail(err),
                };
                let sd = o
                    .source_date
                    .or_else(|| o.source_month.and_then(|m| month_dates.get(&m).copied()));
                audit_produced.push(
                    pr(o.kind, o.amount, o.source_month, sd, o.execution_path).to_owned_obs(
                        scenario_id,
                        block_id,
                        month,
                        &e.policy_id,
                        h.bases[slot],
                    ),
                );
            }
        }
    }
    if let Err(e) = sc.bucket_obs(policies.len(), compact_obs) {
        return fail(e);
    }
    #[cfg(test)]
    orch.scenario_state()
        .reserve_coverage_capture_modes
        .lock()
        .expect("reserve_coverage_capture_modes lock poisoned")
        .push((month, parallel_policies));
    sc.policy_amounts
        .resize(policies.len().saturating_mul(nslots), f64::NAN);

    let (mut agg_exp, mut agg_prod) = (Vec::new(), Vec::new());
    let (mut agg_audit_exp, mut agg_audit_prod) = (Vec::new(), Vec::new());
    let mut overlays: BTreeMap<String, Vec<AggregateOverlayItem>> = BTreeMap::new();
    if !total_reserves.is_empty()
        && let Some(adj) = orch.block_adjustments.get(block_id)
    {
        let aud_agg = has_audit && orch.audit_policy_ids.contains("__aggregate__");
        for (ai, ra) in adj.reserve_adjustments.iter().enumerate() {
            let amount = ra.amount_at(month);
            if amount == 0.0 {
                continue;
            }
            let x = er(
                ExpectedReserveKind::AggregateOnly,
                Some(month),
                Some(valuation_date),
                None,
                true,
            );
            let y = pr(
                ProducedReserveKind::AggregateOnly,
                amount,
                Some(month),
                Some(valuation_date),
                "block_adjustment",
            );
            agg_exp.push((h.adj_slots[ai], x));
            agg_prod.push((h.adj_slots[ai], y));
            if aud_agg {
                agg_audit_exp.push(x.to_owned_unit(
                    scenario_id,
                    block_id,
                    month,
                    "__aggregate__",
                    &ra.name,
                ));
                agg_audit_prod.push(y.to_owned_obs(
                    scenario_id,
                    block_id,
                    month,
                    "__aggregate__",
                    &ra.name,
                ));
            }
            overlays
                .entry(ra.name.clone())
                .or_default()
                .push(AggregateOverlayItem {
                    kind: AggregateOverlayKind::Adjustment,
                    item_id: ra.name.clone(),
                    amount,
                });
        }
    }
    let has_agg_collision = !agg_exp.is_empty()
        && sc
            .sorted_indices
            .binary_search_by(|&idx| policies[idx].policy_id.as_str().cmp("__aggregate__"))
            .is_ok();

    let (mut partials, mut audit_chunks, mut eval_error) = (Vec::new(), Vec::new(), None);
    let (obs_sorted, obs_offsets) = (&sc.obs_sorted, &sc.obs_offsets);
    if !sc.has_dup_ids && !has_agg_collision {
        let stride = CAPTURE_POLICY_CHUNK.saturating_mul(nslots);
        let run = |(ci, (cp, ca)): (usize, (&[PolicyStateEntry], &mut [f64]))| {
            ca.fill(f64::NAN);
            let (mut p, mut a, mut ps) = (
                ReserveCoverageChunkPartial::new(nslots),
                AuditChunk::default(),
                ReserveCoveragePolicyScratch::with_slots(nslots),
            );
            let (mut eb, mut pb) = (Vec::new(), Vec::new());
            for (li, e) in cp.iter().enumerate() {
                eb.clear();
                pb.clear();
                let pi = ci * CAPTURE_POLICY_CHUNK + li;
                let aud =
                    (has_audit && orch.audit_policy_ids.contains(&e.policy_id)).then_some(&mut a);
                if let Err(err) = fill_policy_refs(
                    e,
                    pi,
                    &ctx,
                    &h,
                    obs_sorted,
                    obs_offsets,
                    &mut RefBufs {
                        exp: &mut eb,
                        prod: &mut pb,
                        aud,
                    },
                ) {
                    return (p, a, Some(err));
                }
                let row = (nslots > 0).then(|| &mut ca[li * nslots..(li + 1) * nslots]);
                if let Err(err) = p.evaluate_policy(
                    scenario_id,
                    block_id,
                    month,
                    &e.policy_id,
                    Some(pi),
                    &table,
                    &eb,
                    &pb,
                    row,
                    &mut ps,
                ) {
                    return (p, a, Some(err));
                }
            }
            (p, a, None)
        };
        let mut amts = std::mem::take(&mut sc.policy_amounts);
        let res: Vec<_> = if parallel_policies && stride > 0 {
            policies
                .par_chunks(CAPTURE_POLICY_CHUNK)
                .zip(amts.par_chunks_mut(stride))
                .enumerate()
                .map(run)
                .collect()
        } else if stride > 0 {
            policies
                .chunks(CAPTURE_POLICY_CHUNK)
                .zip(amts.chunks_mut(stride))
                .enumerate()
                .map(run)
                .collect()
        } else {
            policies
                .chunks(CAPTURE_POLICY_CHUNK)
                .enumerate()
                .map(|(ci, cp)| run((ci, (cp, &mut []))))
                .collect()
        };
        sc.policy_amounts = amts;
        for (p, a, err) in res {
            if eval_error.is_none() {
                eval_error = err;
            }
            partials.push(p);
            if has_audit {
                audit_chunks.push(a);
            }
        }
    } else {
        sc.policy_amounts.fill(f64::NAN);
        let (mut p, mut ps) = (
            ReserveCoverageChunkPartial::new(nslots),
            ReserveCoveragePolicyScratch::with_slots(nslots),
        );
        let (mut eb, mut pb, mut i) = (Vec::new(), Vec::new(), 0);
        while i < sc.sorted_indices.len() {
            let rep = sc.sorted_indices[i];
            let pid = policies[rep].policy_id.as_str();
            let mut j = i + 1;
            while j < sc.sorted_indices.len() && policies[sc.sorted_indices[j]].policy_id == pid {
                j += 1;
            }
            eb.clear();
            pb.clear();
            for &pi in &sc.sorted_indices[i..j] {
                if let Err(e) = fill_policy_refs(
                    &policies[pi],
                    pi,
                    &ctx,
                    &h,
                    obs_sorted,
                    obs_offsets,
                    &mut RefBufs {
                        exp: &mut eb,
                        prod: &mut pb,
                        aud: None,
                    },
                ) {
                    return fail(e);
                }
            }
            if pid == "__aggregate__" && !agg_exp.is_empty() {
                eb.extend_from_slice(&agg_exp);
                pb.extend_from_slice(&agg_prod);
            }
            let row =
                (nslots > 0).then(|| &mut sc.policy_amounts[rep * nslots..(rep + 1) * nslots]);
            if let Err(e) = p.evaluate_policy(
                scenario_id,
                block_id,
                month,
                pid,
                Some(rep),
                &table,
                &eb,
                &pb,
                row,
                &mut ps,
            ) {
                return fail(e);
            }
            i = j;
        }
        partials.push(p);
        if has_audit {
            let mut a = AuditChunk::default();
            for (pi, e) in policies.iter().enumerate() {
                if orch.audit_policy_ids.contains(&e.policy_id) {
                    eb.clear();
                    pb.clear();
                    if let Err(err) = fill_policy_refs(
                        e,
                        pi,
                        &ctx,
                        &h,
                        obs_sorted,
                        obs_offsets,
                        &mut RefBufs {
                            exp: &mut eb,
                            prod: &mut pb,
                            aud: Some(&mut a),
                        },
                    ) {
                        return fail(err);
                    }
                }
            }
            audit_chunks.push(a);
        }
    }
    if let Some(e) = eval_error {
        return fail(e);
    }

    let mut policy_sums_by_slot = vec![(0.0_f64, 0usize); nslots];
    let mut dup_map: HashMap<(usize, usize), Vec<f64>> = HashMap::new();
    for p in &partials {
        for &(pi, sl, amt) in &p.duplicate_amounts {
            dup_map.entry((pi, sl)).or_default().push(amt);
        }
    }
    if nslots > 0 {
        for (pos, &pi) in sc.sorted_indices.iter().enumerate() {
            if sc.has_dup_ids
                && pos > 0
                && policies[pi].policy_id == policies[sc.sorted_indices[pos - 1]].policy_id
            {
                continue;
            }
            for (sl, &v) in sc.policy_amounts[pi * nslots..(pi + 1) * nslots]
                .iter()
                .enumerate()
            {
                if v.is_finite() {
                    policy_sums_by_slot[sl].0 += v;
                    policy_sums_by_slot[sl].1 += 1;
                }
                if let Some(ex) = dup_map.get(&(pi, sl)) {
                    for &x in ex {
                        policy_sums_by_slot[sl].0 += x;
                        policy_sums_by_slot[sl].1 += 1;
                    }
                }
            }
        }
    }

    let mut audit_expected = Vec::new();
    if has_audit {
        for c in &mut audit_chunks {
            audit_expected.append(&mut c.il_exp);
        }
        for fi in 0..4 {
            for c in &mut audit_chunks {
                audit_expected.append(&mut c.fam_exp[fi]);
                audit_produced.append(&mut c.fam_prod[fi]);
            }
        }
        audit_expected.append(&mut agg_audit_exp);
        audit_produced.append(&mut agg_audit_prod);
    }

    if !agg_exp.is_empty() && !has_agg_collision {
        let (mut ap_chunk, mut ascr) = (
            ReserveCoverageChunkPartial::new(nslots),
            ReserveCoveragePolicyScratch::with_slots(nslots),
        );
        if let Err(e) = ap_chunk.evaluate_policy(
            scenario_id,
            block_id,
            month,
            "__aggregate__",
            None,
            &table,
            &agg_exp,
            &agg_prod,
            None,
            &mut ascr,
        ) {
            return fail(e);
        }
        partials.push(ap_chunk);
    }
    #[cfg(test)]
    if has_audit && !(audit_expected.is_empty() && audit_produced.is_empty()) {
        orch.scenario_state()
            .inline_materialized_reserve_records
            .fetch_add(
                (audit_expected.len() + audit_produced.len()) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
    }
    let known = h
        .bases
        .iter()
        .enumerate()
        .filter(|(s, _)| partials.iter().any(|p| p.scope_touched(*s)))
        .map(|(_, &b)| b.to_string())
        .collect();
    let bridges = build_block_bridges(
        scenario_id,
        block_id,
        month,
        known,
        total_reserves,
        overlays,
    );
    InlineReserveCoverageCapture {
        partials,
        policy_sums_by_slot,
        basis_table_owned: h.bases.into_iter().map(str::to_string).collect(),
        bridges,
        audit_expected,
        audit_produced,
        eval_error: None,
    }
}

#[expect(clippy::too_many_arguments)]
fn capture_schedule_map<S>(
    expected_out: &mut Vec<ExpectedReserveUnit>,
    produced_out: &mut Vec<ProducedReserveObservation>,
    scenario_id: usize,
    block_id: &str,
    month: u32,
    valuation_date: NaiveDate,
    policies: &[PolicyStateEntry],
    schedules: &HashMap<String, std::sync::Arc<S>>,
    has_cohort: bool,
    basis_of: fn(&S) -> &str,
    amount_of: fn(&S, &PolicyStateEntry) -> f64,
) {
    if schedules.is_empty() {
        return;
    }
    for entry in policies {
        let Some(sched) = fixed_reserve_for_checked(schedules, entry, has_cohort) else {
            continue;
        };
        let amt = amount_of(sched, entry);
        push_expected_and_opt_obs(
            expected_out,
            produced_out,
            scenario_id,
            block_id,
            month,
            valuation_date,
            entry,
            basis_of(sched),
            Some((amt, ProducedReserveKind::Schedule, "fixed_schedule")),
        );
    }
}

pub(super) fn reconcile_alm_reserve_coverage(
    captures: BTreeMap<(String, u32), BlockMonthReserveCoverageCapture>,
    numerical_policy: &NumericalPolicy,
    collector: &DiagnosticCollector,
) -> Result<ReserveCoverageVerificationReport, String> {
    let (exp_len, prod_len, br_len) = captures.values().fold((0, 0, 0), |(e, p, b), cap| {
        (
            e + cap.expected.len(),
            p + cap.produced.len(),
            b + cap.bridges.len(),
        )
    });
    let mut expected = Vec::with_capacity(exp_len);
    let mut produced = Vec::with_capacity(prod_len);
    let mut bridges = Vec::with_capacity(br_len);

    for cap in captures.into_values() {
        expected.extend(cap.expected);
        produced.extend(cap.produced);
        bridges.extend(cap.bridges);
    }
    let mut port_totals: BTreeMap<(usize, u32, &str), f64> = BTreeMap::new();
    for b in &bridges {
        if b.reported_block_total.is_finite() {
            *port_totals
                .entry((b.scenario_id, b.month, b.basis.as_str()))
                .or_insert(0.0) += b.reported_block_total;
        }
    }
    let portfolio_totals: Vec<ReportedPortfolioReserveTotal> = port_totals
        .into_iter()
        .map(|((scenario_id, month, basis), reported_portfolio_total)| {
            ReportedPortfolioReserveTotal {
                scenario_id,
                month,
                basis: basis.to_string(),
                reported_portfolio_total,
            }
        })
        .collect();

    let report = reconcile_reserve_coverage(
        &expected,
        &produced,
        &bridges,
        &portfolio_totals,
        numerical_policy,
    )?;

    escalate_reserve_coverage_failure(&report, collector);
    Ok(report)
}

/// Emit a single `ReserveCalculationFailed` diagnostic when reserve-coverage
/// verification fails, shared between batch `FullAudit` and inline streaming (`#782a`).
pub(super) fn escalate_reserve_coverage_failure(
    report: &ReserveCoverageVerificationReport,
    collector: &DiagnosticCollector,
) {
    if report.all_passed() {
        return;
    }
    let already_recorded = collector.snapshot().iter().any(|d| {
        d.severity == Severity::Error && d.category == DiagnosticCategory::ReserveCalculationFailed
    });
    if !already_recorded {
        let first = report.first_differing_event.as_ref().map_or_else(
            || "reserve_coverage_mismatch".to_string(),
            |e| {
                format!(
                    "{}:{}:{}:{}:{}",
                    e.block_id, e.month, e.basis, e.policy_id, e.reason
                )
            },
        );
        collector.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::ReserveCalculationFailed,
            context: DiagnosticContext::alm("reserve_coverage", 0),
            message: format!(
                "reserve coverage verification failed ({} exception(s), rsv01={}, rsv02={}, rsv03={}, first={first})",
                report.total_exception_count,
                report.rsv01_passed,
                report.rsv02_passed,
                report.rsv03_passed,
            ),
        });
    }
}

/// Build independent `ReportedPortfolioReserveTotal` rows from `block_results`
/// in deterministic `BTreeMap` block order so inline portfolio bridge checks
/// never compare an accumulator against itself (`#782a`).
pub(super) fn build_independent_portfolio_totals(
    block_results: &HashMap<String, Vec<crate::alm::types::MonthlyBlockResult>>,
    keys: &[(usize, u32, String)],
) -> Vec<ReportedPortfolioReserveTotal> {
    let sorted_blocks: BTreeMap<&str, &[crate::alm::types::MonthlyBlockResult]> = block_results
        .iter()
        .map(|(id, mrs)| (id.as_str(), mrs.as_slice()))
        .collect();
    keys.iter()
        .map(|(scenario_id, month, basis)| {
            let mut total = 0.0;
            for mrs in sorted_blocks.values() {
                if let Some(mr) = mrs.iter().find(|mr| mr.month == *month)
                    && let Some(&v) = mr.total_reserves.get(basis)
                    && v.is_finite()
                {
                    total += v;
                }
            }
            ReportedPortfolioReserveTotal {
                scenario_id: *scenario_id,
                month: *month,
                basis: basis.clone(),
                reported_portfolio_total: total,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::asset_model::SimpleAssetModel;
    use crate::alm::block_adjustments::{BlockAdjustments, ReserveAdjustment, ScheduleEntry};
    use crate::alm::credited_rate::PriorMonthEarned;
    use crate::alm::tests::test_mortality;
    use crate::alm::types::{AssetPortfolio, BlockState, EconomicScenario};
    use crate::alm::{AlmParallelConfig, AlmRunConfig, BlockProduct, CreditedRateStrategy};
    use actuarial_math::annuity::{DeferredAnnuityTemplate, FixedAnnuityTemplate};
    use actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState;
    use flexible_engine::{
        FlexibleAssumptions, InnerLoopValuation, PolicyOverrides, PolicyState, UniversalLifeProduct,
    };
    use std::sync::Arc;

    fn test_econ(months: u32) -> EconomicScenario {
        let m0 = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.0),
        };
        EconomicScenario {
            months: (0..=months)
                .map(|month| MonthlyEconomicData {
                    month,
                    ..m0.clone()
                })
                .collect(),
        }
    }

    #[test]
    fn alm_reserve_coverage_seq_par_0ulp_parity_across_firing_carry_and_adjustments() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let ul = UniversalLifeProduct::new("UL_RSV", 40, 100_000.0, 1_200.0);
        let policies: Vec<PolicyStateEntry> = (1..=150)
            .map(|i| PolicyStateEntry {
                policy_id: format!("P{i:03}"),
                product_id: "UL_RSV".into(),
                product_key: "ul_k".into(),
                issue_date: start,
                state: PolicyState::with_details(10_000.0, 100_000.0, 40 + (i % 10)),
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 1_200.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::None,
            })
            .collect();

        let make_block = || BlockState {
            block_id: "BLK_UL".into(),
            policies: policies.clone(),
            asset_portfolio: AssetPortfolio::new(50_000.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };

        let mortality = test_mortality();
        let val_assump = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
        let il_cfg = InnerLoopConfig {
            frequency: InnerLoopFrequency::Annual,
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".to_string(),
                assumptions: val_assump.clone(),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: None,
        };
        let il_map = HashMap::from([("ul_k".into(), il_cfg)]);
        let assump_map = HashMap::from([("ul_k".into(), val_assump)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("BLK_UL".into(), Box::new(PriorMonthEarned) as _)]);
        let assets: HashMap<String, Box<dyn crate::alm::AssetModel>> =
            HashMap::from([("BLK_UL".into(), Box::new(SimpleAssetModel) as _)]);
        let econ = test_econ(3);
        let cfg = AlmRunConfig {
            projection_months: 3,
            projection_start_date: start,
            economic_scenario: econ,
            seed_credited_rate: 0.04,
        };

        let mut runs = Vec::new();
        let mut modes = Vec::new();
        let mut inline_runs = Vec::new();
        for thresh in [usize::MAX, 16] {
            let make_orch = |mode| {
                let mut orch = AlmOrchestrator::with_parallel_config(
                    HashMap::from([(
                        "ul_k".into(),
                        Arc::new(BlockProduct::UniversalLife(ul.clone())),
                    )]),
                    AlmParallelConfig {
                        block_parallel_threshold: thresh,
                        policy_parallel_threshold: thresh,
                    },
                )
                .with_reconciliation_mode(mode);
                // Trace/audit intentionally empty (REQ-303): coverage must still verify.
                orch.set_block_adjustments(HashMap::from([(
                    "BLK_UL".into(),
                    BlockAdjustments {
                        expense_adjustments: Vec::new(),
                        reserve_adjustments: vec![ReserveAdjustment {
                            name: "aat_addon".into(),
                            schedule: vec![ScheduleEntry {
                                month: 0,
                                amount: 250.0,
                            }],
                        }],
                    },
                )]));
                orch
            };
            let orch = make_orch(actuarial_math::common::ReconciliationMode::FullAudit);
            runs.push(orch.run(
                &mut [make_block()],
                &cfg,
                &assets,
                &strategies,
                &assump_map,
                Some(&il_map),
                None,
            ));
            modes.push(
                orch.scenario_state()
                    .reserve_coverage_capture_modes
                    .lock()
                    .unwrap()
                    .clone(),
            );
            let orch_in = make_orch(actuarial_math::common::ReconciliationMode::InlineInvariants);
            inline_runs.push(orch_in.run(
                &mut [make_block()],
                &cfg,
                &assets,
                &strategies,
                &assump_map,
                Some(&il_map),
                None,
            ));
        }
        for (fa, il) in runs.iter().zip(inline_runs.iter()) {
            let vf = fa.reserve_coverage_verification.as_ref().unwrap();
            let vi = il.reserve_coverage_verification.as_ref().unwrap();
            assert_eq!(
                (
                    vi.rsv01_passed,
                    vi.rsv02_passed,
                    vi.rsv03_passed,
                    vi.expected_units_checked,
                    vi.produced_observations_checked,
                    vi.block_bridges_checked,
                    &vi.basis_scopes,
                    &vi.exceptions,
                    &vi.first_differing_event,
                    vi.cohort_bias.max_abs_error.to_bits(),
                    vi.cohort_bias.signed_aggregate_diff.to_bits(),
                    vi.cohort_bias.materiality_breached,
                ),
                (
                    vf.rsv01_passed,
                    vf.rsv02_passed,
                    vf.rsv03_passed,
                    vf.expected_units_checked,
                    vf.produced_observations_checked,
                    vf.block_bridges_checked,
                    &vf.basis_scopes,
                    &vf.exceptions,
                    &vf.first_differing_event,
                    vf.cohort_bias.max_abs_error.to_bits(),
                    vf.cohort_bias.signed_aggregate_diff.to_bits(),
                    vf.cohort_bias.materiality_breached,
                ),
            );
        }

        let r_seq = runs[0]
            .reserve_coverage_verification
            .as_ref()
            .expect("seq report");
        let r_par = runs[1]
            .reserve_coverage_verification
            .as_ref()
            .expect("par report");
        assert!(r_seq.all_passed(), "seq failed: {r_seq:#?}");
        assert!(r_par.all_passed(), "par failed: {r_par:#?}");
        assert_eq!(r_seq.first_differing_event, r_par.first_differing_event);
        assert!(r_seq.expected_units_checked >= 150 * 4);
        assert_eq!(r_seq.expected_units_checked, r_par.expected_units_checked);
        assert_eq!(
            r_seq.produced_observations_checked,
            r_par.produced_observations_checked
        );
        assert_eq!(r_seq.block_bridges_checked, r_par.block_bridges_checked);
        assert_eq!(r_seq.basis_scopes.len(), r_par.basis_scopes.len());
        for (a, b) in r_seq.basis_scopes.iter().zip(r_par.basis_scopes.iter()) {
            assert_eq!(
                (&a.block_id, a.month, &a.basis),
                (&b.block_id, b.month, &b.basis)
            );
            assert_eq!(a.expected_count, b.expected_count);
            assert_eq!(a.produced_count, b.produced_count);
            assert_eq!(a.exception_count, b.exception_count);
            assert_eq!(a.policy_sum.to_bits(), b.policy_sum.to_bits());
            assert_eq!(
                a.aggregate_adjustments.to_bits(),
                b.aggregate_adjustments.to_bits()
            );
            assert_eq!(a.aggregate_floors.to_bits(), b.aggregate_floors.to_bits());
            assert_eq!(
                a.diversification_credit.to_bits(),
                b.diversification_credit.to_bits()
            );
            assert_eq!(
                a.expected_block_total.to_bits(),
                b.expected_block_total.to_bits()
            );
            assert_eq!(
                a.reported_block_total.to_bits(),
                b.reported_block_total.to_bits()
            );
            assert_eq!(a.abs_bridge_diff.to_bits(), b.abs_bridge_diff.to_bits());
        }
        assert!(
            r_seq
                .basis_scopes
                .iter()
                .any(|s| s.aggregate_adjustments == 250.0)
        );
        // Confirm actual capture branch executed for inception + marched months.
        assert!(policies.len() > 2 * CAPTURE_POLICY_CHUNK);
        assert_eq!(
            modes[0],
            vec![(0, false), (1, false), (2, false), (3, false)]
        );
        assert_eq!(modes[1], vec![(0, true), (1, true), (2, true), (3, true)]);
    }

    #[test]
    fn alm_reserve_coverage_deferred_annuity_and_missing_diag_escalation() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let da = crate::alm::DeferredAnnuityBlockProduct::new(
            "MYGA".into(),
            55,
            DeferredAnnuityTemplate::Fixed(FixedAnnuityTemplate {
                product_code: "MYGA".into(),
                declared_rate: 0.04,
                gmir: 0.01,
                guarantee_years: 5,
                nonforfeiture_rate: 0.02,
                surrender_charge: vec![0.05],
                free_withdrawal_pct: 0.10,
            }),
            HashMap::new(),
        );
        let mut block = BlockState {
            block_id: "BLK_DA".into(),
            policies: vec![PolicyStateEntry {
                policy_id: "DA1".into(),
                product_id: "MYGA".into(),
                product_key: "da_k".into(),
                issue_date: start,
                state: PolicyState::with_details(10_000.0, 0.0, 55),
                overrides: PolicyOverrides {
                    face_amount: 0.0,
                    annual_premium: 10_000.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::DeferredAnnuity {
                    state: DeferredAnnuityState {
                        account_value: 10_000.0,
                        ..Default::default()
                    },
                },
            }],
            asset_portfolio: AssetPortfolio::new(10_000.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };
        let econ = test_econ(1);
        let cfg = AlmRunConfig {
            projection_months: 1,
            projection_start_date: start,
            economic_scenario: econ,
            seed_credited_rate: 0.04,
        };
        let orch = AlmOrchestrator::new(HashMap::from([(
            "da_k".into(),
            Arc::new(BlockProduct::DeferredAnnuity(da)),
        )]));
        let mortality = test_mortality();
        let assump = HashMap::from([("da_k".into(), FlexibleAssumptions::new(&mortality, 0.04))]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("BLK_DA".into(), Box::new(PriorMonthEarned) as _)]);
        let assets: HashMap<String, Box<dyn crate::alm::AssetModel>> =
            HashMap::from([("BLK_DA".into(), Box::new(SimpleAssetModel) as _)]);
        let mut block_fa = block.clone();
        let res = orch.run(
            std::slice::from_mut(&mut block),
            &cfg,
            &assets,
            &strategies,
            &assump,
            None,
            None,
        );
        let rep = res.reserve_coverage_verification.as_ref().unwrap();
        assert!(rep.all_passed(), "DA failed: {rep:#?}");
        let res_fa = orch
            .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit)
            .run(
                std::slice::from_mut(&mut block_fa),
                &cfg,
                &assets,
                &strategies,
                &assump,
                None,
                None,
            );
        let rep_fa = res_fa.reserve_coverage_verification.as_ref().unwrap();
        assert_eq!(
            (
                rep.rsv01_passed,
                rep.rsv02_passed,
                rep.rsv03_passed,
                &rep.basis_scopes,
                rep.expected_units_checked,
                rep.produced_observations_checked,
            ),
            (
                rep_fa.rsv01_passed,
                rep_fa.rsv02_passed,
                rep_fa.rsv03_passed,
                &rep_fa.basis_scopes,
                rep_fa.expected_units_checked,
                rep_fa.produced_observations_checked,
            ),
        );

        // Trace-independent defect escalation and duplicate+omission rejection.
        let mk_exp = |pid: &str, m: u32| ExpectedReserveUnit {
            scenario_id: 0,
            block_id: "BLK".into(),
            month: m,
            policy_id: pid.into(),
            basis: "statutory".into(),
            expected_kind: ExpectedReserveKind::FreshValuation,
            expected_source_month: Some(m),
            expected_source_date: Some(start),
            expected_method: String::new(),
            expected_edition: String::new(),
            expected_execution_path: String::new(),
            exemption_reason: None,
            allow_zero: true,
            allow_negative: false,
        };
        let mk_obs = |pid: &str, m: u32, amt: f64| ProducedReserveObservation {
            scenario_id: 0,
            block_id: "BLK".into(),
            month: m,
            policy_id: pid.into(),
            basis: "statutory".into(),
            produced_kind: ProducedReserveKind::FreshValuation,
            amount: amt,
            source_month: Some(m),
            source_date: Some(start),
            method: String::new(),
            edition: String::new(),
            execution_path: "full_engine".into(),
        };
        let mk_br = |m: u32, rep: f64| {
            vec![ReportedBlockReserveBridge {
                scenario_id: 0,
                block_id: "BLK".into(),
                month: m,
                basis: "statutory".into(),
                reported_block_total: rep,
                overlays: Vec::new(),
            }]
        };
        let pol = NumericalPolicy::default_policy();
        let coll = DiagnosticCollector::new();
        let cap_miss = BTreeMap::from([(
            ("BLK".into(), 0),
            BlockMonthReserveCoverageCapture {
                expected: vec![mk_exp("P1", 0)],
                produced: Vec::new(),
                bridges: mk_br(0, 0.0),
            },
        )]);
        assert!(
            !reconcile_alm_reserve_coverage(cap_miss, &pol, &coll)
                .unwrap()
                .all_passed()
        );
        assert!(coll.take_diagnostics().iter().any(|d| {
            d.severity == Severity::Error
                && d.category == DiagnosticCategory::ReserveCalculationFailed
        }));
        let cap_dup = BTreeMap::from([(
            ("BLK".into(), 12),
            BlockMonthReserveCoverageCapture {
                expected: vec![mk_exp("P1", 12), mk_exp("P2", 12)],
                produced: vec![mk_obs("P1", 12, 100.0), mk_obs("P1", 12, 100.0)],
                bridges: mk_br(12, 200.0),
            },
        )]);
        let coll2 = DiagnosticCollector::new();
        let dup = reconcile_alm_reserve_coverage(cap_dup, &pol, &coll2).unwrap();
        assert!(!dup.rsv02_passed && !dup.all_passed() && dup.rsv03_passed);
    }

    #[test]
    fn capture_serial_vs_parallel_bit_identical_across_chunks_and_families() {
        use actuarial_math::fixed::{crvm_whole_life_reserves, whole_life_values};
        use actuarial_math::policy_month::par_wl::ParWlCell;
        use flexible_engine::InnerLoopValuation;
        use flexible_engine::assumption_bundle::{Frequency, InflationConfig, InflationMode};
        use flexible_engine::assumptions::resolved::ResolvedExpenses;
        use flexible_engine::expense_category::{DurationRow, ExpenseCategory};

        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mort = test_mortality();
        let crvm = crvm_whole_life_reserves(45, None, 100, &mort, 0.04).unwrap();
        let factors: Vec<f64> = (0..75).map(|y| (0.02 * y as f64).min(0.9)).collect();
        let exp_cfg = ResolvedExpenses::new(
            "t".into(),
            InflationConfig {
                mode: InflationMode::Flat,
                base_date: None,
                rate: Some(0.0),
                vector: None,
                vector_frequency: Frequency::default(),
                scenario_index: None,
                real_rate: None,
                margin: None,
                rationale: String::new(),
            },
            vec![ExpenseCategory {
                name: "maint".into(),
                deferrable: false,
                durations: vec![DurationRow {
                    from: 1,
                    per_policy: 10.0,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        );
        let par_cell = ParWlCell {
            base_reserve: ParWlCell::base_reserve_by_year(&crvm.terminal, &factors),
            dividend_bundle: "div".into(),
            expected_interest: 0.04,
            expected_mortality: Arc::new(mort.clone()),
            guaranteed: whole_life_values(45, None, &mort, 0.03).unwrap(),
            valuation: whole_life_values(45, None, &mort, 0.04).unwrap(),
        };
        let ul = UniversalLifeProduct::new("UL_M", 40, 100_000.0, 1_200.0);
        let da = crate::alm::DeferredAnnuityBlockProduct::new(
            "MYGA".into(),
            55,
            DeferredAnnuityTemplate::Fixed(FixedAnnuityTemplate {
                product_code: "MYGA".into(),
                declared_rate: 0.04,
                gmir: 0.01,
                guarantee_years: 5,
                nonforfeiture_rate: 0.02,
                surrender_charge: vec![0.05],
                free_withdrawal_pct: 0.10,
            }),
            HashMap::new(),
        );
        let mut orch = AlmOrchestrator::new(HashMap::from([
            ("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul))),
            ("da_k".into(), Arc::new(BlockProduct::DeferredAnnuity(da))),
        ]));
        orch.fixed_reserves.insert(
            "fx_k".into(),
            Arc::new(FixedReserveSchedule {
                basis: "statutory".into(),
                reserves: actuarial_math::fixed::NetLevelReserves {
                    net_premium: 0.01,
                    terminal: crvm.terminal.clone(),
                },
            }),
        );
        orch.iswl_reserves.insert(
            "iswl_k".into(),
            Arc::new(IswlReserveSchedule {
                basis: "statutory".into(),
                crvm_terminal: crvm.terminal.clone(),
                cash_value_factors: factors.clone(),
            }),
        );
        orch.par_wl_reserves.insert(
            "pwl_k".into(),
            Arc::new(ParWlReserveSchedule {
                basis: "statutory".into(),
                crvm_terminal: crvm.terminal,
                cash_value_factors: factors,
                cell: Arc::new(par_cell),
                expected_expenses: Arc::new(exp_cfg),
            }),
        );
        let assump = FlexibleAssumptions::new(&mort, 0.04).with_max_months(24);
        let il_map = HashMap::from([(
            "ul_k".into(),
            InnerLoopConfig {
                frequency: InnerLoopFrequency::Annual,
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: assump,
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                stochastic: None,
            },
        )]);
        orch.set_block_adjustments(HashMap::from([(
            "MIX".into(),
            BlockAdjustments {
                expense_adjustments: Vec::new(),
                reserve_adjustments: vec![ReserveAdjustment {
                    name: "mix_adj".into(),
                    schedule: vec![ScheduleEntry {
                        month: 0,
                        amount: 125.0,
                    }],
                }],
            },
        )]));
        let keys = ["ul_k", "fx_k", "iswl_k", "pwl_k", "da_k"];
        let policies: Vec<PolicyStateEntry> = (0..150)
            .map(|i| {
                let k = keys[i % keys.len()];
                let mut st = PolicyState::with_details(10_000.0, 100_000.0, 45);
                st.policy_month = 13;
                if i % 15 == 0 {
                    st.inforce = 0.0;
                }
                PolicyStateEntry {
                    policy_id: format!("{k}_{i:03}"),
                    product_id: k.into(),
                    product_key: k.into(),
                    issue_date: start,
                    state: st,
                    overrides: PolicyOverrides {
                        face_amount: 100_000.0,
                        annual_premium: 1_200.0,
                        premium_mode: Some(12),
                        minimum_monthly_premium: None,
                    },
                    vul_returns: None,
                    contract: if k == "da_k" {
                        ContractState::DeferredAnnuity {
                            state: DeferredAnnuityState {
                                account_value: 10_000.0,
                                ..Default::default()
                            },
                        }
                    } else {
                        ContractState::None
                    },
                }
            })
            .collect();
        let econ = test_econ(13);
        let month_dates = BTreeMap::from([
            (0, start),
            (12, NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()),
            (13, NaiveDate::from_ymd_opt(2027, 2, 1).unwrap()),
        ]);
        let dispatched = HashSet::new();
        let totals = HashMap::from([("statutory".into(), 1.0), (ACCOUNT_VALUE_BASIS.into(), 1.0)]);

        for m in [0u32, 12, 13] {
            let mut ps = policies.clone();
            if m == 0 {
                for p in &mut ps {
                    p.state.policy_month = 0;
                }
            } else if m == 12 {
                for p in &mut ps {
                    p.state.policy_month = 12;
                }
            }
            let prefix = vec![
                ProducedReserveObservation {
                    scenario_id: 0,
                    block_id: "MIX".into(),
                    month: m,
                    policy_id: "il_prefix_1".into(),
                    basis: "statutory".into(),
                    produced_kind: ProducedReserveKind::FreshValuation,
                    amount: 11.25,
                    source_month: Some(m),
                    source_date: Some(month_dates[&m]),
                    method: String::new(),
                    edition: String::new(),
                    execution_path: "full_engine".into(),
                },
                ProducedReserveObservation {
                    scenario_id: 0,
                    block_id: "MIX".into(),
                    month: m,
                    policy_id: "il_prefix_2".into(),
                    basis: "statutory".into(),
                    produced_kind: ProducedReserveKind::FreshValuation,
                    amount: 22.5,
                    source_month: Some(m),
                    source_date: Some(month_dates[&m]),
                    method: String::new(),
                    edition: String::new(),
                    execution_path: "full_engine".into(),
                },
            ];
            let seq = capture_block_month_reserve_coverage(
                0,
                "MIX",
                m,
                month_dates[&m],
                &ps,
                &orch,
                Some(&il_map),
                &econ.months[m as usize],
                prefix.clone(),
                &dispatched,
                &totals,
                &month_dates,
                false,
            );
            let par = capture_block_month_reserve_coverage(
                0,
                "MIX",
                m,
                month_dates[&m],
                &ps,
                &orch,
                Some(&il_map),
                &econ.months[m as usize],
                prefix.clone(),
                &dispatched,
                &totals,
                &month_dates,
                true,
            );
            assert_eq!(seq.expected.len(), par.expected.len());
            for (a, b) in seq.expected.iter().zip(par.expected.iter()) {
                assert_eq!(
                    (
                        a.scenario_id,
                        &a.block_id,
                        a.month,
                        &a.policy_id,
                        &a.basis,
                        a.expected_kind,
                        a.expected_source_month,
                        a.expected_source_date,
                        &a.exemption_reason,
                        a.allow_zero,
                        a.allow_negative
                    ),
                    (
                        b.scenario_id,
                        &b.block_id,
                        b.month,
                        &b.policy_id,
                        &b.basis,
                        b.expected_kind,
                        b.expected_source_month,
                        b.expected_source_date,
                        &b.exemption_reason,
                        b.allow_zero,
                        b.allow_negative
                    ),
                );
            }
            assert_eq!(seq.produced.len(), par.produced.len());
            for (a, b) in seq.produced.iter().zip(par.produced.iter()) {
                assert_eq!(
                    (
                        a.scenario_id,
                        &a.block_id,
                        a.month,
                        &a.policy_id,
                        &a.basis,
                        a.produced_kind,
                        a.amount.to_bits(),
                        a.source_month,
                        a.source_date,
                        &a.execution_path
                    ),
                    (
                        b.scenario_id,
                        &b.block_id,
                        b.month,
                        &b.policy_id,
                        &b.basis,
                        b.produced_kind,
                        b.amount.to_bits(),
                        b.source_month,
                        b.source_date,
                        &b.execution_path
                    ),
                );
            }
            assert_eq!(seq.bridges.len(), par.bridges.len());
            for (a, b) in seq.bridges.iter().zip(par.bridges.iter()) {
                assert_eq!(
                    (
                        a.scenario_id,
                        &a.block_id,
                        a.month,
                        &a.basis,
                        a.reported_block_total.to_bits(),
                        a.overlays.len()
                    ),
                    (
                        b.scenario_id,
                        &b.block_id,
                        b.month,
                        &b.basis,
                        b.reported_block_total.to_bits(),
                        b.overlays.len()
                    ),
                );
                for (oa, ob) in a.overlays.iter().zip(b.overlays.iter()) {
                    assert_eq!(
                        (oa.kind, &oa.item_id, oa.amount.to_bits()),
                        (ob.kind, &ob.item_id, ob.amount.to_bits())
                    );
                }
            }
            // Inner-loop produced prefix remains intact at front.
            assert_eq!(seq.produced[0].policy_id, "il_prefix_1");
            assert_eq!(seq.produced[1].policy_id, "il_prefix_2");
            assert!(seq.bridges.iter().any(|b| !b.overlays.is_empty()));
            // Per-family non-empty expected (all 5) and produced (all 4 schedule/AV) coverage.
            for fam in ["ul_k_", "fx_k_", "iswl_k_", "pwl_k_", "da_k_"] {
                assert!(
                    seq.expected.iter().any(|u| u.policy_id.starts_with(fam)),
                    "missing expected for family {fam} at month {m}"
                );
            }
            for fam in ["fx_k_", "iswl_k_", "pwl_k_", "da_k_"] {
                assert!(
                    seq.produced.iter().any(|p| p.policy_id.starts_with(fam)),
                    "missing produced for family {fam} at month {m}"
                );
            }
            assert!(
                seq.expected
                    .iter()
                    .any(|u| u.expected_kind == ExpectedReserveKind::ExplicitExemption)
            );
            assert!(
                seq.produced
                    .iter()
                    .any(|p| p.produced_kind == ProducedReserveKind::Schedule)
            );
            assert!(
                seq.produced
                    .iter()
                    .any(|p| p.produced_kind == ProducedReserveKind::AccountValueLiability)
            );
            if m == 12 {
                assert!(
                    seq.expected
                        .iter()
                        .any(|u| u.expected_kind == ExpectedReserveKind::FreshValuation)
                );
            }
            if m == 13 {
                assert!(
                    seq.expected
                        .iter()
                        .any(|u| u.expected_kind == ExpectedReserveKind::ValidCarry)
                );
            }
            let np = NumericalPolicy::default_policy();
            let pts_from = |brs: &[ReportedBlockReserveBridge]| -> Vec<_> {
                let mut map: BTreeMap<String, f64> = BTreeMap::new();
                for b in brs {
                    if b.reported_block_total.is_finite() {
                        *map.entry(b.basis.clone()).or_insert(0.0) += b.reported_block_total;
                    }
                }
                map.into_iter()
                    .map(
                        |(basis, reported_portfolio_total)| ReportedPortfolioReserveTotal {
                            scenario_id: 0,
                            month: m,
                            basis,
                            reported_portfolio_total,
                        },
                    )
                    .collect()
            };
            let run_in = |len: usize, par_mode: bool| {
                let sub = &ps[..len];
                let compact_prefix = vec![
                    CompactReserveObs {
                        policy_idx: 0,
                        basis: ObsBasis::Valuation(0),
                        kind: ProducedReserveKind::FreshValuation,
                        amount: 11.25,
                        source_month: Some(m),
                        source_date: Some(month_dates[&m]),
                        execution_path: "full_engine",
                    },
                    CompactReserveObs {
                        policy_idx: 5,
                        basis: ObsBasis::Valuation(0),
                        kind: ProducedReserveKind::FreshValuation,
                        amount: 22.5,
                        source_month: Some(m),
                        source_date: Some(month_dates[&m]),
                        execution_path: "full_engine",
                    },
                ];
                let full_prefix: Vec<_> = compact_prefix
                    .iter()
                    .map(|c| ProducedReserveObservation {
                        scenario_id: 0,
                        block_id: "MIX".into(),
                        month: m,
                        policy_id: sub[c.policy_idx].policy_id.clone(),
                        basis: "statutory".into(),
                        produced_kind: c.kind,
                        amount: c.amount,
                        source_month: c.source_month,
                        source_date: c.source_date,
                        method: String::new(),
                        edition: String::new(),
                        execution_path: c.execution_path.into(),
                    })
                    .collect();
                let batch = capture_block_month_reserve_coverage(
                    0,
                    "MIX",
                    m,
                    month_dates[&m],
                    sub,
                    &orch,
                    Some(&il_map),
                    &econ.months[m as usize],
                    full_prefix,
                    &dispatched,
                    &totals,
                    &month_dates,
                    par_mode,
                );
                let fa = reconcile_reserve_coverage(
                    &batch.expected,
                    &batch.produced,
                    &batch.bridges,
                    &pts_from(&batch.bridges),
                    &np,
                )
                .unwrap();
                let cap = capture_block_month_reserve_coverage_inline(
                    0,
                    "MIX",
                    m,
                    month_dates[&m],
                    sub,
                    &orch,
                    Some(&il_map),
                    &econ.months[m as usize],
                    compact_prefix,
                    &dispatched,
                    &totals,
                    &month_dates,
                    par_mode,
                );
                assert!(cap.eval_error.is_none(), "{:?}", cap.eval_error);
                let bases: Vec<&str> = cap.basis_table_owned.iter().map(String::as_str).collect();
                let table = ReserveCoverageBasisTable::new(bases);
                let mut acc = actuarial_math::common::ReserveCoverageInlineAccumulator::new();
                acc.absorb_streamed_block_month(
                    0,
                    "MIX",
                    m,
                    &table,
                    cap.partials,
                    &cap.policy_sums_by_slot,
                    &cap.bridges,
                    &np,
                )
                .unwrap();
                let il = acc.finish(&pts_from(&cap.bridges), &np).unwrap();
                assert_eq!(
                    (
                        il.rsv01_passed,
                        il.rsv02_passed,
                        il.rsv03_passed,
                        il.expected_units_checked,
                        il.produced_observations_checked,
                        il.block_bridges_checked,
                        &il.basis_scopes,
                        &il.exceptions,
                        il.cohort_bias.max_abs_error.to_bits(),
                        il.cohort_bias.signed_aggregate_diff.to_bits(),
                        il.cohort_bias.materiality_breached,
                    ),
                    (
                        fa.rsv01_passed,
                        fa.rsv02_passed,
                        fa.rsv03_passed,
                        fa.expected_units_checked,
                        fa.produced_observations_checked,
                        fa.block_bridges_checked,
                        &fa.basis_scopes,
                        &fa.exceptions,
                        fa.cohort_bias.max_abs_error.to_bits(),
                        fa.cohort_bias.signed_aggregate_diff.to_bits(),
                        fa.cohort_bias.materiality_breached,
                    ),
                );
            };
            for len in [66usize, 130] {
                run_in(len, false);
                run_in(len, true);
            }
        }
    }

    #[test]
    fn inline_capture_detects_duplicate_policy_ids_across_distinct_entries() {
        use flexible_engine::InnerLoopValuation;
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mort = test_mortality();
        let ul = UniversalLifeProduct::new("UL_DUP", 40, 100_000.0, 1_200.0);
        let mut orch = AlmOrchestrator::new(HashMap::from([(
            "ul_k".into(),
            Arc::new(BlockProduct::UniversalLife(ul)),
        )]));
        orch.audit_policy_ids = HashSet::from(["DUP".into(), "A_0".into()]);
        let assump = FlexibleAssumptions::new(&mort, 0.04).with_max_months(24);
        let il_map = HashMap::from([(
            "ul_k".into(),
            InnerLoopConfig {
                frequency: InnerLoopFrequency::Annual,
                valuations: vec![InnerLoopValuation {
                    basis_name: "statutory".into(),
                    assumptions: assump,
                    reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                    premium_per_payment: None,
                    floor_at_zero: false,
                    recipe: None,
                    prescribed_assumptions: None,
                    alt_min_assumptions: None,
                    scenario_registry: None,
                }],
                stochastic: None,
            },
        )]);
        let mk = |pid: &str| PolicyStateEntry {
            policy_id: pid.into(),
            product_id: "UL_DUP".into(),
            product_key: "ul_k".into(),
            issue_date: start,
            state: PolicyState::with_details(10_000.0, 100_000.0, 40),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: ContractState::None,
        };
        // Unsorted order with two distinct entries sharing policy_id "DUP".
        let ps = vec![mk("Z_1"), mk("DUP"), mk("A_0"), mk("DUP")];
        let econ = test_econ(0);
        let dates = BTreeMap::from([(0, start)]);
        let totals = HashMap::from([("statutory".into(), 600.0)]);
        let disp = HashSet::new();
        let compact: Vec<_> = (0..ps.len())
            .map(|pi| CompactReserveObs {
                policy_idx: pi,
                basis: ObsBasis::Valuation(0),
                kind: ProducedReserveKind::FreshValuation,
                amount: 100.0 * (pi as f64 + 1.0),
                source_month: Some(0),
                source_date: Some(start),
                execution_path: "full_engine",
            })
            .collect();
        let full: Vec<_> = compact
            .iter()
            .map(|c| ProducedReserveObservation {
                scenario_id: 0,
                block_id: "B_DUP".into(),
                month: 0,
                policy_id: ps[c.policy_idx].policy_id.clone(),
                basis: "statutory".into(),
                produced_kind: c.kind,
                amount: c.amount,
                source_month: c.source_month,
                source_date: c.source_date,
                method: String::new(),
                edition: String::new(),
                execution_path: c.execution_path.into(),
            })
            .collect();
        let np = NumericalPolicy::default_policy();
        let batch = capture_block_month_reserve_coverage(
            0,
            "B_DUP",
            0,
            start,
            &ps,
            &orch,
            Some(&il_map),
            &econ.months[0],
            full,
            &disp,
            &totals,
            &dates,
            false,
        );
        let pts = vec![ReportedPortfolioReserveTotal {
            scenario_id: 0,
            month: 0,
            basis: "statutory".into(),
            reported_portfolio_total: 600.0,
        }];
        let fa =
            reconcile_reserve_coverage(&batch.expected, &batch.produced, &batch.bridges, &pts, &np)
                .unwrap();
        let exp_aud: Vec<_> = batch
            .expected
            .into_iter()
            .filter(|u| orch.audit_policy_ids.contains(&u.policy_id))
            .collect();
        let prod_aud: Vec<_> = batch
            .produced
            .into_iter()
            .filter(|o| orch.audit_policy_ids.contains(&o.policy_id))
            .collect();
        for par_mode in [false, true] {
            let cap = capture_block_month_reserve_coverage_inline(
                0,
                "B_DUP",
                0,
                start,
                &ps,
                &orch,
                Some(&il_map),
                &econ.months[0],
                compact.clone(),
                &disp,
                &totals,
                &dates,
                par_mode,
            );
            assert!(cap.eval_error.is_none(), "{:?}", cap.eval_error);
            assert_eq!(cap.audit_expected, exp_aud);
            assert_eq!(cap.audit_produced, prod_aud);
            let bases: Vec<&str> = cap.basis_table_owned.iter().map(String::as_str).collect();
            let table = ReserveCoverageBasisTable::new(bases);
            let mut acc = actuarial_math::common::ReserveCoverageInlineAccumulator::new();
            acc.absorb_streamed_block_month(
                0,
                "B_DUP",
                0,
                &table,
                cap.partials,
                &cap.policy_sums_by_slot,
                &cap.bridges,
                &np,
            )
            .unwrap();
            let il = acc.finish(&pts, &np).unwrap();
            use actuarial_math::common::ReserveCoverageExceptionKind as K;
            assert!(!il.rsv01_passed && !il.rsv02_passed);
            assert!(
                il.exception_counts_by_kind
                    .contains_key(&K::InvalidInventoryRule)
            );
            assert!(
                il.exception_counts_by_kind
                    .contains_key(&K::DuplicatePolicyReserve)
            );
            assert_eq!(
                (
                    il.rsv01_passed,
                    il.rsv02_passed,
                    il.rsv03_passed,
                    &il.exception_counts_by_kind,
                    &il.basis_scopes,
                    &il.exceptions,
                ),
                (
                    fa.rsv01_passed,
                    fa.rsv02_passed,
                    fa.rsv03_passed,
                    &fa.exception_counts_by_kind,
                    &fa.basis_scopes,
                    &fa.exceptions,
                ),
            );
        }
    }

    #[test]
    fn inline_capture_detects_policy_id_colliding_with_aggregate_adjustment() {
        use actuarial_math::common::{ReconciliationMode as RM, ReserveCoverageExceptionKind as K};
        use flexible_engine::InnerLoopValuation;

        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let ul = UniversalLifeProduct::new("UL_AGG", 40, 100_000.0, 1_200.0);
        let mortality = test_mortality();
        let val_assump = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
        let policies: Vec<PolicyStateEntry> = (1..=150)
            .map(|i| PolicyStateEntry {
                policy_id: if i == 75 {
                    "__aggregate__".into()
                } else {
                    format!("P{i:03}")
                },
                product_id: "UL_AGG".into(),
                product_key: "ul_k".into(),
                issue_date: start,
                state: PolicyState::with_details(10_000.0, 100_000.0, 40 + (i % 10)),
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 1_200.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::None,
            })
            .collect();
        let make_block = |ps: Vec<PolicyStateEntry>| BlockState {
            block_id: "BLK_AGG".into(),
            policies: ps,
            asset_portfolio: AssetPortfolio::new(50_000.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };
        let make_il = |zero_reserve: bool| {
            let reserve_fn: Arc<
                dyn Fn(&flexible_engine::InnerLoopAccumulator) -> f64 + Send + Sync,
            > = if zero_reserve {
                Arc::new(|_| 0.0)
            } else {
                Arc::new(|acc| acc.pv_benefits - acc.pv_premiums)
            };
            HashMap::from([(
                "ul_k".into(),
                InnerLoopConfig {
                    frequency: InnerLoopFrequency::Annual,
                    valuations: vec![InnerLoopValuation {
                        basis_name: "statutory".into(),
                        assumptions: val_assump.clone(),
                        reserve_fn,
                        premium_per_payment: None,
                        floor_at_zero: false,
                        recipe: None,
                        prescribed_assumptions: None,
                        alt_min_assumptions: None,
                        scenario_registry: None,
                    }],
                    stochastic: None,
                },
            )])
        };
        let assump_map = HashMap::from([("ul_k".into(), val_assump.clone())]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("BLK_AGG".into(), Box::new(PriorMonthEarned) as _)]);
        let assets: HashMap<String, Box<dyn crate::alm::AssetModel>> =
            HashMap::from([("BLK_AGG".into(), Box::new(SimpleAssetModel) as _)]);
        let cfg = AlmRunConfig {
            projection_months: 1,
            projection_start_date: start,
            economic_scenario: test_econ(1),
            seed_credited_rate: 0.04,
        };
        let run_mode = |mode: RM, thresh: usize, ps: &[PolicyStateEntry], zero: bool, aud: bool| {
            let mut orch = AlmOrchestrator::with_parallel_config(
                HashMap::from([(
                    "ul_k".into(),
                    Arc::new(BlockProduct::UniversalLife(ul.clone())),
                )]),
                AlmParallelConfig {
                    block_parallel_threshold: thresh,
                    policy_parallel_threshold: thresh,
                },
            )
            .with_reconciliation_mode(mode);
            orch.set_block_adjustments(HashMap::from([(
                "BLK_AGG".into(),
                BlockAdjustments {
                    expense_adjustments: Vec::new(),
                    reserve_adjustments: vec![ReserveAdjustment {
                        name: "statutory".into(),
                        schedule: vec![ScheduleEntry {
                            month: 0,
                            amount: 250.0,
                        }],
                    }],
                },
            )]));
            if aud {
                orch.audit_policy_ids = HashSet::from(["__aggregate__".into()]);
            }
            let il = make_il(zero);
            let res = orch.run(
                &mut [make_block(ps.to_vec())],
                &cfg,
                &assets,
                &strategies,
                &assump_map,
                Some(&il),
                None,
            );
            (orch, res)
        };

        // Case 1: Validator's exact counterexample (150 policies, statutory = 0.0, adj = statutory).
        for thresh in [usize::MAX, 16] {
            let (_, r_fa) = run_mode(RM::FullAudit, thresh, &policies, true, false);
            let (_, r_in) = run_mode(RM::InlineInvariants, thresh, &policies, true, false);
            let vf = r_fa.reserve_coverage_verification.as_ref().unwrap();
            let vi = r_in.reserve_coverage_verification.as_ref().unwrap();
            assert_eq!(
                (vf.rsv01_passed, vf.rsv02_passed, vf.rsv03_passed),
                (false, false, true)
            );
            assert_eq!(
                (vi.rsv01_passed, vi.rsv02_passed, vi.rsv03_passed),
                (false, false, true)
            );
            assert!(
                vi.exception_counts_by_kind
                    .contains_key(&K::InvalidInventoryRule)
            );
            assert!(
                vi.exception_counts_by_kind
                    .contains_key(&K::DuplicatePolicyReserve)
            );
            assert_eq!(
                (
                    &vi.exception_counts_by_kind,
                    &vi.exceptions,
                    &vi.basis_scopes,
                    vi.cohort_bias.max_abs_error.to_bits(),
                    vi.cohort_bias.signed_aggregate_diff.to_bits(),
                    vi.cohort_bias.materiality_breached,
                ),
                (
                    &vf.exception_counts_by_kind,
                    &vf.exceptions,
                    &vf.basis_scopes,
                    vf.cohort_bias.max_abs_error.to_bits(),
                    vf.cohort_bias.signed_aggregate_diff.to_bits(),
                    vf.cohort_bias.materiality_breached,
                ),
            );
        }

        // Case 2: Non-zero reserve + exited "__aggregate__" policy + audit_policy_ids.
        let mut exited_ps = policies[..4].to_vec();
        exited_ps[1].policy_id = "__aggregate__".into();
        exited_ps[1].state.inforce = 0.0;
        for thresh in [usize::MAX, 16] {
            let (o_fa, r_fa) = run_mode(RM::FullAudit, thresh, &exited_ps, false, true);
            let (_, r_in) = run_mode(RM::InlineInvariants, thresh, &exited_ps, false, true);
            let vf = r_fa.reserve_coverage_verification.as_ref().unwrap();
            let vi = r_in.reserve_coverage_verification.as_ref().unwrap();
            assert!(!vi.rsv01_passed);
            assert!(
                vi.exception_counts_by_kind
                    .contains_key(&K::InvalidInventoryRule)
            );
            assert_eq!(
                (
                    vi.rsv01_passed,
                    vi.rsv02_passed,
                    vi.rsv03_passed,
                    &vi.exception_counts_by_kind,
                    &vi.exceptions,
                    &vi.basis_scopes,
                ),
                (
                    vf.rsv01_passed,
                    vf.rsv02_passed,
                    vf.rsv03_passed,
                    &vf.exception_counts_by_kind,
                    &vf.exceptions,
                    &vf.basis_scopes,
                ),
            );
            let exp_aud: Vec<_> = o_fa
                .retained_expected_reserve_units()
                .into_iter()
                .filter(|u| u.policy_id == "__aggregate__")
                .collect();
            let prod_aud: Vec<_> = o_fa
                .retained_produced_reserve_observations()
                .into_iter()
                .filter(|o| o.policy_id == "__aggregate__")
                .collect();
            assert_eq!(r_in.audit_expected_reserve_units, exp_aud);
            assert_eq!(r_in.audit_produced_reserve_observations, prod_aud);
        }
    }

    #[test]
    fn reserve_coverage_run_preserving_caches_scenario_isolation() {
        let ul = UniversalLifeProduct::new("UL_ISO", 40, 100_000.0, 1_200.0);
        let mortality = test_mortality();
        let val_assump = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
        let il_cfg = InnerLoopConfig {
            frequency: InnerLoopFrequency::Annual,
            valuations: vec![InnerLoopValuation {
                basis_name: "statutory".to_string(),
                assumptions: val_assump.clone(),
                reserve_fn: Arc::new(|acc| acc.pv_benefits - acc.pv_premiums),
                premium_per_payment: None,
                floor_at_zero: false,
                recipe: None,
                prescribed_assumptions: None,
                alt_min_assumptions: None,
                scenario_registry: None,
            }],
            stochastic: None,
        };
        let il_map = HashMap::from([("ul_k".into(), il_cfg)]);
        let assump_map = HashMap::from([("ul_k".into(), val_assump)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("BLK_ISO".into(), Box::new(PriorMonthEarned) as _)]);
        let assets: HashMap<String, Box<dyn crate::alm::AssetModel>> =
            HashMap::from([("BLK_ISO".into(), Box::new(SimpleAssetModel) as _)]);
        let orch = AlmOrchestrator::new(HashMap::from([(
            "ul_k".into(),
            Arc::new(BlockProduct::UniversalLife(ul)),
        )]))
        .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);

        let make_block = |start: NaiveDate| BlockState {
            block_id: "BLK_ISO".into(),
            policies: vec![PolicyStateEntry {
                policy_id: "ISO1".into(),
                product_id: "UL_ISO".into(),
                product_key: "ul_k".into(),
                issue_date: start,
                state: PolicyState::with_details(10_000.0, 100_000.0, 40),
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 1_200.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::None,
            }],
            asset_portfolio: AssetPortfolio::new(50_000.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };

        let s0_start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let s1_start = NaiveDate::from_ymd_opt(2028, 6, 1).unwrap();
        let c0 = AlmRunConfig {
            projection_months: 15,
            projection_start_date: s0_start,
            economic_scenario: test_econ(15),
            seed_credited_rate: 0.04,
        };
        let c1 = AlmRunConfig {
            projection_months: 6,
            projection_start_date: s1_start,
            economic_scenario: test_econ(6),
            seed_credited_rate: 0.04,
        };
        orch.set_outer_scenario_index(0);
        let r0 = orch.run_preserving_caches(
            vec![make_block(s0_start)],
            &c0,
            &assets,
            &strategies,
            &assump_map,
            Some(&il_map),
            None,
        );
        assert!(
            r0.reserve_coverage_verification
                .as_ref()
                .unwrap()
                .all_passed()
        );
        assert_eq!(r0.assurance_timing.reserve_coverage.retained[0].count, 16);
        let s0_m12 = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let exp0 = orch.retained_expected_reserve_units();
        for m in 1..=11u32 {
            let u = exp0.iter().find(|u| u.month == m).unwrap();
            assert_eq!(
                (
                    u.scenario_id,
                    u.expected_kind,
                    u.expected_source_month,
                    u.expected_source_date
                ),
                (0, ExpectedReserveKind::ValidCarry, Some(0), Some(s0_start))
            );
        }
        for m in 13..=15u32 {
            let u = exp0.iter().find(|u| u.month == m).unwrap();
            assert_eq!(
                (
                    u.scenario_id,
                    u.expected_kind,
                    u.expected_source_month,
                    u.expected_source_date
                ),
                (0, ExpectedReserveKind::ValidCarry, Some(12), Some(s0_m12))
            );
        }
        assert!(
            orch.retained_produced_reserve_observations()
                .iter()
                .all(|o| o.scenario_id == 0)
        );

        orch.set_outer_scenario_index(1);
        let r1 = orch.run_preserving_caches(
            vec![make_block(s1_start)],
            &c1,
            &assets,
            &strategies,
            &assump_map,
            Some(&il_map),
            None,
        );
        assert!(
            r1.reserve_coverage_verification
                .as_ref()
                .unwrap()
                .all_passed()
        );
        assert_eq!(r1.assurance_timing.reserve_coverage.retained[0].count, 7);
        let st1 = orch.scenario_state();
        let dates1 = st1.reserve_month_dates.lock().unwrap();
        assert_eq!(dates1["BLK_ISO"].len(), 7);
        assert_eq!(dates1["BLK_ISO"][&0], s1_start);
        assert!(dates1["BLK_ISO"].values().all(|&d| d >= s1_start));
        let exp1 = orch.retained_expected_reserve_units();
        for m in 1..=6u32 {
            let u = exp1.iter().find(|u| u.month == m).unwrap();
            assert_eq!(
                (
                    u.scenario_id,
                    u.expected_kind,
                    u.expected_source_month,
                    u.expected_source_date
                ),
                (1, ExpectedReserveKind::ValidCarry, Some(0), Some(s1_start))
            );
        }
        assert!(exp1.iter().all(|u| u.scenario_id == 1
            && u.month <= 6
            && u.expected_source_date.is_none_or(|d| d >= s1_start)));
        assert!(
            orch.retained_produced_reserve_observations()
                .iter()
                .all(|o| o.scenario_id == 1
                    && o.month <= 6
                    && o.source_date.is_none_or(|d| d >= s1_start))
        );
    }
}
