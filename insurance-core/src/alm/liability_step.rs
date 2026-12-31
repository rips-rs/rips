//! Phase-2 liability stepping & asset-independent test boundary (`#628` Track 3B,
//! `spec/alm-extension-boundaries` `REQ-201..202`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use actuarial_math::common::numerical::DeterministicRule;
use actuarial_math::common::{
    ACCOUNT_VALUE_METRIC_ID, ContractValueChunkPartial, INFORCE_EXPOSURE_METRIC_ID, OtherExitKind,
    PolicyMonthContractValueObservation, PolicyMonthPopulationObservation,
    PolicyMonthReinsuranceObservation, PopulationChunkPartial, PopulationRecordView,
    ReconciliationMode,
};
use actuarial_math::policy_month::par_wl::ParWlInputs;
use chrono::NaiveDate;
use flexible_engine::fund_bucket::NewMoneyCrediting;
use flexible_engine::{FlexibleAssumptions, MonthlyPeriod};
use rayon::prelude::*;

use crate::diagnostics::{Diagnostic, DiagnosticCollector};

use super::block_product::{BlockProduct, schedules_have_cohort_keys};
use super::contract_value::{
    CvScratch, PreStepContractSnapshot, fill_departure as cv_fill_departure,
    fill_stepped_policy as cv_fill_stepped_policy,
};
use super::credited_rate::CreditedRateContext;
use super::events::{AlmEvent, AlmEventDispatcher};
use super::population::{
    ContractValueCursorEntry, ContractValueCursorSet, PopulationCursorEntry, PopulationCursorSet,
    SteppedPolicyObsCtx, observation_view_for_departure, observation_view_for_stepped_policy,
};
use super::run_state::{AlmEvidence as Ev, ScenarioRunState};
use super::types::{AlmRunConfig, BlockState, MonthlyEconomicData, PolicyStateEntry};
use super::{
    AlmOrchestrator, Phase1CreditingOutcome, departure_period_from, lapse_before_cycle, reinsurance,
};

pub(super) const PHASE2_POLICY_CHUNK: usize = 64;

#[derive(Clone, Copy)]
pub(super) enum PopulationCaptureMode<'a> {
    FullAudit,
    Inline {
        inforce_rule: &'a DeterministicRule,
        audit_policy_ids: &'a HashSet<String>,
    },
    Tainted,
}

#[derive(Clone, Copy)]
pub(super) enum ContractValueCaptureMode<'a> {
    FullAudit,
    Inline {
        av_rule: &'a DeterministicRule,
        audit_policy_ids: &'a HashSet<String>,
    },
    Tainted,
}

fn record_population_obs(
    view: PopulationRecordView<'_>,
    cursor: Option<&mut PopulationCursorEntry>,
    mode: PopulationCaptureMode<'_>,
    out: &mut StepChunkOutput,
) {
    match mode {
        PopulationCaptureMode::FullAudit => {
            out.population_evaluated_count += 1;
            out.population_observations.push(view.to_observation());
        }
        PopulationCaptureMode::Inline {
            inforce_rule,
            audit_policy_ids,
        } => {
            let prev = cursor.as_ref().and_then(|c| c.state);
            let partial = out
                .population_inline
                .get_or_insert_with(PopulationChunkPartial::new);
            match partial.push_observation(view, prev, inforce_rule) {
                Ok(next) => {
                    if let Some(c) = cursor {
                        c.state = Some(next);
                    }
                }
                Err(err) => {
                    if out.population_inline_error.is_none() {
                        out.population_inline_error = Some(err);
                    }
                }
            }
            out.population_evaluated_count += 1;
            if !audit_policy_ids.is_empty() && audit_policy_ids.contains(view.policy_id) {
                out.population_observations.push(view.to_observation());
            }
        }
        PopulationCaptureMode::Tainted => {}
    }
}

fn record_contract_value_obs(
    scratch: &mut CvScratch,
    cursor: Option<&mut ContractValueCursorEntry>,
    mode: ContractValueCaptureMode<'_>,
    out: &mut StepChunkOutput,
) {
    match mode {
        ContractValueCaptureMode::FullAudit => {
            out.contract_value_evaluated_count += 1;
            out.contract_value_observations.push(scratch.obs.clone());
        }
        ContractValueCaptureMode::Inline {
            av_rule,
            audit_policy_ids,
        } => {
            if let Some(c) = cursor {
                let partial = out.contract_value_inline.get_or_insert_with(|| {
                    ContractValueChunkPartial::new(
                        scratch.obs.scenario_id,
                        &scratch.obs.block_id,
                        scratch.obs.month,
                    )
                });
                if let Err(err) = partial.push_observation(&scratch.obs, &mut c.state, av_rule)
                    && out.contract_value_inline_error.is_none()
                {
                    out.contract_value_inline_error = Some(err);
                }
            }
            out.contract_value_evaluated_count += 1;
            if !audit_policy_ids.is_empty()
                && audit_policy_ids.contains(scratch.obs.policy_id.as_str())
            {
                out.contract_value_observations.push(scratch.obs.clone());
            }
        }
        ContractValueCaptureMode::Tainted => {}
    }
    scratch.recycle();
}

#[derive(Clone, Copy)]
pub(super) struct ReserveCohortFlags {
    pub fixed: bool,
    pub iswl: bool,
    pub par_wl: bool,
}

/// Asset-independent Phase-2 liability stepping inputs (`REQ-201`, `REQ-202`).
pub struct LiabilityStepRequest<'a, 'b> {
    pub month: u32,
    pub projection_start_date: NaiveDate,
    pub econ: &'b MonthlyEconomicData,
    pub credited_rates: BTreeMap<String, f64>,
    pub new_money: Option<NewMoneyCrediting>,
    pub assumptions_by_product: &'b HashMap<String, FlexibleAssumptions<'a>>,
}

/// Phase-2 liability stepping output returned by [`AlmOrchestrator::step_block_liabilities_only`]
/// and consumed by Phases 3–4 during full ALM runs (`REQ-201`, `REQ-202`).
#[derive(Debug)]
pub struct Phase2LiabilitiesOutcome {
    pub products_here: Vec<String>,
    pub month_periods: Vec<(usize, MonthlyPeriod)>,
    pub monthly_reinsurance: Option<Box<actuarial_math::reinsurance::MonthlyBlockReinsurance>>,
    pub parallel_policies: bool,
    pub inforce_after: usize,
    pub total_policy_loans: f64,
    pub total_account_value: f64,
    pub total_side_fund: f64,
    pub total_side_fund_owed: f64,
    pub fractional_inforce: f64,
    pub population_observations: Vec<PolicyMonthPopulationObservation>,
    pub population_inline: Option<PopulationChunkPartial>,
    pub population_evaluated_count: u64,
    pub contract_value_observations: Vec<PolicyMonthContractValueObservation>,
    pub contract_value_inline: Option<ContractValueChunkPartial>,
    pub contract_value_evaluated_count: u64,
    pub reinsurance_observations: Vec<PolicyMonthReinsuranceObservation>,
    pub reinsurance_roster: Vec<actuarial_math::common::ReinsuranceCoveredObservation>,
}

pub(super) struct PolicyStepBatchCtx<'a, 'b> {
    pub scenario_id: usize,
    pub scenario: &'b ScenarioRunState,
    pub product_idx_map: &'b HashMap<&'b str, usize>,
    pub credited_rate_monthly: &'b BTreeMap<String, f64>,
    pub par_wl_inputs: &'b BTreeMap<String, ParWlInputs>,
    pub patched_ul_assumptions: &'b HashMap<(&'b str, usize), FlexibleAssumptions<'a>>,
    pub iswl_guaranteed_rate_monthly: &'b HashMap<&'b str, f64>,
    pub cohort_flags: ReserveCohortFlags,
    pub assumptions_by_product: &'b HashMap<String, FlexibleAssumptions<'a>>,
    pub current_mvr: Option<f64>,
    pub reinsurance_ctx: Option<&'b reinsurance::BlockReinsuranceStepContext<'b>>,
    pub block_id: &'b str,
    pub month: u32,
    pub pop_mode: PopulationCaptureMode<'b>,
    pub cv_mode: ContractValueCaptureMode<'b>,
}

struct StepChunkOutput {
    periods: Vec<(usize, MonthlyPeriod)>,
    diagnostics: Vec<Diagnostic>,
    audit_entries: Vec<(String, MonthlyPeriod)>,
    ceded: Vec<(usize, actuarial_math::reinsurance::CededMonthFlows)>,
    population_observations: Vec<PolicyMonthPopulationObservation>,
    population_inline: Option<PopulationChunkPartial>,
    population_evaluated_count: u64,
    population_inline_error: Option<String>,
    contract_value_observations: Vec<PolicyMonthContractValueObservation>,
    contract_value_inline: Option<ContractValueChunkPartial>,
    contract_value_evaluated_count: u64,
    contract_value_inline_error: Option<String>,
    reinsurance_observations: Vec<PolicyMonthReinsuranceObservation>,
    reinsurance_roster: Vec<actuarial_math::common::ReinsuranceCoveredObservation>,
    /// Product keys that stepped past a lapse table's last tabulated year:
    /// `product_key -> (issue_age, first_held_policy_year)` (lock-free per chunk; `#746`).
    held_flat_lapse: HashMap<String, (u32, u32)>,
    /// Global policy indices with `nlg_ever_failed == true` in this block-month (`#781`, `#796`).
    nlg_failed_policy_ids: Vec<usize>,
    /// Global policy indices with `tax_7702_qualifies == false` in this block-month (`#781`, `#796`).
    tax7702_failed_policy_ids: Vec<usize>,
    /// Chunk-local accumulated assurance capture nanoseconds (`#796`).
    capture_nanos: u64,
    /// Chunk-local accumulated liability step nanoseconds (`#796`).
    liability_nanos: u64,
    #[cfg(test)]
    scratch_id: u64,
    #[cfg(test)]
    collector_id: u64,
}

pub(super) struct MergedStepChunks {
    pub periods: Vec<(usize, MonthlyPeriod)>,
    pub monthly_reinsurance: Option<Box<actuarial_math::reinsurance::MonthlyBlockReinsurance>>,
    pub population_observations: Vec<PolicyMonthPopulationObservation>,
    pub population_inline: Option<PopulationChunkPartial>,
    pub population_evaluated_count: u64,
    pub contract_value_observations: Vec<PolicyMonthContractValueObservation>,
    pub contract_value_inline: Option<ContractValueChunkPartial>,
    pub contract_value_evaluated_count: u64,
    pub reinsurance_observations: Vec<PolicyMonthReinsuranceObservation>,
    pub reinsurance_roster: Vec<actuarial_math::common::ReinsuranceCoveredObservation>,
}

impl AlmOrchestrator {
    /// Step a block's liabilities forward for one projection month without requiring
    /// an [`super::AssetModel`] or [`super::CreditedRateStrategy`] map (`REQ-202`).
    #[expect(clippy::too_many_arguments)]
    pub fn step_block_liabilities_only<'a>(
        &self,
        block: &mut BlockState,
        month: u32,
        projection_start_date: NaiveDate,
        econ: &MonthlyEconomicData,
        credited_rates: BTreeMap<String, f64>,
        new_money: Option<NewMoneyCrediting>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        collector: &DiagnosticCollector,
    ) -> Phase2LiabilitiesOutcome {
        let mut products_set = BTreeSet::new();
        let mut inforce_count = 0usize;
        for e in &block.policies {
            products_set.insert(e.product_id.as_str());
            if e.state.is_inforce() {
                inforce_count += 1;
            }
        }
        let products_here: Vec<String> = products_set.into_iter().map(str::to_string).collect();
        let block_id = block.block_id.clone();
        let req = LiabilityStepRequest {
            month,
            projection_start_date,
            econ,
            credited_rates,
            new_money,
            assumptions_by_product,
        };
        block.credited_rates = req.credited_rates.clone();
        self.execute_phase2(
            block,
            &req,
            products_here,
            inforce_count,
            &block_id,
            collector,
            &self.event_dispatcher,
            false,
        )
    }

    /// Phase 2 entry point inside the full 6-phase ALM outer loop.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn phase2_step_liabilities<'a>(
        &self,
        block: &mut BlockState,
        month: u32,
        config: &AlmRunConfig,
        econ: &MonthlyEconomicData,
        p1: &Phase1CreditingOutcome,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        block_id: &str,
        collector: &DiagnosticCollector,
        dispatcher: &AlmEventDispatcher,
    ) -> Phase2LiabilitiesOutcome {
        let new_money = self.new_money_configs.get(&block.block_id).map(|nm| {
            let ctx = CreditedRateContext {
                month,
                prior_month_portfolio: &block.asset_portfolio,
                prior_month_earned_rate: block
                    .earned_rate_history
                    .last()
                    .copied()
                    .unwrap_or_else(|| self.seed_rate_for(&block.block_id, config)),
                economic_data: econ,
                earned_rate_history: &block.earned_rate_history,
                credited_rate_history: &block.credited_rate_history,
            };
            NewMoneyCrediting {
                rate_annual: nm.strategy.credited_rate(&ctx),
                guarantee_months: nm.guarantee_months,
            }
        });
        let req = LiabilityStepRequest {
            month,
            projection_start_date: config.projection_start_date,
            econ,
            credited_rates: block.credited_rates.clone(),
            new_money,
            assumptions_by_product,
        };
        self.execute_phase2(
            block,
            &req,
            p1.products_here.clone(),
            p1.inforce_count,
            block_id,
            collector,
            dispatcher,
            true,
        )
    }

    fn take_validated_population_cursors(
        state: &ScenarioRunState,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        policies: &[PolicyStateEntry],
        collector: &DiagnosticCollector,
    ) -> Option<PopulationCursorSet> {
        if state.is_tainted(Ev::InlinePopulation) {
            return None;
        }
        let existing = match state.lock_evidence(&state.inline_population, Ev::InlinePopulation) {
            Ok(mut g) => g.get_mut(block_id).and_then(|b| b.cursors.take()),
            Err(err) => {
                state.taint(Ev::InlinePopulation);
                state.record_evidence_poison(
                    collector,
                    &err,
                    Ev::InlinePopulation,
                    block_id,
                    month,
                );
                return None;
            }
        };
        let res = match existing {
            Some(c) => c.validate(scenario_id, block_id, policies).map(|()| c),
            None => PopulationCursorSet::init(scenario_id, block_id, policies),
        };
        match res {
            Ok(c) => Some(c),
            Err(err) => {
                state.taint(Ev::InlinePopulation);
                if let Ok(mut slot) = state.inline_population_error.lock()
                    && slot.is_none()
                {
                    *slot = Some(err.to_string());
                }
                None
            }
        }
    }

    fn return_population_cursors(
        state: &ScenarioRunState,
        block_id: &str,
        month: u32,
        cursors: PopulationCursorSet,
        collector: &DiagnosticCollector,
    ) {
        if state.is_tainted(Ev::InlinePopulation) {
            return;
        }
        match state.lock_evidence(&state.inline_population, Ev::InlinePopulation) {
            Ok(mut g) => {
                g.entry(block_id.to_string()).or_default().cursors = Some(cursors);
            }
            Err(err) => {
                state.taint(Ev::InlinePopulation);
                state.record_evidence_poison(
                    collector,
                    &err,
                    Ev::InlinePopulation,
                    block_id,
                    month,
                );
            }
        }
    }

    fn take_validated_contract_value_cursors(
        state: &ScenarioRunState,
        scenario_id: usize,
        block_id: &str,
        month: u32,
        policies: &[PolicyStateEntry],
        collector: &DiagnosticCollector,
    ) -> Option<ContractValueCursorSet> {
        if state.is_tainted(Ev::InlineContractValue) {
            return None;
        }
        let existing =
            match state.lock_evidence(&state.inline_contract_value, Ev::InlineContractValue) {
                Ok(mut g) => g.get_mut(block_id).and_then(|b| b.cursors.take()),
                Err(err) => {
                    state.taint(Ev::InlineContractValue);
                    state.record_evidence_poison(
                        collector,
                        &err,
                        Ev::InlineContractValue,
                        block_id,
                        month,
                    );
                    return None;
                }
            };
        let res = match existing {
            Some(c) => c.validate(scenario_id, block_id, policies).map(|()| c),
            None => ContractValueCursorSet::init(scenario_id, block_id, policies),
        };
        match res {
            Ok(c) => Some(c),
            Err(err) => {
                state.taint(Ev::InlineContractValue);
                if let Ok(mut slot) = state.inline_contract_value_error.lock()
                    && slot.is_none()
                {
                    *slot = Some(err.to_string());
                }
                None
            }
        }
    }

    fn return_contract_value_cursors(
        state: &ScenarioRunState,
        block_id: &str,
        month: u32,
        cursors: ContractValueCursorSet,
        collector: &DiagnosticCollector,
    ) {
        if state.is_tainted(Ev::InlineContractValue) {
            return;
        }
        match state.lock_evidence(&state.inline_contract_value, Ev::InlineContractValue) {
            Ok(mut g) => {
                g.entry(block_id.to_string()).or_default().cursors = Some(cursors);
            }
            Err(err) => {
                state.taint(Ev::InlineContractValue);
                state.record_evidence_poison(
                    collector,
                    &err,
                    Ev::InlineContractValue,
                    block_id,
                    month,
                );
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn execute_phase2<'a>(
        &self,
        block: &mut BlockState,
        req: &LiabilityStepRequest<'a, '_>,
        products_here: Vec<String>,
        inforce_count: usize,
        block_id: &str,
        collector: &DiagnosticCollector,
        dispatcher: &AlmEventDispatcher,
        allow_inline_population: bool,
    ) -> Phase2LiabilitiesOutcome {
        let scenario = self.scenario_state();
        let product_idx_map: HashMap<&str, usize> = products_here
            .iter()
            .enumerate()
            .map(|(idx, id)| (id.as_str(), idx))
            .collect();
        let par_wl_inputs = block.par_wl_inputs();
        let credited_rate_monthly: BTreeMap<String, f64> = block
            .credited_rates
            .iter()
            .map(|(p, r)| {
                (
                    p.clone(),
                    actuarial_math::common::det_math::compound_monthly_rate(*r),
                )
            })
            .collect();

        let mut patched_ul_assumptions: HashMap<(&str, usize), FlexibleAssumptions<'a>> =
            HashMap::new();
        let mut iswl_guaranteed_rate_monthly: HashMap<&str, f64> = HashMap::new();
        let mut prev_product_pair: Option<(&str, &str)> = None;
        for e in &block.policies {
            if !e.state.is_inforce() {
                continue;
            }
            let pair = (e.product_key.as_str(), e.product_id.as_str());
            if prev_product_pair == Some(pair) {
                continue;
            }
            prev_product_pair = Some(pair);
            let Some((key_str, prod)) = self.products.get_key_value(&e.product_key) else {
                continue;
            };
            match &**prod {
                BlockProduct::UniversalLife(_) => {
                    if let Some(&pidx) = product_idx_map.get(e.product_id.as_str())
                        && let Some(base) = req.assumptions_by_product.get(key_str)
                    {
                        patched_ul_assumptions
                            .entry((key_str.as_str(), pidx))
                            .or_insert_with(|| {
                                let mut a = base.clone();
                                if let Some(&rate) = credited_rate_monthly.get(&products_here[pidx])
                                {
                                    a.credited_rate_monthly = rate;
                                }
                                a.alm_month = req.month;
                                a.new_money = req.new_money;
                                a
                            });
                    }
                }
                BlockProduct::Iswl(iswl) => {
                    iswl_guaranteed_rate_monthly
                        .entry(key_str.as_str())
                        .or_insert_with(|| iswl.template.guaranteed_rate_monthly());
                }
                BlockProduct::Fixed(_)
                | BlockProduct::DeferredAnnuity(_)
                | BlockProduct::ParWl(_) => {}
            }
        }
        let cohort_flags = ReserveCohortFlags {
            fixed: schedules_have_cohort_keys(&self.fixed_reserves),
            iswl: schedules_have_cohort_keys(&self.iswl_reserves),
            par_wl: schedules_have_cohort_keys(&self.par_wl_reserves),
        };
        let parallel_policies = inforce_count >= self.parallel_config.policy_parallel_threshold;
        let r = req.econ.risk_free_rate + req.econ.credit_spread;
        let current_mvr = (r.is_finite() && r > -1.0).then_some(r);
        let reinsurance_ctx = self.active_reinsurance().and_then(|cfg| {
            let proj_date =
                actuarial_math::product::add_months_to_date(req.projection_start_date, req.month);
            reinsurance::BlockReinsuranceStepContext::for_block(
                cfg,
                &products_here,
                proj_date,
                cohort_flags.fixed,
            )
        });
        let scenario_id = self.current_outer_scenario_index() as usize;
        let inline_rule_res = if allow_inline_population
            && self.reconciliation_mode == ReconciliationMode::InlineInvariants
        {
            Some(
                self.numerical_policy
                    .metric(INFORCE_EXPOSURE_METRIC_ID)
                    .and_then(|m| {
                        m.deterministic.as_ref().ok_or_else(|| {
                            format!(
                                "metric '{INFORCE_EXPOSURE_METRIC_ID}' must declare deterministic rule"
                            )
                        })
                    }),
            )
        } else {
            None
        };
        let mut pop_cursors = None;
        let pop_mode = match inline_rule_res {
            None => PopulationCaptureMode::FullAudit,
            Some(Ok(inforce_rule)) => {
                pop_cursors = Self::take_validated_population_cursors(
                    &scenario,
                    scenario_id,
                    block_id,
                    req.month,
                    &block.policies,
                    collector,
                );
                if pop_cursors.is_some() {
                    PopulationCaptureMode::Inline {
                        inforce_rule,
                        audit_policy_ids: &self.audit_policy_ids,
                    }
                } else {
                    PopulationCaptureMode::Tainted
                }
            }
            Some(Err(err)) => {
                scenario.taint(Ev::InlinePopulation);
                if let Ok(mut slot) = scenario.inline_population_error.lock()
                    && slot.is_none()
                {
                    *slot = Some(err);
                }
                PopulationCaptureMode::Tainted
            }
        };
        let cv_rule_res = if allow_inline_population
            && self.reconciliation_mode == ReconciliationMode::InlineInvariants
        {
            Some(
                self.numerical_policy
                    .metric(ACCOUNT_VALUE_METRIC_ID)
                    .and_then(|m| {
                        m.deterministic.as_ref().ok_or_else(|| {
                            format!(
                                "NumericalPolicy metric `{ACCOUNT_VALUE_METRIC_ID}` missing deterministic rule"
                            )
                        })
                    }),
            )
        } else {
            None
        };
        let mut cv_cursors = None;
        let cv_mode = match cv_rule_res {
            None => ContractValueCaptureMode::FullAudit,
            Some(Ok(av_rule)) => {
                cv_cursors = Self::take_validated_contract_value_cursors(
                    &scenario,
                    scenario_id,
                    block_id,
                    req.month,
                    &block.policies,
                    collector,
                );
                if cv_cursors.is_some() {
                    ContractValueCaptureMode::Inline {
                        av_rule,
                        audit_policy_ids: &self.audit_policy_ids,
                    }
                } else {
                    ContractValueCaptureMode::Tainted
                }
            }
            Some(Err(err)) => {
                scenario.taint(Ev::InlineContractValue);
                if let Ok(mut slot) = scenario.inline_contract_value_error.lock()
                    && slot.is_none()
                {
                    *slot = Some(err);
                }
                ContractValueCaptureMode::Tainted
            }
        };
        let ctx = PolicyStepBatchCtx {
            scenario_id,
            scenario: &scenario,
            product_idx_map: &product_idx_map,
            credited_rate_monthly: &credited_rate_monthly,
            par_wl_inputs: &par_wl_inputs,
            patched_ul_assumptions: &patched_ul_assumptions,
            iswl_guaranteed_rate_monthly: &iswl_guaranteed_rate_monthly,
            cohort_flags,
            assumptions_by_product: req.assumptions_by_product,
            current_mvr,
            reinsurance_ctx: reinsurance_ctx.as_ref(),
            block_id,
            month: req.month,
            pop_mode,
            cv_mode,
        };
        let cursor_slice = pop_cursors.as_mut().map(PopulationCursorSet::entries_mut);
        let cv_cursor_slice = cv_cursors.as_mut().map(ContractValueCursorSet::entries_mut);
        let MergedStepChunks {
            periods: month_periods,
            monthly_reinsurance,
            population_observations,
            population_inline,
            population_evaluated_count,
            contract_value_observations,
            contract_value_inline,
            contract_value_evaluated_count,
            reinsurance_observations,
            reinsurance_roster,
        } = if parallel_policies {
            self.step_policies_parallel(
                &mut block.policies,
                cursor_slice,
                cv_cursor_slice,
                &ctx,
                collector,
            )
        } else {
            self.step_policies_sequential(
                &mut block.policies,
                cursor_slice,
                cv_cursor_slice,
                &ctx,
                collector,
            )
        };
        if let Some(cursors) = pop_cursors {
            Self::return_population_cursors(&scenario, block_id, req.month, cursors, collector);
        }
        if let Some(cursors) = cv_cursors {
            Self::return_contract_value_cursors(&scenario, block_id, req.month, cursors, collector);
        }

        block.add_dividend_expenses(
            month_periods
                .iter()
                .map(|(idx, period)| (products_here[*idx].as_str(), period)),
        );

        let policies_stepped = month_periods.len();
        let (
            mut inforce_after,
            mut total_policy_loans,
            mut total_account_value,
            mut total_side_fund,
            mut total_side_fund_owed,
            mut fractional_inforce,
        ) = (0usize, 0.0, 0.0, 0.0, 0.0, 0.0);
        for e in &block.policies {
            if !e.state.is_inforce() {
                continue;
            }
            inforce_after += 1;
            let inf = e.state.inforce;
            fractional_inforce += inf;
            let whole_life = e.policy_loan().map_or(0.0, |l| l.loan.balance());
            total_policy_loans += (e.state.loan_owed() + whole_life) * inf;
            total_account_value += e.credited_fund() * inf;
            let sf = e.side_fund_in_force();
            total_side_fund += sf;
            total_side_fund_owed += (-sf).max(0.0);
        }

        dispatcher.emit(&AlmEvent::LiabilitiesStepped {
            block_id: block_id.to_string(),
            month: req.month,
            policies_stepped,
            inforce_count: inforce_after,
        });
        block.asset_portfolio.policy_loans = total_policy_loans;

        Phase2LiabilitiesOutcome {
            products_here,
            month_periods,
            monthly_reinsurance,
            parallel_policies,
            inforce_after,
            total_policy_loans,
            total_account_value,
            total_side_fund,
            total_side_fund_owed,
            fractional_inforce,
            population_observations,
            population_inline,
            population_evaluated_count,
            contract_value_observations,
            contract_value_inline,
            contract_value_evaluated_count,
            reinsurance_observations,
            reinsurance_roster,
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn step_inforce_entry<'a>(
        &self,
        global_idx: usize,
        entry: &mut PolicyStateEntry,
        cursor: Option<&mut PopulationCursorEntry>,
        cv_cursor: Option<&mut ContractValueCursorEntry>,
        cv_scratch: &mut CvScratch,
        ctx: &PolicyStepBatchCtx<'a, '_>,
        collector: &DiagnosticCollector,
        out: &mut StepChunkOutput,
    ) {
        if !entry.state.is_inforce() {
            return;
        }
        let product_idx = ctx.product_idx_map[entry.product_id.as_str()];
        let product = self.products.get(&entry.product_key).map(|arc| &**arc);
        let base_assumptions = ctx.assumptions_by_product.get(&entry.product_key);
        let pre_iswl_gcv = if matches!(product, Some(BlockProduct::Iswl(_))) {
            super::block_product::fixed_reserve_for_checked(
                &self.iswl_reserves,
                entry,
                ctx.cohort_flags.iswl,
            )
            .map(|s| super::block_product::iswl_guaranteed_cash_value(s, entry))
            // allow-silent-default: BOM GCV is 0.0 when no ISWL reserve schedule is loaded; step_one_policy handles missing schedules loudly
            .unwrap_or(0.0)
        } else {
            0.0
        };
        let capture_started = std::time::Instant::now();
        let pre_cv = PreStepContractSnapshot::capture(entry, pre_iswl_gcv);
        out.capture_nanos = out
            .capture_nanos
            .saturating_add(super::run_state::elapsed_nanos(capture_started));
        let (bom_av, bom_inforce, bom_month, bom_loan, bom_age_m) = (
            entry.state.account_value,
            entry.state.inforce,
            entry.state.policy_month,
            entry.state.loan_owed(),
            entry.state.attained_age_months,
        );
        if lapse_before_cycle(&mut entry.state) {
            let (held, dep) = departure_period_from(bom_av, bom_inforce, bom_month, bom_loan);
            collector.alm_policy_departed(
                ctx.block_id,
                &entry.policy_id,
                ctx.month,
                "negative account value",
                held,
            );
            let capture_started = std::time::Instant::now();
            let pop_view = observation_view_for_departure(
                ctx,
                entry,
                bom_inforce,
                bom_month,
                OtherExitKind::LapseBeforeCycle,
                &dep,
            );
            record_population_obs(pop_view, cursor, ctx.pop_mode, out);
            if !matches!(ctx.cv_mode, ContractValueCaptureMode::Tainted) {
                cv_fill_departure(
                    cv_scratch,
                    ctx.scenario_id,
                    ctx.block_id,
                    ctx.month,
                    entry,
                    &pre_cv,
                    product,
                    &dep,
                );
                record_contract_value_obs(cv_scratch, cv_cursor, ctx.cv_mode, out);
            }
            out.capture_nanos = out
                .capture_nanos
                .saturating_add(super::run_state::elapsed_nanos(capture_started));
            out.periods.push((product_idx, dep));
            return;
        }
        let liability_started = std::time::Instant::now();
        let stepped = self.step_one_policy(
            entry,
            product,
            base_assumptions,
            product_idx,
            ctx.credited_rate_monthly,
            ctx.par_wl_inputs,
            ctx.patched_ul_assumptions,
            ctx.iswl_guaranteed_rate_monthly,
            ctx.cohort_flags,
            ctx.current_mvr,
            ctx.month,
            &mut out.audit_entries,
        );
        out.liability_nanos = out
            .liability_nanos
            .saturating_add(super::run_state::elapsed_nanos(liability_started));
        match stepped {
            Ok(period) => {
                let policy_year = bom_month.saturating_sub(1) / 12 + 1;
                if base_assumptions
                    .and_then(|a| a.lapse)
                    .is_some_and(|l| l.holds_flat_at(policy_year))
                {
                    let issue_age = bom_age_m.saturating_sub(bom_month.saturating_sub(1)) / 12;
                    out.held_flat_lapse
                        .entry(entry.product_key.clone())
                        .and_modify(|(_, existing_yr)| {
                            *existing_yr = (*existing_yr).min(policy_year);
                        })
                        .or_insert((issue_age, policy_year));
                }
                if entry.state.nlg_ever_failed {
                    out.nlg_failed_policy_ids.push(global_idx);
                }
                if !period.tax_7702_qualifies {
                    out.tax7702_failed_policy_ids.push(global_idx);
                }
                if let (Some(rctx), Some(_)) = (ctx.reinsurance_ctx, product)
                    && let Some(treaty_idx) = rctx.treaty_for_product_idx[product_idx]
                {
                    out.reinsurance_roster.push(
                        actuarial_math::common::ReinsuranceCoveredObservation {
                            scenario_id: ctx.scenario_id,
                            block_id: ctx.block_id.to_string(),
                            month: ctx.month,
                            policy_id: entry.policy_id.clone(),
                            treaty_id: rctx.matched_treaties[treaty_idx].id().to_string(),
                        },
                    );
                }
                if let Some((idx, cf, robs)) = self.eval_policy_reinsurance(
                    ctx.scenario_id,
                    ctx.reinsurance_ctx,
                    product_idx,
                    entry,
                    product,
                    bom_av,
                    bom_month,
                    bom_age_m,
                    &period,
                    ctx.block_id,
                    ctx.month,
                    collector,
                ) {
                    out.ceded.push((idx, cf));
                    out.reinsurance_observations.push(robs);
                }
                let capture_started = std::time::Instant::now();
                let pop_view = observation_view_for_stepped_policy(SteppedPolicyObsCtx {
                    scenario_id: ctx.scenario_id,
                    block_id: ctx.block_id,
                    month: ctx.month,
                    entry,
                    bom_inforce,
                    bom_policy_month: bom_month,
                    product,
                    period: &period,
                });
                record_population_obs(pop_view, cursor, ctx.pop_mode, out);
                if !matches!(ctx.cv_mode, ContractValueCaptureMode::Tainted) {
                    cv_fill_stepped_policy(
                        cv_scratch,
                        ctx.scenario_id,
                        ctx.block_id,
                        ctx.month,
                        entry,
                        &pre_cv,
                        product,
                        &period,
                    );
                    record_contract_value_obs(cv_scratch, cv_cursor, ctx.cv_mode, out);
                }
                out.capture_nanos = out
                    .capture_nanos
                    .saturating_add(super::run_state::elapsed_nanos(capture_started));
                out.periods.push((product_idx, period));
            }
            Err(reason) => {
                let (held, dep) = departure_period_from(bom_av, bom_inforce, bom_month, bom_loan);
                collector.alm_policy_step_failed(
                    ctx.block_id,
                    &entry.policy_id,
                    &entry.product_key,
                    ctx.month,
                    &reason,
                );
                collector.alm_policy_departed(
                    ctx.block_id,
                    &entry.policy_id,
                    ctx.month,
                    "step failed",
                    held,
                );
                entry.state.inforce = 0.0;
                let capture_started = std::time::Instant::now();
                let pop_view = observation_view_for_departure(
                    ctx,
                    entry,
                    bom_inforce,
                    bom_month,
                    OtherExitKind::StepError,
                    &dep,
                );
                record_population_obs(pop_view, cursor, ctx.pop_mode, out);
                if !matches!(ctx.cv_mode, ContractValueCaptureMode::Tainted) {
                    cv_fill_departure(
                        cv_scratch,
                        ctx.scenario_id,
                        ctx.block_id,
                        ctx.month,
                        entry,
                        &pre_cv,
                        product,
                        &dep,
                    );
                    record_contract_value_obs(cv_scratch, cv_cursor, ctx.cv_mode, out);
                }
                out.capture_nanos = out
                    .capture_nanos
                    .saturating_add(super::run_state::elapsed_nanos(capture_started));
                out.periods.push((product_idx, dep));
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn step_policy_slice<'a>(
        &self,
        base: usize,
        slice: &mut [PolicyStateEntry],
        cursors: Option<&mut [PopulationCursorEntry]>,
        cv_cursors: Option<&mut [ContractValueCursorEntry]>,
        ctx: &PolicyStepBatchCtx<'a, '_>,
        cv_scratch: &mut CvScratch,
        coll: &DiagnosticCollector,
        drain_diagnostics: bool,
    ) -> StepChunkOutput {
        let pop_cap = if matches!(ctx.pop_mode, PopulationCaptureMode::FullAudit) {
            slice.len()
        } else {
            0
        };
        let cv_cap = if matches!(ctx.cv_mode, ContractValueCaptureMode::FullAudit) {
            slice.len()
        } else {
            0
        };
        let mut out = StepChunkOutput {
            periods: Vec::with_capacity(slice.len()),
            diagnostics: Vec::new(),
            audit_entries: Vec::new(),
            ceded: Vec::new(),
            population_observations: Vec::with_capacity(pop_cap),
            population_inline: matches!(ctx.pop_mode, PopulationCaptureMode::Inline { .. })
                .then(PopulationChunkPartial::new),
            population_evaluated_count: 0,
            population_inline_error: None,
            contract_value_observations: Vec::with_capacity(cv_cap),
            contract_value_inline: matches!(ctx.cv_mode, ContractValueCaptureMode::Inline { .. })
                .then(|| ContractValueChunkPartial::new(ctx.scenario_id, ctx.block_id, ctx.month)),
            contract_value_evaluated_count: 0,
            contract_value_inline_error: None,
            reinsurance_observations: Vec::new(),
            reinsurance_roster: Vec::new(),
            held_flat_lapse: HashMap::new(),
            nlg_failed_policy_ids: Vec::new(),
            tax7702_failed_policy_ids: Vec::new(),
            capture_nanos: 0,
            liability_nanos: 0,
            #[cfg(test)]
            scratch_id: cv_scratch.instance_id(),
            #[cfg(test)]
            collector_id: coll.instance_id(),
        };
        match (cursors, cv_cursors) {
            (Some(cs), Some(cvs)) => {
                for (local_idx, ((entry, cur), cvc)) in slice
                    .iter_mut()
                    .zip(cs.iter_mut())
                    .zip(cvs.iter_mut())
                    .enumerate()
                {
                    self.step_inforce_entry(
                        base + local_idx,
                        entry,
                        Some(cur),
                        Some(cvc),
                        cv_scratch,
                        ctx,
                        coll,
                        &mut out,
                    );
                }
            }
            (Some(cs), None) => {
                for (local_idx, (entry, cur)) in slice.iter_mut().zip(cs.iter_mut()).enumerate() {
                    self.step_inforce_entry(
                        base + local_idx,
                        entry,
                        Some(cur),
                        None,
                        cv_scratch,
                        ctx,
                        coll,
                        &mut out,
                    );
                }
            }
            (None, Some(cvs)) => {
                for (local_idx, (entry, cvc)) in slice.iter_mut().zip(cvs.iter_mut()).enumerate() {
                    self.step_inforce_entry(
                        base + local_idx,
                        entry,
                        None,
                        Some(cvc),
                        cv_scratch,
                        ctx,
                        coll,
                        &mut out,
                    );
                }
            }
            (None, None) => {
                for (local_idx, entry) in slice.iter_mut().enumerate() {
                    self.step_inforce_entry(
                        base + local_idx,
                        entry,
                        None,
                        None,
                        cv_scratch,
                        ctx,
                        coll,
                        &mut out,
                    );
                }
            }
        }
        if drain_diagnostics {
            out.diagnostics = coll.take_diagnostics();
        }
        out
    }

    fn merge_step_chunks(
        &self,
        chunks: Vec<StepChunkOutput>,
        policies: &[PolicyStateEntry],
        ctx: &PolicyStepBatchCtx<'_, '_>,
        collector: &DiagnosticCollector,
    ) -> MergedStepChunks {
        let mut per_treaty_flows = ctx.reinsurance_ctx.map_or_else(Vec::new, |rctx| {
            vec![
                actuarial_math::reinsurance::CededMonthFlows::default();
                rctx.matched_treaties.len()
            ]
        });
        let has_audit = chunks.iter().any(|c| !c.audit_entries.is_empty());
        let mut audit_guard = if has_audit {
            self.audit_periods.lock().ok()
        } else {
            None
        };
        let total: usize = chunks.iter().map(|c| c.periods.len()).sum();
        let total_obs: usize = chunks.iter().map(|c| c.population_observations.len()).sum();
        let total_cv: usize = chunks
            .iter()
            .map(|c| c.contract_value_observations.len())
            .sum();
        let total_re: usize = chunks
            .iter()
            .map(|c| c.reinsurance_observations.len())
            .sum();
        let total_re_roster: usize = chunks.iter().map(|c| c.reinsurance_roster.len()).sum();
        let mut out = Vec::new();
        let mut obs_out = Vec::new();
        let mut pop_inline: Option<PopulationChunkPartial> = None;
        let mut pop_eval_count = 0u64;
        let mut pop_inline_err: Option<String> = None;
        let mut cv_inline: Option<ContractValueChunkPartial> = None;
        let mut cv_eval_count = 0u64;
        let mut cv_inline_err: Option<String> = None;
        let mut cv_out = Vec::new();
        let mut re_out = Vec::new();
        let mut re_roster_out = Vec::new();
        let mut held_flat_lapse: HashMap<String, (u32, u32)> = HashMap::new();
        let mut nlg_failed_indices: Vec<usize> = Vec::new();
        let mut tax7702_failed_indices: Vec<usize> = Vec::new();
        let mut total_capture_nanos = 0u64;
        let mut total_liability_nanos = 0u64;
        for c in chunks {
            #[cfg(test)]
            {
                ctx.scenario
                    .phase2_seen_scratch_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(c.scratch_id);
                ctx.scenario
                    .phase2_seen_collector_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(c.collector_id);
            }
            total_capture_nanos = total_capture_nanos.saturating_add(c.capture_nanos);
            total_liability_nanos = total_liability_nanos.saturating_add(c.liability_nanos);
            if out.is_empty() && c.periods.len() == total {
                out = c.periods;
            } else {
                if out.is_empty() {
                    out.reserve_exact(total);
                }
                out.extend(c.periods);
            }
            let capture_started = std::time::Instant::now();
            pop_eval_count += c.population_evaluated_count;
            if pop_inline_err.is_none() {
                pop_inline_err = c.population_inline_error;
            }
            if let Some(p) = c.population_inline {
                match &mut pop_inline {
                    Some(acc) => acc.merge(p),
                    None => pop_inline = Some(p),
                }
            }
            cv_eval_count += c.contract_value_evaluated_count;
            if cv_inline_err.is_none() {
                cv_inline_err = c.contract_value_inline_error;
            }
            if let Some(p) = c.contract_value_inline {
                match &mut cv_inline {
                    Some(acc) => acc.merge(p),
                    None => cv_inline = Some(p),
                }
            }
            if obs_out.is_empty() && c.population_observations.len() == total_obs {
                obs_out = c.population_observations;
            } else if !c.population_observations.is_empty() {
                if obs_out.is_empty() {
                    obs_out.reserve_exact(total_obs);
                }
                obs_out.extend(c.population_observations);
            }
            if cv_out.is_empty() && c.contract_value_observations.len() == total_cv {
                cv_out = c.contract_value_observations;
            } else if !c.contract_value_observations.is_empty() {
                if cv_out.is_empty() {
                    cv_out.reserve_exact(total_cv);
                }
                cv_out.extend(c.contract_value_observations);
            }
            if re_out.is_empty() && c.reinsurance_observations.len() == total_re {
                re_out = c.reinsurance_observations;
            } else if !c.reinsurance_observations.is_empty() {
                if re_out.is_empty() {
                    re_out.reserve_exact(total_re);
                }
                re_out.extend(c.reinsurance_observations);
            }
            if re_roster_out.is_empty() && c.reinsurance_roster.len() == total_re_roster {
                re_roster_out = c.reinsurance_roster;
            } else if !c.reinsurance_roster.is_empty() {
                if re_roster_out.is_empty() {
                    re_roster_out.reserve_exact(total_re_roster);
                }
                re_roster_out.extend(c.reinsurance_roster);
            }
            total_capture_nanos = total_capture_nanos
                .saturating_add(super::run_state::elapsed_nanos(capture_started));
            if !c.diagnostics.is_empty() {
                collector.record_batch(c.diagnostics);
            }
            for (idx, flows) in c.ceded {
                per_treaty_flows[idx].add_assign(flows);
            }
            if let Some(audit_map) = audit_guard.as_deref_mut() {
                for (pid, ap) in c.audit_entries {
                    audit_map.entry(pid).or_default().push(ap);
                }
            }
            for (pkey, (issue_age, policy_year)) in c.held_flat_lapse {
                held_flat_lapse
                    .entry(pkey)
                    .and_modify(|(_, existing_yr)| {
                        *existing_yr = (*existing_yr).min(policy_year);
                    })
                    .or_insert((issue_age, policy_year));
            }
            if !c.nlg_failed_policy_ids.is_empty() {
                nlg_failed_indices.extend(c.nlg_failed_policy_ids);
            }
            if !c.tax7702_failed_policy_ids.is_empty() {
                tax7702_failed_indices.extend(c.tax7702_failed_policy_ids);
            }
        }
        super::run_state::add_nanos(&ctx.scenario.assurance_capture_nanos, total_capture_nanos);
        super::run_state::add_nanos(&ctx.scenario.liability_step_nanos, total_liability_nanos);
        if !nlg_failed_indices.is_empty() || !tax7702_failed_indices.is_empty() {
            let nlg_ids: Vec<&str> = nlg_failed_indices
                .iter()
                .map(|&idx| policies[idx].policy_id.as_str())
                .collect();
            let tax7702_ids: Vec<&str> = tax7702_failed_indices
                .iter()
                .map(|&idx| policies[idx].policy_id.as_str())
                .collect();
            self.flush_policy_diagnostics_with_state(
                ctx.scenario,
                ctx.block_id,
                ctx.month,
                &nlg_ids,
                &tax7702_ids,
                collector,
            );
        }
        for (pkey, (issue_age, policy_year)) in held_flat_lapse {
            if let Some(lapse) = ctx.assumptions_by_product.get(&pkey).and_then(|a| a.lapse) {
                self.record_lapse_tail_carry_forward(
                    collector,
                    ctx.block_id,
                    ctx.month,
                    "outer",
                    lapse,
                    Some(issue_age),
                    policy_year,
                );
            }
        }
        let monthly_reinsurance = ctx
            .reinsurance_ctx
            .map(|rctx| reinsurance::finalize_block_month_reinsurance(rctx, per_treaty_flows));
        if let Some(err) = pop_inline_err {
            ctx.scenario.taint(Ev::InlinePopulation);
            if let Ok(mut slot) = ctx.scenario.inline_population_error.lock()
                && slot.is_none()
            {
                *slot = Some(err);
            }
            pop_inline = None;
        }
        if let Some(err) = cv_inline_err {
            ctx.scenario.taint(Ev::InlineContractValue);
            if let Ok(mut slot) = ctx.scenario.inline_contract_value_error.lock()
                && slot.is_none()
            {
                *slot = Some(err);
            }
            cv_inline = None;
        }
        MergedStepChunks {
            periods: out,
            monthly_reinsurance,
            population_observations: obs_out,
            population_inline: pop_inline,
            population_evaluated_count: pop_eval_count,
            contract_value_observations: cv_out,
            contract_value_inline: cv_inline,
            contract_value_evaluated_count: cv_eval_count,
            reinsurance_observations: re_out,
            reinsurance_roster: re_roster_out,
        }
    }

    pub(super) fn step_policies_sequential<'a>(
        &self,
        policies: &mut [PolicyStateEntry],
        cursors: Option<&mut [PopulationCursorEntry]>,
        cv_cursors: Option<&mut [ContractValueCursorEntry]>,
        ctx: &PolicyStepBatchCtx<'a, '_>,
        collector: &DiagnosticCollector,
    ) -> MergedStepChunks {
        let mut cv_scratch = CvScratch::new();
        let chunks: Vec<StepChunkOutput> = match (cursors, cv_cursors) {
            (Some(cs), Some(cvs)) => policies
                .chunks_mut(PHASE2_POLICY_CHUNK)
                .zip(cs.chunks_mut(PHASE2_POLICY_CHUNK))
                .zip(cvs.chunks_mut(PHASE2_POLICY_CHUNK))
                .enumerate()
                .map(|(chunk_idx, ((p, c), cv))| {
                    self.step_policy_slice(
                        chunk_idx * PHASE2_POLICY_CHUNK,
                        p,
                        Some(c),
                        Some(cv),
                        ctx,
                        &mut cv_scratch,
                        collector,
                        false,
                    )
                })
                .collect(),
            (Some(cs), None) => policies
                .chunks_mut(PHASE2_POLICY_CHUNK)
                .zip(cs.chunks_mut(PHASE2_POLICY_CHUNK))
                .enumerate()
                .map(|(chunk_idx, (p, c))| {
                    self.step_policy_slice(
                        chunk_idx * PHASE2_POLICY_CHUNK,
                        p,
                        Some(c),
                        None,
                        ctx,
                        &mut cv_scratch,
                        collector,
                        false,
                    )
                })
                .collect(),
            (None, Some(cvs)) => policies
                .chunks_mut(PHASE2_POLICY_CHUNK)
                .zip(cvs.chunks_mut(PHASE2_POLICY_CHUNK))
                .enumerate()
                .map(|(chunk_idx, (p, cv))| {
                    self.step_policy_slice(
                        chunk_idx * PHASE2_POLICY_CHUNK,
                        p,
                        None,
                        Some(cv),
                        ctx,
                        &mut cv_scratch,
                        collector,
                        false,
                    )
                })
                .collect(),
            (None, None) => policies
                .chunks_mut(PHASE2_POLICY_CHUNK)
                .enumerate()
                .map(|(chunk_idx, p)| {
                    self.step_policy_slice(
                        chunk_idx * PHASE2_POLICY_CHUNK,
                        p,
                        None,
                        None,
                        ctx,
                        &mut cv_scratch,
                        collector,
                        false,
                    )
                })
                .collect(),
        };
        self.merge_step_chunks(chunks, policies, ctx, collector)
    }

    #[cfg(test)]
    pub(super) fn flush_policy_diagnostics(
        &self,
        block_id: &str,
        month: u32,
        nlg: &[&str],
        tax7702: &[&str],
        collector: &DiagnosticCollector,
    ) {
        if nlg.is_empty() && tax7702.is_empty() {
            return;
        }
        let scenario = self.scenario_state();
        self.flush_policy_diagnostics_with_state(
            &scenario, block_id, month, nlg, tax7702, collector,
        );
    }

    pub(super) fn flush_policy_diagnostics_with_state(
        &self,
        scenario: &ScenarioRunState,
        block_id: &str,
        month: u32,
        nlg: &[&str],
        tax7702: &[&str],
        collector: &DiagnosticCollector,
    ) {
        if nlg.is_empty() && tax7702.is_empty() {
            return;
        }
        use crate::diagnostics::{DiagnosticCategory, Severity};
        let mut reported = scenario
            .reported_policy_diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (cat, ids) in [
            (DiagnosticCategory::NlgFailure, nlg),
            (DiagnosticCategory::Tax7702Violation, tax7702),
        ] {
            if ids.is_empty() {
                continue;
            }
            collector.record_monthly_diagnostic_count_strs(
                block_id,
                month,
                cat,
                Severity::Warning,
                ids.len() as u64,
                ids,
            );
            for &pid in ids {
                if reported.insert_if_new(cat, block_id, pid) {
                    if cat == DiagnosticCategory::NlgFailure {
                        collector.alm_nlg_failure(block_id, pid, month);
                    } else {
                        collector.alm_tax7702_violation(block_id, pid, month);
                    }
                }
            }
        }
    }

    pub(super) fn step_policies_parallel<'a>(
        &self,
        policies: &mut [PolicyStateEntry],
        cursors: Option<&mut [PopulationCursorEntry]>,
        cv_cursors: Option<&mut [ContractValueCursorEntry]>,
        ctx: &PolicyStepBatchCtx<'a, '_>,
        collector: &DiagnosticCollector,
    ) -> MergedStepChunks {
        let run_chunk = |base: usize,
                         chunk: &mut [PolicyStateEntry],
                         cchunk: Option<&mut [PopulationCursorEntry]>,
                         cvchunk: Option<&mut [ContractValueCursorEntry]>,
                         cv_scratch: &mut CvScratch,
                         local_coll: &DiagnosticCollector| {
            tracing::debug!(
                target: "rips::alm::parallel",
                kind = "policy",
                block_id = %ctx.block_id,
                month = ctx.month,
                chunk_len = chunk.len(),
                on_rayon_worker = rayon::current_thread_index().is_some(),
                "ALM parallel policy dispatch"
            );
            self.step_policy_slice(
                base, chunk, cchunk, cvchunk, ctx, cv_scratch, local_coll, true,
            )
        };
        let chunks: Vec<StepChunkOutput> = match (cursors, cv_cursors) {
            (Some(cs), Some(cvs)) => policies
                .par_chunks_mut(PHASE2_POLICY_CHUNK)
                .zip(cs.par_chunks_mut(PHASE2_POLICY_CHUNK))
                .zip(cvs.par_chunks_mut(PHASE2_POLICY_CHUNK))
                .enumerate()
                .map_init(
                    || (CvScratch::new(), DiagnosticCollector::new()),
                    |(scratch, local_coll), (chunk_idx, ((chunk, cchunk), cvchunk))| {
                        run_chunk(
                            chunk_idx * PHASE2_POLICY_CHUNK,
                            chunk,
                            Some(cchunk),
                            Some(cvchunk),
                            scratch,
                            local_coll,
                        )
                    },
                )
                .collect(),
            (Some(cs), None) => policies
                .par_chunks_mut(PHASE2_POLICY_CHUNK)
                .zip(cs.par_chunks_mut(PHASE2_POLICY_CHUNK))
                .enumerate()
                .map_init(
                    || (CvScratch::new(), DiagnosticCollector::new()),
                    |(scratch, local_coll), (chunk_idx, (chunk, cchunk))| {
                        run_chunk(
                            chunk_idx * PHASE2_POLICY_CHUNK,
                            chunk,
                            Some(cchunk),
                            None,
                            scratch,
                            local_coll,
                        )
                    },
                )
                .collect(),
            (None, Some(cvs)) => policies
                .par_chunks_mut(PHASE2_POLICY_CHUNK)
                .zip(cvs.par_chunks_mut(PHASE2_POLICY_CHUNK))
                .enumerate()
                .map_init(
                    || (CvScratch::new(), DiagnosticCollector::new()),
                    |(scratch, local_coll), (chunk_idx, (chunk, cvchunk))| {
                        run_chunk(
                            chunk_idx * PHASE2_POLICY_CHUNK,
                            chunk,
                            None,
                            Some(cvchunk),
                            scratch,
                            local_coll,
                        )
                    },
                )
                .collect(),
            (None, None) => policies
                .par_chunks_mut(PHASE2_POLICY_CHUNK)
                .enumerate()
                .map_init(
                    || (CvScratch::new(), DiagnosticCollector::new()),
                    |(scratch, local_coll), (chunk_idx, chunk)| {
                        run_chunk(
                            chunk_idx * PHASE2_POLICY_CHUNK,
                            chunk,
                            None,
                            None,
                            scratch,
                            local_coll,
                        )
                    },
                )
                .collect(),
        };
        self.merge_step_chunks(chunks, policies, ctx, collector)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use actuarial_math::annuity::{DeferredAnnuityTemplate, FixedAnnuityTemplate};
    use actuarial_math::decrement::lapse::{LapseBasis, LapseMetadata, LapseTable};
    use actuarial_math::fixed::FixedProductTemplate;
    use actuarial_math::policy_month::deferred_annuity::{CreditState, DeferredAnnuityState};
    use actuarial_math::reinsurance::ReinsuranceConfig;
    use chrono::NaiveDate;
    use flexible_engine::{
        FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct,
    };

    use crate::alm::tests::test_mortality;
    use crate::alm::types::{
        AssetPortfolio, BlockState, ContractState, MonthlyEconomicData, PolicyStateEntry,
    };
    use crate::alm::{
        AlmOrchestrator, AlmParallelConfig, BlockProduct, DeferredAnnuityBlockProduct,
        FixedBlockProduct,
    };
    use crate::diagnostics::DiagnosticCollector;

    #[test]
    fn step_block_liabilities_only_steps_multi_family_and_reinsurance_without_assets() {
        let mortality = test_mortality();
        let ul = UniversalLifeProduct::new("UL_TEST", 40, 100_000.0, 1_200.0);
        let fixed = FixedBlockProduct {
            product_code: "TERM_20".into(),
            issue_age: 40,
            template: FixedProductTemplate::Term {
                term_years: 20,
                premium_term: None,
                is_decreasing: false,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let da = DeferredAnnuityBlockProduct::new(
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
        let products = HashMap::from([
            ("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul))),
            ("term_k".into(), Arc::new(BlockProduct::Fixed(fixed))),
            ("myga_k".into(), Arc::new(BlockProduct::DeferredAnnuity(da))),
        ]);
        let reins: ReinsuranceConfig = toml::from_str(
            "[[treaties]]\ntreaty_type = \"yrt\"\ntreaty_id = \"yrt_term\"\nretention = 100000.0\n\
             min_age = 35\neffective_date = \"2026-01-01\"\n\
             yrt_rates = [0.001, 0.001, 0.001, 0.001, 0.001, 0.001, 0.001]\n\
             [[assignments]]\nproduct_codes = [\"TERM_20\"]\ntreaty_id = \"yrt_term\"\n",
        )
        .unwrap();
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let entry = |id: &str, pid: &str, pkey: &str, age, av, face, prem, mode, contract| {
            PolicyStateEntry {
                policy_id: id.into(),
                product_id: pid.into(),
                product_key: pkey.into(),
                issue_date: start,
                state: PolicyState::with_details(av, face, age),
                overrides: PolicyOverrides {
                    face_amount: face,
                    annual_premium: prem,
                    premium_mode: Some(mode),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract,
            }
        };
        let mk_block = || BlockState {
            block_id: "mixed".into(),
            policies: vec![
                entry(
                    "P_UL",
                    "UL_TEST",
                    "ul_k",
                    40,
                    150.0,
                    100_000.0,
                    1_800.0,
                    12,
                    ContractState::None,
                ),
                entry(
                    "P_TERM",
                    "TERM_20",
                    "term_k",
                    40,
                    0.0,
                    250_000.0,
                    600.0,
                    12,
                    ContractState::None,
                ),
                entry(
                    "P_MYGA",
                    "MYGA",
                    "myga_k",
                    55,
                    0.0,
                    0.0,
                    50_000.0,
                    1,
                    ContractState::DeferredAnnuity {
                        state: DeferredAnnuityState {
                            credit: CreditState::declared(0.04, 60, 0.02),
                            ..Default::default()
                        },
                    },
                ),
            ],
            asset_portfolio: AssetPortfolio::new(0.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };

        let lapse = LapseTable::new_simple(
            vec![0.02; 50],
            LapseMetadata::new(
                "L".into(),
                "T".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            50,
        )
        .unwrap();
        let base_a = FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse);
        let assumptions = HashMap::from([
            ("ul_k".into(), base_a.clone()),
            ("term_k".into(), base_a.clone()),
            ("myga_k".into(), base_a),
        ]);
        let econ = MonthlyEconomicData {
            month: 1,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.0),
        };
        let rates = BTreeMap::from([("UL_TEST".into(), 0.045), ("MYGA".into(), 0.04)]);

        let seq_orch = AlmOrchestrator::new(products.clone())
            .with_reinsurance(reins.clone())
            .unwrap();
        let mut par_orch = AlmOrchestrator::new(products)
            .with_reinsurance(reins)
            .unwrap();
        par_orch.parallel_config = AlmParallelConfig {
            block_parallel_threshold: 1,
            policy_parallel_threshold: 1,
        };

        let (mut seq_b, mut par_b) = (mk_block(), mk_block());
        let seq_out = seq_orch.step_block_liabilities_only(
            &mut seq_b,
            1,
            start,
            &econ,
            rates.clone(),
            None,
            &assumptions,
            &DiagnosticCollector::new(),
        );
        let par_out = par_orch.step_block_liabilities_only(
            &mut par_b,
            1,
            start,
            &econ,
            rates,
            None,
            &assumptions,
            &DiagnosticCollector::new(),
        );

        assert!(!seq_out.parallel_policies && par_out.parallel_policies);
        assert_eq!((seq_out.inforce_after, seq_out.month_periods.len()), (3, 3));
        assert!(seq_out.total_account_value > 50_000.0);
        assert_eq!(
            seq_out.total_account_value.to_bits(),
            par_out.total_account_value.to_bits()
        );
        assert_eq!(
            seq_out.fractional_inforce.to_bits(),
            par_out.fractional_inforce.to_bits()
        );
        let mr = seq_out.monthly_reinsurance.expect("YRT treaty evaluated");
        assert!(mr.by_treaty["yrt_term"].flows.yrt_premium > 0.0);
        assert_eq!(
            mr.net_ceded_cash_flow.to_bits(),
            par_out
                .monthly_reinsurance
                .unwrap()
                .net_ceded_cash_flow
                .to_bits()
        );
    }

    #[test]
    fn outer_march_emits_lapse_tail_carry_forward_once_for_aged_policy() {
        let mortality = test_mortality();
        let ul = UniversalLifeProduct::new("UL_AGED", 40, 100_000.0, 1_200.0);
        let products = HashMap::from([("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul)))]);
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut state = PolicyState::with_details(10_000.0, 100_000.0, 40);
        // Policy month 361 => policy year 31 (past the 30-year table).
        state.policy_month = 361;
        state.attained_age_months = 40 * 12 + 360;
        let mut block = BlockState {
            block_id: "BLK_AGED".into(),
            policies: vec![PolicyStateEntry {
                policy_id: "P_AGED".into(),
                product_id: "UL_AGED".into(),
                product_key: "ul_k".into(),
                issue_date: start,
                state,
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 1_200.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                contract: ContractState::None,
                vul_returns: None,
            }],
            asset_portfolio: AssetPortfolio::new(0.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };
        let lapse = LapseTable::new_simple(
            vec![0.02; 30],
            LapseMetadata::new(
                "outer_lapse_30yr".into(),
                "T".into(),
                "1.0".into(),
                LapseBasis::HealthyLife,
            ),
            1,
            30,
        )
        .unwrap();
        let assumptions = HashMap::from([(
            "ul_k".into(),
            FlexibleAssumptions::new(&mortality, 0.04).with_lapse(&lapse),
        )]);
        let econ = MonthlyEconomicData {
            month: 1,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.0),
        };
        let rates = BTreeMap::from([("UL_AGED".into(), 0.045)]);
        let orch = AlmOrchestrator::new(products);
        let collector = DiagnosticCollector::new();

        let _ = orch.step_block_liabilities_only(
            &mut block,
            1,
            start,
            &econ,
            rates.clone(),
            None,
            &assumptions,
            &collector,
        );
        let _ = orch.step_block_liabilities_only(
            &mut block,
            2,
            start,
            &econ,
            rates,
            None,
            &assumptions,
            &collector,
        );
        assert!(lapse.held_flat_notice_raised());
        assert_eq!(
            collector
                .snapshot()
                .iter()
                .filter(|d| {
                    d.category == crate::diagnostics::DiagnosticCategory::LapseTableTailCarryForward
                        && d.severity == crate::diagnostics::Severity::Info
                })
                .count(),
            1,
            "outer march must emit LapseTableTailCarryForward exactly once per block/basis/table per scenario"
        );
    }

    #[test]
    fn merge_step_chunks_flushes_chunk_local_timing_once() {
        use std::sync::atomic::Ordering;
        let mortality = test_mortality();
        let ul = UniversalLifeProduct::new("UL_TEST", 40, 100_000.0, 1_200.0);
        let orch = AlmOrchestrator::new(HashMap::from([(
            "ul_k".into(),
            Arc::new(BlockProduct::UniversalLife(ul)),
        )]));
        orch.begin_scenario_run();
        let scenario = orch.scenario_state();
        let product_idx_map = HashMap::new();
        let credited_rate_monthly = BTreeMap::new();
        let par_wl_inputs = BTreeMap::new();
        let patched_ul_assumptions = HashMap::new();
        let iswl_guaranteed_rate_monthly = HashMap::new();
        let assumptions_by_product: HashMap<String, FlexibleAssumptions<'_>> =
            HashMap::from([("ul_k".into(), FlexibleAssumptions::new(&mortality, 0.04))]);
        let ctx = super::PolicyStepBatchCtx {
            scenario_id: 0,
            scenario: &scenario,
            product_idx_map: &product_idx_map,
            credited_rate_monthly: &credited_rate_monthly,
            par_wl_inputs: &par_wl_inputs,
            patched_ul_assumptions: &patched_ul_assumptions,
            iswl_guaranteed_rate_monthly: &iswl_guaranteed_rate_monthly,
            cohort_flags: super::ReserveCohortFlags {
                fixed: false,
                iswl: false,
                par_wl: false,
            },
            assumptions_by_product: &assumptions_by_product,
            current_mvr: None,
            reinsurance_ctx: None,
            block_id: "BLK_T",
            month: 1,
            pop_mode: super::PopulationCaptureMode::FullAudit,
            cv_mode: super::ContractValueCaptureMode::FullAudit,
        };
        let mk_chunk = |cap, liab| super::StepChunkOutput {
            periods: Vec::new(),
            diagnostics: Vec::new(),
            audit_entries: Vec::new(),
            ceded: Vec::new(),
            population_observations: Vec::new(),
            population_inline: None,
            population_evaluated_count: 0,
            population_inline_error: None,
            contract_value_observations: Vec::new(),
            contract_value_inline: None,
            contract_value_evaluated_count: 0,
            contract_value_inline_error: None,
            reinsurance_observations: Vec::new(),
            reinsurance_roster: Vec::new(),
            held_flat_lapse: HashMap::new(),
            nlg_failed_policy_ids: Vec::new(),
            tax7702_failed_policy_ids: Vec::new(),
            capture_nanos: cap,
            liability_nanos: liab,
            scratch_id: 0,
            collector_id: 0,
        };
        let collector = DiagnosticCollector::new();
        let _ = orch.merge_step_chunks(
            vec![mk_chunk(100, 5), mk_chunk(200, 7)],
            &[],
            &ctx,
            &collector,
        );
        assert_eq!(scenario.liability_step_nanos.load(Ordering::Relaxed), 12);
        assert!(scenario.assurance_capture_nanos.load(Ordering::Relaxed) >= 300);

        // Zero-delta merge does not alter counters.
        let before_l = scenario.liability_step_nanos.load(Ordering::Relaxed);
        let _ = orch.merge_step_chunks(vec![mk_chunk(0, 0)], &[], &ctx, &collector);
        assert_eq!(
            scenario.liability_step_nanos.load(Ordering::Relaxed),
            before_l
        );
    }

    #[test]
    fn record_population_obs_decreasing_month_taints_inline_population_fail_closed() {
        use std::collections::HashSet;

        use actuarial_math::common::{
            DecrementTiming, INFORCE_EXPOSURE_METRIC_ID, NumericalPolicy, PopulationChunkPartial,
            PopulationCursor, PopulationRecordView, PopulationValidState, PostExitCashFlowKind,
        };

        use super::super::population::PopulationCursorSet;
        use super::super::run_state::AlmEvidence;

        let mortality = test_mortality();
        let orch = AlmOrchestrator::new(HashMap::new());
        let scenario = orch.scenario_state();
        let product_idx_map = HashMap::new();
        let credited_rate_monthly = BTreeMap::new();
        let par_wl_inputs = BTreeMap::new();
        let patched_ul_assumptions = HashMap::new();
        let iswl_guaranteed_rate_monthly = HashMap::new();
        let assumptions_by_product: HashMap<String, FlexibleAssumptions<'_>> =
            HashMap::from([("ul_k".into(), FlexibleAssumptions::new(&mortality, 0.04))]);
        let np = NumericalPolicy::default_policy();
        let inforce_rule = np
            .metric(INFORCE_EXPOSURE_METRIC_ID)
            .unwrap()
            .deterministic
            .as_ref()
            .unwrap();
        let empty_audit = HashSet::new();
        let pop_mode = super::PopulationCaptureMode::Inline {
            inforce_rule,
            audit_policy_ids: &empty_audit,
        };
        let ctx = super::PolicyStepBatchCtx {
            scenario_id: 0,
            scenario: &scenario,
            product_idx_map: &product_idx_map,
            credited_rate_monthly: &credited_rate_monthly,
            par_wl_inputs: &par_wl_inputs,
            patched_ul_assumptions: &patched_ul_assumptions,
            iswl_guaranteed_rate_monthly: &iswl_guaranteed_rate_monthly,
            cohort_flags: super::ReserveCohortFlags {
                fixed: false,
                iswl: false,
                par_wl: false,
            },
            assumptions_by_product: &assumptions_by_product,
            current_mvr: None,
            reinsurance_ctx: None,
            block_id: "BLK_T",
            month: 2,
            pop_mode,
            cv_mode: super::ContractValueCaptureMode::FullAudit,
        };
        let policy_entry = PolicyStateEntry {
            policy_id: "P001".into(),
            product_id: "UL_TEST".into(),
            product_key: "ul_k".into(),
            issue_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            state: PolicyState::with_details(5_000.0, 100_000.0, 40),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            vul_returns: None,
            contract: ContractState::None,
        };
        let mut cursor_set = PopulationCursorSet::init(0, "BLK_T", &[policy_entry]).unwrap();
        let cursor = &mut cursor_set.entries_mut()[0];
        cursor.state = Some(PopulationCursor {
            last_seen_month: 5,
            last_valid: Some(PopulationValidState {
                month: 5,
                eom: 1.0,
                was_terminated: false,
            }),
        });
        let view = PopulationRecordView {
            scenario_id: 0,
            block_id: "BLK_T",
            month: 2,
            policy_id: "P001",
            product_family: "UL",
            timing: DecrementTiming::DeathBeforeLapse,
            is_anniversary: false,
            is_issue_month: false,
            bom_inforce: 1.0,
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
            observed_eom_inforce: 1.0,
            bom_active_contracts: 1,
            entry_contracts: 0,
            reinstatement_contracts: 0,
            terminated_contracts: 0,
            eom_active_contracts: 1,
            has_exit_settlement_flow: false,
            post_exit_cash_flow_kind: PostExitCashFlowKind::None,
            post_exit_active_flow_amount: 0.0,
        };
        let mut chunk = super::StepChunkOutput {
            periods: Vec::new(),
            diagnostics: Vec::new(),
            audit_entries: Vec::new(),
            ceded: Vec::new(),
            population_observations: Vec::new(),
            population_inline: Some(PopulationChunkPartial::new()),
            population_evaluated_count: 0,
            population_inline_error: None,
            contract_value_observations: Vec::new(),
            contract_value_inline: None,
            contract_value_evaluated_count: 0,
            contract_value_inline_error: None,
            reinsurance_observations: Vec::new(),
            reinsurance_roster: Vec::new(),
            held_flat_lapse: HashMap::new(),
            nlg_failed_policy_ids: Vec::new(),
            tax7702_failed_policy_ids: Vec::new(),
            capture_nanos: 0,
            liability_nanos: 0,
            scratch_id: 0,
            collector_id: 0,
        };
        super::record_population_obs(view, Some(cursor), pop_mode, &mut chunk);
        assert_eq!(cursor.state.unwrap().last_seen_month, 5);
        assert!(chunk.population_inline_error.is_some());

        let collector = DiagnosticCollector::new();
        let merged = orch.merge_step_chunks(vec![chunk], &[], &ctx, &collector);
        assert!(merged.population_inline.is_none());
        assert!(scenario.is_tainted(AlmEvidence::InlinePopulation));
        assert!(
            scenario
                .inline_population_error
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|e| e.contains("non-monotonic"))
        );
    }

    #[test]
    fn phase2_par_reuses_worker_scratch_and_preserves_diagnostic_order() {
        let mortality = test_mortality();
        let ul = UniversalLifeProduct::new("UL_TEST", 40, 100_000.0, 1_200.0);
        let products = HashMap::from([("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul)))]);
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let policies: Vec<PolicyStateEntry> = (0..220usize)
            .map(|i| PolicyStateEntry {
                policy_id: format!("P{i:03}"),
                product_id: "UL_TEST".into(),
                product_key: if i % 41 == 0 {
                    "missing_k".into()
                } else {
                    "ul_k".into()
                },
                issue_date: start,
                state: PolicyState::with_details(
                    if i % 37 == 0 { -10.0 } else { 5_000.0 },
                    100_000.0,
                    40,
                ),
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
        let mk_block = || BlockState {
            block_id: "BLK_ORD".into(),
            policies: policies.clone(),
            asset_portfolio: AssetPortfolio::new(0.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };
        let assumptions =
            HashMap::from([("ul_k".into(), FlexibleAssumptions::new(&mortality, 0.04))]);
        let econ = MonthlyEconomicData {
            month: 1,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.0),
        };
        let rates = BTreeMap::from([("UL_TEST".into(), 0.045)]);
        let seq_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        );
        let par_orch = AlmOrchestrator::with_parallel_config(
            products,
            AlmParallelConfig {
                block_parallel_threshold: 0,
                policy_parallel_threshold: 0,
            },
        );
        let seq_coll = DiagnosticCollector::new();
        let par_coll = DiagnosticCollector::new();
        let seq_out = seq_orch.step_block_liabilities_only(
            &mut mk_block(),
            1,
            start,
            &econ,
            rates.clone(),
            None,
            &assumptions,
            &seq_coll,
        );
        let par_out = par_orch.step_block_liabilities_only(
            &mut mk_block(),
            1,
            start,
            &econ,
            rates,
            None,
            &assumptions,
            &par_coll,
        );
        assert!(!seq_out.parallel_policies && par_out.parallel_policies);
        assert_eq!(seq_out.month_periods.len(), par_out.month_periods.len());
        for (a, b) in seq_out.month_periods.iter().zip(&par_out.month_periods) {
            assert_eq!(a.0, b.0);
            assert_eq!(
                a.1.eom_account_value.to_bits(),
                b.1.eom_account_value.to_bits()
            );
        }
        let seq_diags: Vec<String> = seq_coll
            .snapshot()
            .iter()
            .map(ToString::to_string)
            .collect();
        let par_diags: Vec<String> = par_coll
            .snapshot()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(seq_diags, par_diags);
    }

    #[test]
    fn prescan_dedup_handles_interleaved_ul_products() {
        let mortality = test_mortality();
        let ul_a = UniversalLifeProduct::new("UL_A", 40, 100_000.0, 1_200.0);
        let ul_b = UniversalLifeProduct::new("UL_B", 40, 100_000.0, 1_200.0);
        let products = HashMap::from([
            ("ul_a".into(), Arc::new(BlockProduct::UniversalLife(ul_a))),
            ("ul_b".into(), Arc::new(BlockProduct::UniversalLife(ul_b))),
        ]);
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mk_pol = |id: &str, pid: &str, pkey: &str| PolicyStateEntry {
            policy_id: id.into(),
            product_id: pid.into(),
            product_key: pkey.into(),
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
        let interleaved = vec![
            mk_pol("A1", "UL_A", "ul_a"),
            mk_pol("A2", "UL_A", "ul_a"),
            mk_pol("B1", "UL_B", "ul_b"),
            mk_pol("B2", "UL_B", "ul_b"),
            mk_pol("A3", "UL_A", "ul_a"),
        ];
        let grouped = vec![
            mk_pol("A1", "UL_A", "ul_a"),
            mk_pol("A2", "UL_A", "ul_a"),
            mk_pol("A3", "UL_A", "ul_a"),
            mk_pol("B1", "UL_B", "ul_b"),
            mk_pol("B2", "UL_B", "ul_b"),
        ];
        let mk_block = |policies| BlockState {
            block_id: "BLK_INT".into(),
            policies,
            asset_portfolio: AssetPortfolio::new(0.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };
        let assumptions = HashMap::from([
            ("ul_a".into(), FlexibleAssumptions::new(&mortality, 0.04)),
            ("ul_b".into(), FlexibleAssumptions::new(&mortality, 0.04)),
        ]);
        let econ = MonthlyEconomicData {
            month: 1,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.0),
        };
        let rates = BTreeMap::from([("UL_A".into(), 0.03), ("UL_B".into(), 0.07)]);
        let orch = AlmOrchestrator::new(products);
        let mut bi = mk_block(interleaved);
        let mut bg = mk_block(grouped);
        let oi = orch.step_block_liabilities_only(
            &mut bi,
            1,
            start,
            &econ,
            rates.clone(),
            None,
            &assumptions,
            &DiagnosticCollector::new(),
        );
        let og = orch.step_block_liabilities_only(
            &mut bg,
            1,
            start,
            &econ,
            rates,
            None,
            &assumptions,
            &DiagnosticCollector::new(),
        );
        let by_id =
            |b: &BlockState, o: &super::Phase2LiabilitiesOutcome| -> BTreeMap<String, u64> {
                b.policies
                    .iter()
                    .zip(&o.month_periods)
                    .map(|(p, (_, per))| (p.policy_id.clone(), per.eom_account_value.to_bits()))
                    .collect()
            };
        assert_eq!(by_id(&bi, &oi), by_id(&bg, &og));
        assert_ne!(
            by_id(&bi, &oi)["A1"],
            by_id(&bi, &oi)["B1"],
            "distinct credited rates must be applied per product"
        );
    }

    #[test]
    fn phase2_cross_chunk_nlg_and_tax7702_attribution_across_months() {
        use crate::diagnostics::DiagnosticCategory as DC;
        use flexible_engine::tax7702::{
            TaxQualificationSpec, TaxQualificationState, TaxQualificationTest,
        };

        let mortality = test_mortality();
        let term = FixedBlockProduct {
            product_code: "TERM_XC".into(),
            issue_age: 40,
            template: FixedProductTemplate::Term {
                term_years: 20,
                premium_term: None,
                is_decreasing: false,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let ul_nlg = UniversalLifeProduct::new("UL_XC", 40, 100_000.0, 1_200.0);
        let mut ul_tax = UniversalLifeProduct::new("UL_XC_TAX", 40, 100_000.0, 1_200.0);
        ul_tax.tax_qualification = Some(TaxQualificationSpec {
            test: TaxQualificationTest::CVAT,
            statutory_interest_rate: 0.04,
            mortality_basis: "test".into(),
        });
        let products = HashMap::from([
            ("term_k".into(), Arc::new(BlockProduct::Fixed(term))),
            ("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul_nlg))),
            (
                "ul_tax_k".into(),
                Arc::new(BlockProduct::UniversalLife(ul_tax)),
            ),
        ]);
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let nlg_idxs = [2usize, 66, 130]; // all equal 2 mod 64
        let tax_idxs = [5usize, 70, 135]; // 5, 6, 7 mod 64 across chunks 0, 1, 2
        let policies: Vec<PolicyStateEntry> = (0..140usize)
            .map(|i| {
                let is_nlg = nlg_idxs.contains(&i);
                let is_tax = tax_idxs.contains(&i);
                let mut state = PolicyState::with_details(
                    if is_nlg || is_tax { 10_000.0 } else { 0.0 },
                    100_000.0,
                    40,
                );
                if is_nlg {
                    state.nlg_ever_failed = true;
                }
                if is_tax {
                    state.tax_qualification_state = Some(TaxQualificationState::new());
                }
                let (product_id, product_key) = if is_nlg {
                    ("UL_XC", "ul_k")
                } else if is_tax {
                    ("UL_XC_TAX", "ul_tax_k")
                } else {
                    ("TERM_XC", "term_k")
                };
                PolicyStateEntry {
                    policy_id: format!("P{i:03}"),
                    product_id: product_id.into(),
                    product_key: product_key.into(),
                    issue_date: start,
                    state,
                    overrides: PolicyOverrides {
                        face_amount: 100_000.0,
                        annual_premium: 1_200.0,
                        premium_mode: Some(12),
                        minimum_monthly_premium: None,
                    },
                    vul_returns: None,
                    contract: ContractState::None,
                }
            })
            .collect();
        let mk_block = || BlockState {
            block_id: "BLK_XC".into(),
            policies: policies.clone(),
            asset_portfolio: AssetPortfolio::new(0.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };
        let assumptions = HashMap::from([
            ("term_k".into(), FlexibleAssumptions::new(&mortality, 0.04)),
            ("ul_k".into(), FlexibleAssumptions::new(&mortality, 0.04)),
            (
                "ul_tax_k".into(),
                FlexibleAssumptions::new(&mortality, 0.04),
            ),
        ]);
        let rates = BTreeMap::from([("UL_XC".into(), 0.045), ("UL_XC_TAX".into(), 0.045)]);

        let run = |parallel: bool| {
            let orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                if parallel {
                    AlmParallelConfig {
                        block_parallel_threshold: 0,
                        policy_parallel_threshold: 0,
                    }
                } else {
                    AlmParallelConfig::sequential()
                },
            );
            orch.begin_scenario_run();
            let mut blk = mk_block();
            let coll = DiagnosticCollector::new();
            for month in [1u32, 2] {
                let econ = MonthlyEconomicData {
                    month,
                    risk_free_rate: 0.04,
                    credit_spread: 0.01,
                    yield_curve: None,
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: Some(0.0),
                };
                let _ = orch.step_block_liabilities_only(
                    &mut blk,
                    month,
                    start,
                    &econ,
                    rates.clone(),
                    None,
                    &assumptions,
                    &coll,
                );
            }
            (coll.snapshot(), coll.snapshot_monthly_counts())
        };

        let (seq_d, seq_m) = run(false);
        let (par_d, par_m) = run(true);
        for (diags, monthly) in [(&seq_d, &seq_m), (&par_d, &par_m)] {
            let nlg: Vec<(Option<&str>, Option<u32>)> = diags
                .iter()
                .filter(|d| d.category == DC::NlgFailure)
                .map(|d| (d.context.policy_id.as_deref(), d.context.month))
                .collect();
            let tax: Vec<(Option<&str>, Option<u32>)> = diags
                .iter()
                .filter(|d| d.category == DC::Tax7702Violation)
                .map(|d| (d.context.policy_id.as_deref(), d.context.month))
                .collect();
            assert_eq!(
                nlg,
                vec![
                    (Some("P002"), Some(1)),
                    (Some("P066"), Some(1)),
                    (Some("P130"), Some(1)),
                ]
            );
            // UL_XC also hits pre-existing MonthlyPeriod::default() `tax_7702_qualifies = false`,
            // while TERM_XC emits true; asserting all 6 exact IDs verifies cross-chunk attribution
            // past index 64 and 128 plus the 5-sample monthly cap.
            assert_eq!(
                tax,
                vec![
                    (Some("P002"), Some(1)),
                    (Some("P005"), Some(1)),
                    (Some("P066"), Some(1)),
                    (Some("P070"), Some(1)),
                    (Some("P130"), Some(1)),
                    (Some("P135"), Some(1)),
                ]
            );
            for m in [1u32, 2] {
                let nb = &monthly[&("BLK_XC".into(), m, DC::NlgFailure)];
                assert_eq!(nb.count, 3);
                assert_eq!(nb.sample_policy_ids, vec!["P002", "P066", "P130"]);
                let tb = &monthly[&("BLK_XC".into(), m, DC::Tax7702Violation)];
                assert_eq!(tb.count, 6);
                assert_eq!(
                    tb.sample_policy_ids,
                    vec!["P002", "P005", "P066", "P070", "P130"]
                );
            }
        }
        assert_eq!(
            seq_d.iter().map(ToString::to_string).collect::<Vec<_>>(),
            par_d.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
        assert_eq!(seq_m, par_m);
    }

    #[test]
    fn phase2_reuses_scratch_and_collector_across_chunks() {
        use std::collections::HashSet;

        let mortality = test_mortality();
        let ul = UniversalLifeProduct::new("UL_REUSE", 40, 100_000.0, 1_200.0);
        let products = HashMap::from([("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul)))]);
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let num_chunks = 32usize;
        let policies: Vec<PolicyStateEntry> = (0..(num_chunks * super::PHASE2_POLICY_CHUNK))
            .map(|i| PolicyStateEntry {
                policy_id: format!("P{i:04}"),
                product_id: "UL_REUSE".into(),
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
            })
            .collect();
        let mk_block = || BlockState {
            block_id: "BLK_REUSE".into(),
            policies: policies.clone(),
            asset_portfolio: AssetPortfolio::new(0.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };
        let assumptions =
            HashMap::from([("ul_k".into(), FlexibleAssumptions::new(&mortality, 0.04))]);
        let econ = MonthlyEconomicData {
            month: 1,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.0),
        };
        let rates = BTreeMap::from([("UL_REUSE".into(), 0.045)]);

        let seq_orch = AlmOrchestrator::with_parallel_config(
            products.clone(),
            AlmParallelConfig::sequential(),
        );
        seq_orch.begin_scenario_run();
        let _ = seq_orch.step_block_liabilities_only(
            &mut mk_block(),
            1,
            start,
            &econ,
            rates.clone(),
            None,
            &assumptions,
            &DiagnosticCollector::new(),
        );
        let seq_st = seq_orch.scenario_state();
        let seq_scratch = seq_st.phase2_seen_scratch_ids.lock().unwrap();
        let seq_coll = seq_st.phase2_seen_collector_ids.lock().unwrap();
        assert_eq!(seq_scratch.len(), num_chunks);
        assert_eq!(seq_coll.len(), num_chunks);
        assert_eq!(seq_scratch.iter().copied().collect::<HashSet<_>>().len(), 1);
        assert_eq!(seq_coll.iter().copied().collect::<HashSet<_>>().len(), 1);

        // Deterministic parallel-path reuse check (#822): with policy_parallel_threshold = 0,
        // a 1-thread Rayon pool exercises step_policies_parallel with no competing worker to
        // steal and split jobs. In rayon 1.12 (`Splitter::new`), `splits` starts at
        // `current_num_threads() == 1`, so the root splits once (`1 -> 0`) into 2 deterministic
        // 16-chunk folders (map_init runs twice; asserting `1..=2` also stays valid if Rayon
        // ever skips splitting on 1 thread, while still failing any per-chunk allocation at 32).
        let par_cfg = AlmParallelConfig {
            block_parallel_threshold: 0,
            policy_parallel_threshold: 0,
        };
        let par1_orch = AlmOrchestrator::with_parallel_config(products.clone(), par_cfg.clone());
        par1_orch.begin_scenario_run();
        let pool1 = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("1-thread pool");
        pool1.install(|| {
            let _ = par1_orch.step_block_liabilities_only(
                &mut mk_block(),
                1,
                start,
                &econ,
                rates.clone(),
                None,
                &assumptions,
                &DiagnosticCollector::new(),
            );
        });
        let par1_st = par1_orch.scenario_state();
        let par1_scratch = par1_st.phase2_seen_scratch_ids.lock().unwrap();
        let par1_coll = par1_st.phase2_seen_collector_ids.lock().unwrap();
        assert_eq!(par1_scratch.len(), num_chunks);
        assert_eq!(par1_coll.len(), num_chunks);
        let par1_distinct_scratch = par1_scratch.iter().copied().collect::<HashSet<_>>().len();
        let par1_distinct_coll = par1_coll.iter().copied().collect::<HashSet<_>>().len();
        assert!(
            (1..=2).contains(&par1_distinct_scratch),
            "expected parallel map_init to reuse CvScratch across {num_chunks} chunks on 1 thread (1..=2 deterministic folders), got {par1_distinct_scratch} distinct instances"
        );
        assert!(
            (1..=2).contains(&par1_distinct_coll),
            "expected parallel map_init to reuse DiagnosticCollector across {num_chunks} chunks on 1 thread (1..=2 deterministic folders), got {par1_distinct_coll} distinct instances"
        );

        // Multi-threaded chunk-coverage check (#822): Rayon's map_init initializes state per
        // split job (not per worker thread), so a 2-thread pool may legally construct more than
        // num_chunks / 2 — or even num_chunks — instances under load. Do not assert a
        // scheduler-dependent distinct-instance bound here.
        let par2_orch = AlmOrchestrator::with_parallel_config(products, par_cfg);
        par2_orch.begin_scenario_run();
        let pool2 = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("2-thread pool");
        pool2.install(|| {
            let _ = par2_orch.step_block_liabilities_only(
                &mut mk_block(),
                1,
                start,
                &econ,
                rates,
                None,
                &assumptions,
                &DiagnosticCollector::new(),
            );
        });
        let par2_st = par2_orch.scenario_state();
        let par2_scratch = par2_st.phase2_seen_scratch_ids.lock().unwrap();
        let par2_coll = par2_st.phase2_seen_collector_ids.lock().unwrap();
        assert_eq!(par2_scratch.len(), num_chunks);
        assert_eq!(par2_coll.len(), num_chunks);
    }
}
