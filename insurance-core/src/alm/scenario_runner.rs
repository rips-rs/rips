//! Scenario outer loop: run ALM across multiple economic scenarios.
//!
//! Pre-generates all scenarios (CIR or AIRG), then runs the ALM
//! orchestrator once per scenario with fresh block state each time.
//! Results are kept segregated by scenario index for downstream
//! analysis (duration calcs, capital-level setting, etc.).
//!
//! # Usage
//!
//! ```ignore
//! use actuarial_math::scenario::{ScenarioGenerator, AirgReader};
//! use insurance_core::alm::scenario_runner::{ScenarioRunner, ScenarioRunConfig};
//!
//! // Generate scenarios from either source
//! let generated = ScenarioGenerator::new(cir_config)?.generate();
//! // — or —
//! let generated = AirgReader::load(&airg_config)?;
//!
//! let runner_config = ScenarioRunConfig {
//!     projection_months: 360,
//!     seed_credited_rate: 0.04,
//!     projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
//! };
//!
//! let results = ScenarioRunner::run(
//!     &generated,
//!     &runner_config,
//!     &initial_blocks,
//!     &orchestrator,
//!     &asset_models,
//!     &credited_rate_strategies,
//!     &assumptions_by_product,
//!     None, // inner_loop_configs
//!     None, // inner_loop_initializers
//! );
//!
//! for (scenario_idx, alm_result) in &results.scenario_results {
//!     // each AlmRunResult has per-block monthly cash flows
//! }
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use actuarial_math::scenario::equity_classes::{
    extract_scenario_return_series, vul_return_assumption_from_shared_series_with_offset,
};
use actuarial_math::scenario::generator::{GeneratedMonth, GeneratedScenario};
use chrono::NaiveDate;
use flexible_engine::{FlexibleAssumptions, InnerLoopConfig};

use super::credited_rate::CreditedRateStrategy;
use super::inner_loop_init::InnerLoopInitializer;
use super::types::{AlmRunConfig, AlmRunResult, BlockState, EconomicScenario, MonthlyEconomicData};
use super::yield_curve::YieldCurve;
use super::{AlmOrchestrator, AssetModel};

/// Configuration for a multi-scenario run (scenario-independent settings).
#[derive(Debug, Clone)]
pub struct ScenarioRunConfig {
    /// Number of months to project per scenario.
    pub projection_months: u32,
    /// Seed credited rate for month 0 (annualized).
    pub seed_credited_rate: f64,
    /// Projection start date.
    pub projection_start_date: NaiveDate,
}

/// Per-scenario reduced summary scalars produced by [`ScenarioRunner::run_summaries`].
///
/// Reduces each scenario's [`AlmRunResult`] immediately upon scenario completion
/// and drops its per-month block vectors so memory stays $O(1)$ across large
/// stochastic sweeps (e.g. 200+ scenarios) instead of retaining
/// `Vec<(u32, AlmRunResult)>` across all scenarios.
#[derive(Debug, Clone)]
pub struct ScenarioSummary {
    /// Scenario index (`GeneratedScenario.scenario_index`).
    pub scenario_index: u32,
    /// Number of blocks processed in this scenario.
    pub blocks_processed: usize,
    /// Wall-clock duration of this scenario's ALM march only (`AlmRunResult::elapsed`).
    pub elapsed: std::time::Duration,
    /// Wall time of end-of-run collection and reconciliation copied from
    /// `AlmRunResult::reconcile_elapsed`.
    pub reconcile_elapsed: std::time::Duration,
    /// Summed inner-loop reserve firing duration copied from
    /// `AlmRunResult::reserve_elapsed`.
    pub reserve_elapsed: std::time::Duration,
    /// Summed `run_block_month` duration copied from
    /// `AlmRunResult::block_month_elapsed`.
    pub block_month_elapsed: std::time::Duration,
    /// Sum of `total_account_value` across blocks at the final projected month.
    pub final_total_account_value: f64,
    /// Sum of `policy_count` across blocks at the final projected month.
    pub final_policy_count: usize,
    /// Sum of `net_cash_flow` across all blocks and all projected months.
    pub total_net_cash_flow: f64,
    /// Sum of `total_reserves` by basis across blocks at the final projected month.
    pub final_reserves: HashMap<String, f64>,
    /// Per-month aggregate block reserves by basis across the projection horizon
    /// (populated when inner-loop reserves are active; empty otherwise).
    pub reserve_profile: HashMap<String, Vec<f64>>,
    /// Per-basis chronological VA pathwise AD Greeks profile across projection
    /// months (`spec/pathwise-ad-greeks` REQ-301; empty when `va_greeks` is off).
    pub greeks_profile: HashMap<String, Vec<super::types::VaBlockGreeks>>,
    /// Per-basis chronological UL forward-mode AD Greeks profile across projection
    /// months (`spec/ad-chunking-and-ul-greeks` REQ-205; empty when `ul_greeks` is off).
    pub ul_greeks_profile: HashMap<String, Vec<super::types::UlBlockGreeks>>,
    /// Purchase-time PHNY review-threshold diagnostics recorded during this scenario.
    pub phny_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    /// Counts of Warning/Error/Critical diagnostics by category name recorded
    /// during this scenario (folded into `RunManifest.degradation_counts`).
    pub degradation_counts: std::collections::BTreeMap<String, usize>,
    /// Liability Key-Rate Duration method actually executed during this scenario
    /// (`None` if KRD did not fire or never resolved).
    pub executed_krd_method: Option<actuarial_math::interest::KeyRateMethod>,
    /// Per-block KRD reinvestment optimization summaries for this scenario.
    pub krd_optimization:
        std::collections::BTreeMap<String, crate::alm::reinvestment::KrdOptimizationBlockSummary>,
    /// Sum of `ending_asset_portfolio.market_value` across blocks at the final month.
    pub ending_asset_market_value: f64,
    /// Per-block dynamic VA hedging summaries for this scenario (empty when inactive).
    pub hedge_summary:
        std::collections::BTreeMap<String, actuarial_math::hedging::BlockHedgeSummary>,
    /// Single-pass outer-scenario economic hedge-effectiveness outcome (`None` when inactive).
    pub hedge_outcome: Option<actuarial_math::hedging::ScenarioHedgeOutcome>,
    /// Per-block reinsurance ceded cash-flow and reserve-credit summaries for this
    /// scenario (`spec/reinsurance-engine-wiring` REQ-503; empty when inactive).
    pub reinsurance_summary:
        std::collections::BTreeMap<String, actuarial_math::reinsurance::BlockReinsuranceSummary>,
    /// Derived calculation quality state for this scenario (`#632` QLT-02).
    pub result_quality: actuarial_math::common::ResultQuality,
    /// Distinct policies expected in this scenario prior to month-0 projection.
    pub expected_policies: usize,
    /// Distinct policies in this scenario with zero `Error` / `Critical` diagnostics.
    pub successful_policies: usize,
    /// Distinct failed policies (`(policy_id, scenario_index)` pairs) in this scenario (`#632` QLT-01).
    pub failed_policies: usize,
    /// Sorted distinct `policy_id`s affected by `Error` / `Critical` diagnostics in this scenario.
    pub failed_policy_ids: std::collections::BTreeSet<String>,
    /// Severity-preserving diagnostic rollup (`Warning` / `Error` / `Critical`) for this scenario (`#632` QLT-02).
    pub diagnostic_rollup: actuarial_math::common::DiagnosticRollup,
    /// Policy population and termination reconciliation report for this scenario (`#633` POP-01..03).
    pub population_verification: Option<actuarial_math::common::PopulationVerificationReport>,
    /// Contract value, loan, and guarantee reconciliation report for this scenario (`#634` AV-01..03).
    pub contract_value_verification:
        Option<actuarial_math::common::ContractValueVerificationReport>,
    /// Reinsurance reconciliation report for this scenario when configured (`#636` REI-01..02).
    pub reinsurance_verification: Option<actuarial_math::common::ReinsuranceVerificationReport>,
    /// Required reserve calculation and coverage bridge verification (`#641` RSV-01..03).
    pub reserve_coverage_verification:
        Option<actuarial_math::common::ReserveCoverageVerificationReport>,
    /// Asset holding roll-forward, cash bridge, and portfolio tie-out verification (`#638` AST-01..03).
    pub asset_verification: Option<actuarial_math::common::AssetVerificationReport>,
    /// Per-scenario GPU valuation routing telemetry (`#751`).
    pub gpu_routing: Option<actuarial_math::common::GpuRoutingReport>,
    /// True when a `reserve_dispatcher` was configured but `gpu_routing` evidence
    /// was poisoned or tainted (`#764`).
    pub gpu_routing_unavailable: bool,
    /// Per-component assurance timing and retained-evidence counts copied from
    /// `AlmRunResult::assurance_timing` (`#763`).
    pub assurance_timing: super::assurance_timing::AssuranceComponentTimings,
    /// Compact monthly diagnostic counters for deduplicated categories (`#781`).
    pub monthly_diagnostic_counts: crate::diagnostics::MonthlyDiagnosticCounts,
}

/// Extract the pre-run `block_id -> Vec<policy_id>` inventory from `initial_blocks`.
pub fn block_policy_inventory(blocks: &[BlockState]) -> HashMap<String, Vec<String>> {
    blocks
        .iter()
        .map(|b| {
            (
                b.block_id.clone(),
                b.policies.iter().map(|e| e.policy_id.clone()).collect(),
            )
        })
        .collect()
}

impl ScenarioSummary {
    /// Reduce a single scenario's [`AlmRunResult`] into compact summary scalars,
    /// consuming `alm_result` so its per-month block results are freed immediately.
    pub fn from_alm_result(scenario_index: u32, alm_result: AlmRunResult) -> Self {
        Self::from_alm_result_with_context(scenario_index, alm_result, None, &[], None)
    }

    /// Reduce a single scenario's [`AlmRunResult`] with outer scenario risk-free
    /// rates and `target_basis` so `hedge_outcome` captures PV-discounted
    /// hedged vs. unhedged guarantee costs (`spec/va-dynamic-hedging` REQ-503).
    pub fn from_alm_result_with_hedge_context(
        scenario_index: u32,
        alm_result: AlmRunResult,
        hedge_target_basis: Option<&str>,
        outer_rf_rates: &[f64],
    ) -> Self {
        Self::from_alm_result_with_context(
            scenario_index,
            alm_result,
            hedge_target_basis,
            outer_rf_rates,
            None,
        )
    }

    /// Reduce a single scenario's [`AlmRunResult`] with outer hedge context and
    /// pre-run `block_policies` inventory for exact distinct failed-policy
    /// attribution (`spec/result-quality-controls` REQ-302, REQ-401).
    pub fn from_alm_result_with_context(
        scenario_index: u32,
        alm_result: AlmRunResult,
        hedge_target_basis: Option<&str>,
        outer_rf_rates: &[f64],
        block_policies: Option<&HashMap<String, Vec<String>>>,
    ) -> Self {
        Self::from_alm_result_with_context_and_drop(
            scenario_index,
            alm_result,
            hedge_target_basis,
            outer_rf_rates,
            block_policies,
            false,
        )
    }

    fn from_alm_result_with_context_and_drop(
        scenario_index: u32,
        alm_result: AlmRunResult,
        hedge_target_basis: Option<&str>,
        outer_rf_rates: &[f64],
        block_policies: Option<&HashMap<String, Vec<String>>>,
        parallel_drop: bool,
    ) -> Self {
        use crate::diagnostics::DiagnosticCategory;

        let blocks_processed = alm_result.block_results.len();
        let elapsed = alm_result.elapsed;
        let reconcile_elapsed = alm_result.reconcile_elapsed;
        let reserve_elapsed = alm_result.reserve_elapsed;
        let block_month_elapsed = alm_result.block_month_elapsed;
        let executed_krd_method = alm_result.executed_krd_method;
        let krd_optimization = alm_result.krd_optimization;
        let hedge_summary = alm_result.hedge_summary;
        let reinsurance_summary = alm_result.reinsurance_summary;
        let population_verification = alm_result.population_verification;
        let contract_value_verification = alm_result.contract_value_verification;
        let reinsurance_verification = alm_result.reinsurance_verification;
        let reserve_coverage_verification = alm_result.reserve_coverage_verification;
        let asset_verification = alm_result.asset_verification;
        let gpu_routing = alm_result.gpu_routing;
        let gpu_routing_unavailable = alm_result.gpu_routing_unavailable;
        let assurance_timing = alm_result.assurance_timing;
        let hedge_outcome = hedge_target_basis.and_then(|basis| {
            super::hedging::compute_scenario_hedge_outcome(
                &alm_result.block_results,
                basis,
                outer_rf_rates,
            )
        });
        let mut ending_asset_market_value = 0.0_f64;
        let mut final_total_account_value = 0.0_f64;
        let mut first_month_policy_count = 0_usize;
        let mut final_policy_count = 0_usize;
        let mut total_net_cash_flow = 0.0_f64;
        let mut final_reserves: HashMap<String, f64> = HashMap::new();
        let mut reserve_profile: HashMap<String, Vec<f64>> = HashMap::new();
        let mut greeks_by_basis_month: HashMap<
            String,
            std::collections::BTreeMap<u32, super::types::VaBlockGreeks>,
        > = HashMap::new();
        let mut ul_greeks_by_basis_month: HashMap<
            String,
            std::collections::BTreeMap<u32, super::types::UlBlockGreeks>,
        > = HashMap::new();

        for block_months in alm_result.block_results.values() {
            if let Some(first) = block_months.first() {
                first_month_policy_count += first.policy_count;
            }
            let num_m = block_months.len();
            for (idx, m) in block_months.iter().enumerate() {
                total_net_cash_flow += m.cash_flows.net_cash_flow;
                for (basis, &val) in &m.total_reserves {
                    let series = reserve_profile
                        .entry(basis.clone())
                        .or_insert_with(|| vec![0.0; num_m]);
                    if series.len() < num_m {
                        series.resize(num_m, 0.0);
                    }
                    series[idx] += val;
                }
                if let Some(ref block_greeks) = m.va_greeks {
                    for (basis, g) in block_greeks {
                        let by_month = greeks_by_basis_month.entry(basis.clone()).or_default();
                        by_month
                            .entry(g.month)
                            .and_modify(|existing| existing.merge_subgroup(g))
                            .or_insert_with(|| g.clone());
                    }
                }
                if let Some(ref block_ul_greeks) = m.ul_greeks {
                    for (basis, g) in block_ul_greeks {
                        let by_month = ul_greeks_by_basis_month.entry(basis.clone()).or_default();
                        by_month
                            .entry(m.month)
                            .and_modify(|existing| existing.merge_subgroup(g))
                            .or_insert_with(|| g.clone());
                    }
                }
            }
            if let Some(last) = block_months.last() {
                final_total_account_value += last.total_account_value;
                final_policy_count += last.policy_count;
                ending_asset_market_value += last.ending_asset_portfolio.market_value;
                for (basis, val) in &last.total_reserves {
                    *final_reserves.entry(basis.clone()).or_default() += val;
                }
            }
        }

        let (mut diagnostic_rollup, failed_policy_ids) =
            crate::diagnostics::rollup_scenario_diagnostics(
                &alm_result.diagnostics,
                block_policies,
            );
        crate::diagnostics::apply_monthly_diagnostic_counts(
            &mut diagnostic_rollup,
            &alm_result.monthly_diagnostic_counts,
        );
        let threshold_breaches = diagnostic_rollup
            .categories
            .get(DiagnosticCategory::ThresholdExceeded.as_str())
            .map_or(0, |c| c.error_count + c.critical_count);
        let result_quality = diagnostic_rollup.derive_result_quality(threshold_breaches, true);

        let expected_policies = if let Some(bp) = block_policies {
            bp.values()
                .flat_map(|v| v.iter().map(String::as_str))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                .max(failed_policy_ids.len())
        } else {
            first_month_policy_count.max(failed_policy_ids.len())
        };
        let failed_policies = if diagnostic_rollup.has_errors() && failed_policy_ids.is_empty() {
            expected_policies
        } else {
            failed_policy_ids.len()
        };
        let successful_policies = expected_policies.saturating_sub(failed_policies);

        let mut degradation_counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for d in &alm_result.diagnostics {
            if d.severity >= crate::diagnostics::Severity::Warning
                || d.category == DiagnosticCategory::LapseTableTailCarryForward
            {
                *degradation_counts
                    .entry(d.category.as_str().to_string())
                    .or_insert(0) += 1;
            }
        }
        crate::diagnostics::apply_monthly_counts_to_degradations(
            &mut degradation_counts,
            &alm_result.monthly_diagnostic_counts,
        );
        let phny_diagnostics = alm_result
            .diagnostics
            .into_iter()
            .filter(|d| d.category == DiagnosticCategory::PhnyReviewThreshold)
            .collect();

        let greeks_profile: HashMap<String, Vec<super::types::VaBlockGreeks>> =
            greeks_by_basis_month
                .into_iter()
                .map(|(basis, by_month)| (basis, by_month.into_values().collect()))
                .collect();
        let ul_greeks_profile: HashMap<String, Vec<super::types::UlBlockGreeks>> =
            ul_greeks_by_basis_month
                .into_iter()
                .map(|(basis, by_month)| (basis, by_month.into_values().collect()))
                .collect();

        if parallel_drop {
            let _ = super::assurance_timing::drop_evidence_in_parallel(
                alm_result.population_observations,
            );
            let _ = super::assurance_timing::drop_evidence_in_parallel(
                alm_result.contract_value_observations,
            );
            let _ = super::assurance_timing::drop_evidence_in_parallel(
                alm_result.reinsurance_observations,
            );
        }

        Self {
            scenario_index,
            blocks_processed,
            elapsed,
            reconcile_elapsed,
            reserve_elapsed,
            block_month_elapsed,
            final_total_account_value,
            final_policy_count,
            total_net_cash_flow,
            final_reserves,
            reserve_profile,
            greeks_profile,
            ul_greeks_profile,
            phny_diagnostics,
            degradation_counts,
            executed_krd_method,
            krd_optimization,
            ending_asset_market_value,
            hedge_summary,
            hedge_outcome,
            reinsurance_summary,
            result_quality,
            expected_policies,
            successful_policies,
            failed_policies,
            failed_policy_ids,
            diagnostic_rollup,
            population_verification,
            contract_value_verification,
            reinsurance_verification,
            reserve_coverage_verification,
            asset_verification,
            gpu_routing,
            gpu_routing_unavailable,
            assurance_timing,
            monthly_diagnostic_counts: alm_result.monthly_diagnostic_counts,
        }
    }
}

/// Explicit ID-keyed reducer matching completed `(scenario_index, AlmRunResult)`
/// outcomes back to their input [`GeneratedScenario`] without positional indexing
/// (`#628` PR 1C, `#643` EQV-02, `#632` QLT-01).
///
/// Backed by [`actuarial_math::common::IdCoverageLedger`] so full-batch coverage
/// defects (`missing_ids`, `duplicate_ids`, `unexpected_ids`) are discovered
/// together without fail-fast blindness, while retried failed worker attempts
/// (`attempt_seq`) deduplicate cleanly.
pub struct ScenarioSummaryMatcher<'a> {
    ledger: actuarial_math::common::IdCoverageLedger<u32>,
    scenario_by_id: HashMap<u32, &'a GeneratedScenario>,
    hedge_target_basis: Option<&'a str>,
    block_policies: Option<HashMap<String, Vec<String>>>,
    parallel_drop: bool,
    completed: HashMap<u32, ScenarioSummary>,
}

impl<'a> ScenarioSummaryMatcher<'a> {
    /// Validate unique `scenario_index` values in `scenarios` and freeze the
    /// expected ID coverage ledger prior to execution.
    pub fn new(
        scenarios: &'a [GeneratedScenario],
        hedge_target_basis: Option<&'a str>,
    ) -> Result<Self, String> {
        let mut expected_order = Vec::with_capacity(scenarios.len());
        let mut scenario_by_id = HashMap::with_capacity(scenarios.len());
        for generated in scenarios {
            if scenario_by_id
                .insert(generated.scenario_index, generated)
                .is_some()
            {
                return Err(format!(
                    "duplicate scenario_index {} in input scenario set",
                    generated.scenario_index
                ));
            }
            expected_order.push(generated.scenario_index);
        }
        let ledger = actuarial_math::common::IdCoverageLedger::freeze(expected_order)?;
        Ok(Self {
            ledger,
            scenario_by_id,
            hedge_target_basis,
            block_policies: None,
            parallel_drop: false,
            completed: HashMap::with_capacity(scenarios.len()),
        })
    }

    /// Attach pre-run `initial_blocks` so per-scenario summaries attribute exact
    /// expected and failed policy counts across block-scoped errors.
    pub fn with_initial_blocks(mut self, initial_blocks: &[BlockState]) -> Self {
        self.block_policies = Some(block_policy_inventory(initial_blocks));
        self
    }

    /// Opt in to parallel destruction of per-scenario observation vectors
    /// (`#760`). Disabled by default so sequential runs remain serial.
    pub fn with_parallel_drop(mut self, enabled: bool) -> Self {
        self.parallel_drop = enabled;
        self
    }

    /// Record a scenario execution attempt (`Ok(alm_result)` or failed attempt
    /// `Err(reason)`) with optional worker `attempt_seq` without short-circuiting
    /// remaining batch outcomes (`#632` QLT-01).
    pub fn record_attempt(
        &mut self,
        scenario_index: u32,
        attempt_seq: Option<u32>,
        outcome: Result<AlmRunResult, String>,
    ) {
        self.ledger
            .record_attempt(scenario_index, attempt_seq, outcome.is_ok());
        let Ok(alm_result) = outcome else {
            return;
        };
        let Some(&generated) = self.scenario_by_id.get(&scenario_index) else {
            return;
        };
        if self.completed.contains_key(&scenario_index) {
            return;
        }
        let outer_rfs: Vec<f64> = if self.hedge_target_basis.is_some() {
            generated.months.iter().map(|m| m.risk_free_rate).collect()
        } else {
            Vec::new()
        };
        let summary = ScenarioSummary::from_alm_result_with_context_and_drop(
            scenario_index,
            alm_result,
            self.hedge_target_basis,
            &outer_rfs,
            self.block_policies.as_ref(),
            self.parallel_drop,
        );
        self.completed.insert(scenario_index, summary);
    }

    /// Reduce and record one unversioned completed `(scenario_index, AlmRunResult)`
    /// outcome without short-circuiting full-batch coverage accounting.
    pub fn record_outcome(&mut self, scenario_index: u32, alm_result: AlmRunResult) {
        self.record_attempt(scenario_index, None, Ok(alm_result));
    }

    /// Record one completed `(scenario_index, AlmRunResult)` outcome, deferring
    /// full-batch coverage verification (`missing_ids` + `duplicate_ids` +
    /// `unexpected_ids`) to [`Self::finish`] / [`Self::finish_with_coverage`].
    pub fn record(&mut self, scenario_index: u32, alm_result: AlmRunResult) -> Result<(), String> {
        self.record_outcome(scenario_index, alm_result);
        Ok(())
    }

    /// Snapshot the current [`actuarial_math::common::CoverageSummary`] ledger state.
    pub fn coverage(&self) -> actuarial_math::common::CoverageSummary<u32> {
        self.ledger.finalize()
    }

    /// Finalize the sweep in canonical input `scenario_index` order together with
    /// the full [`actuarial_math::common::CoverageSummary`].
    ///
    /// On any coverage defect (missing, duplicate, or unexpected scenario IDs),
    /// returns `Err(Box<ScenarioCoverageError>)` naming every defect observed
    /// across the entire batch.
    pub fn finish_with_coverage(
        mut self,
    ) -> Result<
        (
            Vec<ScenarioSummary>,
            actuarial_math::common::CoverageSummary<u32>,
        ),
        Box<ScenarioCoverageError>,
    > {
        let coverage = self.ledger.finalize();
        if !coverage.is_exact_bijection() {
            let mut parts = Vec::new();
            if !coverage.unexpected_ids.is_empty() {
                parts.push(format!(
                    "unexpected completed scenario_index {:?} (not in expected scenario set)",
                    coverage.unexpected_ids
                ));
            }
            for &dup_id in &coverage.duplicate_ids {
                parts.push(format!(
                    "duplicate completed outcome for scenario_index {dup_id}"
                ));
            }
            if !coverage.missing_ids.is_empty() {
                parts.push(format!(
                    "missing completed outcome(s) for scenario_index {:?}",
                    coverage.missing_ids
                ));
            }
            return Err(Box::new(ScenarioCoverageError {
                message: format!("incomplete scenario sweep: {}", parts.join("; ")),
                coverage,
            }));
        }
        let mut summaries = Vec::with_capacity(self.ledger.expected_order().len());
        for &id in self.ledger.expected_order() {
            if let Some(summary) = self.completed.remove(&id) {
                summaries.push(summary);
            }
        }
        Ok((summaries, coverage))
    }

    /// Finalize the sweep in canonical input `scenario_index` order, failing
    /// loudly if any expected `scenario_index` was missing, duplicated, or unexpected.
    pub fn finish(self) -> Result<Vec<ScenarioSummary>, String> {
        self.finish_with_coverage()
            .map(|(summaries, _)| summaries)
            .map_err(|e| e.message)
    }
}

/// Full-batch scenario coverage verification failure (`#632` QLT-01).
#[derive(Debug, Clone)]
pub struct ScenarioCoverageError {
    pub message: String,
    pub coverage: actuarial_math::common::CoverageSummary<u32>,
}

/// Streaming summary output from [`ScenarioRunner::run_summaries`].
#[derive(Debug, Clone)]
pub struct ScenarioSummariesResult {
    /// Reduced per-scenario scalar summaries in canonical input scenario order.
    pub summaries: Vec<ScenarioSummary>,
    /// Terminal scenario ID coverage summary (`#632` QLT-01).
    pub scenario_coverage: actuarial_math::common::CoverageSummary<u32>,
    /// Total wall-clock time for the entire multi-scenario run.
    pub total_elapsed: std::time::Duration,
    /// Number of scenarios that were run.
    pub num_scenarios: usize,
}

/// Full per-scenario results retained in memory (intended for small unit tests
/// inspecting per-month trajectories; production multi-scenario sweeps use
/// [`ScenarioRunner::run_summaries`]).
pub struct ScenarioRunResult {
    /// Per-scenario ALM results, keyed by scenario index.
    pub scenario_results: Vec<(u32, AlmRunResult)>,
    /// Total wall-clock time for the entire multi-scenario run.
    pub total_elapsed: std::time::Duration,
    /// Number of scenarios that were run.
    pub num_scenarios: usize,
}

/// Runs ALM across multiple pre-generated economic scenarios.
pub struct ScenarioRunner;

impl ScenarioRunner {
    /// Stream ALM execution across `scenarios` with fresh block state per scenario,
    /// passing each completed `(scenario_index, AlmRunResult)` by value to
    /// `on_scenario` so the caller can reduce and drop `AlmRunResult` immediately.
    #[expect(clippy::too_many_arguments)]
    pub fn for_each_scenario<'a, F>(
        scenarios: &[GeneratedScenario],
        config: &ScenarioRunConfig,
        initial_blocks: &[BlockState],
        orchestrator: &AlmOrchestrator,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
        mut on_scenario: F,
    ) -> std::time::Duration
    where
        F: FnMut(u32, AlmRunResult),
    {
        let overall_start = Instant::now();
        // Reset all caches once at the start of the sweep; subsequent scenarios
        // reuse immutable caches (at-issue solves, unit commutations, GPU cell/
        // table caches) while resetting per-scenario mutable run state.
        orchestrator.reset_run_state();

        for generated in scenarios {
            let economic_scenario = Self::convert_scenario(generated);

            let alm_config = AlmRunConfig {
                projection_months: config.projection_months,
                seed_credited_rate: config.seed_credited_rate,
                economic_scenario,
                projection_start_date: config.projection_start_date,
            };

            // Clone fresh block state for this scenario
            let mut blocks = initial_blocks.to_vec();

            // VA-7 / RILA: extract per-class asset return series ONCE for this
            // scenario and bind each VUL/VA policy (keeping its allocation) and
            // each RILA policy (100% Equity index path) via O(1) `Arc::clone`.
            // Multi-asset-class scenarios use `asset_class_returns`; single-equity
            // scenarios (e.g. AIRG CSVs with `US.csv`/`AGGR.csv`) synthesize a
            // shared series from `equity_return` + `risk_free_rate` so outer
            // real-world equity paths genuinely drive VA/VUL/RILA evolution.
            let shared_series_opt = shared_return_series_for_scenario(generated);
            let mut rila_binding_failures = 0usize;
            let mut rila_failed_policies_by_block: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            for block in &mut blocks {
                for entry in &mut block.policies {
                    let is_rila = orchestrator
                        .products
                        .get(&entry.product_key)
                        .is_some_and(|p| {
                            p.as_deferred_annuity()
                                .is_some_and(|a| a.template.as_rila().is_some())
                        });
                    if let Some(ref shared_series) = shared_series_opt {
                        let month_offset = entry.state.policy_month.saturating_sub(1);
                        if is_rila && entry.vul_returns.is_none() {
                            // C6: Offset seasoned in-force RILAs (`policy_month > 1`)
                            // via `SharedScenario.month_offset` so projection month 1
                            // reads scenario month 0 without cloning per-policy vectors.
                            let alloc = HashMap::from([(
                                actuarial_math::scenario::AssetClass::Equity,
                                1.0,
                            )]);
                            let bound = vul_return_assumption_from_shared_series_with_offset(
                                shared_series,
                                alloc,
                                month_offset,
                            );
                            match bound {
                                Ok(scenario_vr) => entry.vul_returns = Some(scenario_vr),
                                Err(e) => {
                                    rila_binding_failures += 1;
                                    rila_failed_policies_by_block
                                        .entry(block.block_id.clone())
                                        .or_default()
                                        .push(entry.policy_id.clone());
                                    tracing::error!(
                                        scenario_index = generated.scenario_index,
                                        policy_id = %entry.policy_id,
                                        product = %entry.product_key,
                                        error = %e,
                                        "RILA scenario equity binding failed (rila_scenario_equity_missing)"
                                    );
                                }
                            }
                        } else if let Some(alloc) = entry
                            .vul_returns
                            .as_ref()
                            .map(|vr| vr.allocations().clone())
                            && let Ok(scenario_vr) =
                                vul_return_assumption_from_shared_series_with_offset(
                                    shared_series,
                                    alloc,
                                    month_offset,
                                )
                        {
                            entry.vul_returns = Some(scenario_vr);
                        }
                    } else if is_rila && entry.vul_returns.is_none() {
                        rila_binding_failures += 1;
                        rila_failed_policies_by_block
                            .entry(block.block_id.clone())
                            .or_default()
                            .push(entry.policy_id.clone());
                        tracing::error!(
                            scenario_index = generated.scenario_index,
                            policy_id = %entry.policy_id,
                            product = %entry.product_key,
                            "RILA scenario lacks equity return series; cannot bind scenario equity path (rila_scenario_equity_missing)"
                        );
                    }
                }
            }
            if rila_binding_failures > 0 {
                tracing::error!(
                    scenario_index = generated.scenario_index,
                    failed_policies = rila_binding_failures,
                    "C6: {rila_binding_failures} RILA policy(ies) could not bind scenario equity returns in scenario {}",
                    generated.scenario_index
                );
            }

            // spec/iul-indexed-crediting FR-6: an IUL product's index
            // segments read THIS scenario's equity path. The series is a
            // product fact, so it rides a per-scenario copy of the
            // product's assumptions; without an IUL product the shared
            // map is passed through untouched.
            let indexed = index_assumptions_for_scenario(
                &orchestrator.products,
                assumptions_by_product,
                generated,
            );
            let assumptions_by_product = indexed.as_ref().unwrap_or(assumptions_by_product);

            orchestrator.set_outer_scenario_index(generated.scenario_index);
            let mut result = orchestrator.run_preserving_caches(
                blocks,
                &alm_config,
                asset_models,
                credited_rate_strategies,
                assumptions_by_product,
                inner_loop_configs,
                inner_loop_initializers,
            );
            if !rila_failed_policies_by_block.is_empty() {
                for (block_id, policy_ids) in rila_failed_policies_by_block {
                    let count = policy_ids.len();
                    result.diagnostics.push(crate::diagnostics::Diagnostic {
                        severity: crate::diagnostics::Severity::Error,
                        category: crate::diagnostics::DiagnosticCategory::AssumptionsMissing,
                        context: crate::diagnostics::DiagnosticContext::alm(&block_id, 0)
                            .with_affected_policies(policy_ids),
                        message: format!(
                            "scenario {} failed to bind equity returns for {count} \
                             RILA policy(ies) in block '{block_id}' (rila_scenario_equity_missing)",
                            generated.scenario_index
                        ),
                    });
                }
                result.diagnostic_summary =
                    crate::diagnostics::DiagnosticSummary::from_diagnostics(&result.diagnostics);
            }

            on_scenario(generated.scenario_index, result);
        }

        overall_start.elapsed()
    }

    /// Validate that `scenarios` contains no duplicate `scenario_index` values.
    pub fn validate_unique_scenario_ids(scenarios: &[GeneratedScenario]) -> Result<(), String> {
        ScenarioSummaryMatcher::new(scenarios, None).map(|_| ())
    }

    /// Reduce an arbitrary-order stream of completed `(scenario_index, AlmRunResult)`
    /// outcomes against `scenarios` by explicit `scenario_index` (`#643` EQV-02).
    ///
    /// Fails before returning summaries if `scenarios` has duplicate IDs or if
    /// `outcomes` drops, duplicates, or invents any `scenario_index`.
    pub fn reduce_completed_outcomes<I>(
        scenarios: &[GeneratedScenario],
        hedge_target_basis: Option<&str>,
        outcomes: I,
    ) -> Result<Vec<ScenarioSummary>, String>
    where
        I: IntoIterator<Item = (u32, AlmRunResult)>,
    {
        let mut matcher = ScenarioSummaryMatcher::new(scenarios, hedge_target_basis)?;
        for (scenario_index, alm_result) in outcomes {
            matcher.record(scenario_index, alm_result)?;
        }
        matcher.finish()
    }

    /// Fallible counterpart to [`Self::run_summaries`] that validates unique
    /// `scenario_index` values and enforces 1-to-1 ID matching without panicking.
    #[expect(clippy::too_many_arguments)]
    pub fn try_run_summaries<'a>(
        scenarios: &[GeneratedScenario],
        config: &ScenarioRunConfig,
        initial_blocks: &[BlockState],
        orchestrator: &AlmOrchestrator,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
    ) -> Result<ScenarioSummariesResult, String> {
        Self::try_run_summaries_with_observer(
            scenarios,
            config,
            initial_blocks,
            orchestrator,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
            |_, _| {},
        )
    }

    /// Variant of [`Self::try_run_summaries`] that invokes `on_alm_result` per completed
    /// scenario before reducing its [`AlmRunResult`] into a scalar [`ScenarioSummary`].
    #[expect(clippy::too_many_arguments)]
    pub fn try_run_summaries_with_observer<'a, F>(
        scenarios: &[GeneratedScenario],
        config: &ScenarioRunConfig,
        initial_blocks: &[BlockState],
        orchestrator: &AlmOrchestrator,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
        mut on_alm_result: F,
    ) -> Result<ScenarioSummariesResult, String>
    where
        F: FnMut(u32, &AlmRunResult),
    {
        let num_scenarios = scenarios.len();
        let hedge_target_basis = orchestrator
            .active_dynamic_hedging()
            .map(|c| c.target_basis.as_str());
        let parallel_drop = orchestrator.parallel_config.block_parallel_threshold < usize::MAX
            || orchestrator.parallel_config.policy_parallel_threshold < usize::MAX;
        let mut matcher = ScenarioSummaryMatcher::new(scenarios, hedge_target_basis)?
            .with_initial_blocks(initial_blocks)
            .with_parallel_drop(parallel_drop);
        let total_elapsed = Self::for_each_scenario(
            scenarios,
            config,
            initial_blocks,
            orchestrator,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
            |scenario_index, alm_result| {
                on_alm_result(scenario_index, &alm_result);
                matcher.record_outcome(scenario_index, alm_result);
            },
        );
        let (summaries, scenario_coverage) =
            matcher.finish_with_coverage().map_err(|e| e.message)?;
        Ok(ScenarioSummariesResult {
            summaries,
            scenario_coverage,
            total_elapsed,
            num_scenarios,
        })
    }

    /// Run ALM for each scenario and reduce each [`AlmRunResult`] immediately into
    /// scalar [`ScenarioSummary`] metrics without retaining per-month trajectories
    /// across scenarios.
    #[expect(clippy::too_many_arguments)]
    pub fn run_summaries<'a>(
        scenarios: &[GeneratedScenario],
        config: &ScenarioRunConfig,
        initial_blocks: &[BlockState],
        orchestrator: &AlmOrchestrator,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
    ) -> ScenarioSummariesResult {
        Self::try_run_summaries(
            scenarios,
            config,
            initial_blocks,
            orchestrator,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
        )
        .expect("ScenarioRunner::run_summaries failed scenario_index verification")
    }

    /// Run ALM for each scenario with fresh block state and retain full
    /// per-scenario [`AlmRunResult`]s (for small unit tests inspecting per-month
    /// state; production multi-scenario runs use [`Self::run_summaries`]).
    #[expect(clippy::too_many_arguments)]
    pub fn run<'a>(
        scenarios: &[GeneratedScenario],
        config: &ScenarioRunConfig,
        initial_blocks: &[BlockState],
        orchestrator: &AlmOrchestrator,
        asset_models: &HashMap<String, Box<dyn AssetModel>>,
        credited_rate_strategies: &HashMap<String, Box<dyn CreditedRateStrategy>>,
        assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
        inner_loop_configs: Option<&HashMap<String, InnerLoopConfig<'a>>>,
        inner_loop_initializers: Option<&HashMap<String, Box<dyn InnerLoopInitializer>>>,
    ) -> ScenarioRunResult {
        let num_scenarios = scenarios.len();
        let mut scenario_results = Vec::with_capacity(num_scenarios);
        let total_elapsed = Self::for_each_scenario(
            scenarios,
            config,
            initial_blocks,
            orchestrator,
            asset_models,
            credited_rate_strategies,
            assumptions_by_product,
            inner_loop_configs,
            inner_loop_initializers,
            |scenario_index, alm_result| {
                scenario_results.push((scenario_index, alm_result));
            },
        );

        ScenarioRunResult {
            scenario_results,
            total_elapsed,
            num_scenarios,
        }
    }

    /// Convert a `GeneratedScenario` (from CIR or AIRG) into an `EconomicScenario`
    /// that the ALM orchestrator consumes.
    pub fn convert_scenario(generated: &GeneratedScenario) -> EconomicScenario {
        let mut months: Vec<MonthlyEconomicData> =
            generated.months.iter().map(Self::convert_month).collect();

        // Align `equity_return` to ALM month `m >= 1` (`spec/va-dynamic-hedging`):
        // `AirgReader` and `ScenarioGenerator` store Period 1's realized return in
        // `generated.months[0]`, which `shared_return_series_for_scenario` binds to
        // VA/VUL/RILA policies at ALM month 1 (`series[m - 1]`). Shifting `equity_return`
        // by +1 aligns `econ.get(m).equity_return` with the exact same Period `m` return
        // earned by separate accounts in ALM month `m`, while keeping `months[0]` (inception)
        // at `None` and leaving all rate/curve/factor fields 0-ULP identical.
        if !months.is_empty() {
            let raw_eq: Vec<Option<f64>> = months.iter().map(|m| m.equity_return).collect();
            let any_eq = raw_eq.iter().any(Option::is_some);
            if any_eq {
                months[0].equity_return = None;
                for m in 1..months.len() {
                    months[m].equity_return = raw_eq[m - 1];
                }
                if let Some(last_eq) = raw_eq[raw_eq.len() - 1] {
                    let mut tail = months[months.len() - 1].clone();
                    tail.month = months.len() as u32;
                    tail.equity_return = Some(last_eq);
                    months.push(tail);
                }
            }
        }

        EconomicScenario { months }
    }

    fn convert_month(gm: &GeneratedMonth) -> MonthlyEconomicData {
        let yield_curve = if gm.yield_curve.is_empty() {
            None
        } else {
            Some(YieldCurve::new(gm.yield_curve.clone()))
        };

        // factor_values: pass through for CIR (non-zero), None for AIRG (all zeros)
        let factor_values = if gm.factor_values == [0.0, 0.0, 0.0] {
            None
        } else {
            Some(gm.factor_values)
        };

        let equity_return = gm
            .asset_class_returns
            .as_ref()
            .and_then(|classes| {
                classes
                    .iter()
                    .find(|(c, _)| *c == actuarial_math::scenario::AssetClass::Equity)
                    .map(|(_, r)| *r)
            })
            .or(gm.equity_return);

        MonthlyEconomicData {
            month: gm.month,
            risk_free_rate: gm.risk_free_rate,
            credit_spread: gm.credit_spread,
            yield_curve,
            factor_values,
            // Carry scenario-derived assumption values through to consumption
            // (derived-assumptions T-013); empty unless a GOES blend stamped them.
            derived: gm.derived.clone(),
            equity_return,
        }
    }
}

/// Extract a shared [`ScenarioReturnSeries`] for a scenario's VUL/VA/RILA
/// separate-account evolution.
///
/// Multi-asset-class scenarios use `extract_scenario_return_series` directly.
/// Single-equity scenarios (such as AIRG real-world CSV directories with
/// `US.csv` / `AGGR.csv` or single-equity CIR templates) synthesize a shared
/// series from `equity_return` and monthly `risk_free_rate` so outer equity
/// and rate paths drive separate-account evolution rather than falling back
/// to deterministic returns.
fn shared_return_series_for_scenario(
    generated: &GeneratedScenario,
) -> Option<Arc<actuarial_math::scenario::vul_returns::ScenarioReturnSeries>> {
    if let Ok(series) = extract_scenario_return_series(generated) {
        return Some(Arc::new(series));
    }
    if generated.months.is_empty() || !generated.months.iter().all(|m| m.equity_return.is_some()) {
        return None;
    }
    use actuarial_math::scenario::AssetClass;
    use actuarial_math::scenario::vul_returns::ScenarioReturnSeries;
    let n = generated.months.len();
    let mut eq = Vec::with_capacity(n);
    let mut rf = Vec::with_capacity(n);
    let mut bal = Vec::with_capacity(n);
    for m in &generated.months {
        let r_eq = m.equity_return.unwrap_or(0.0);
        let r_rf =
            actuarial_math::common::det_math::compound_monthly_rate(m.risk_free_rate.max(-0.99));
        eq.push(r_eq);
        rf.push(r_rf);
        bal.push(0.6 * r_eq + 0.4 * r_rf);
    }
    let mut arr: [Option<Vec<f64>>; AssetClass::COUNT] = std::array::from_fn(|_| None);
    arr[AssetClass::Equity.index()] = Some(eq.clone());
    arr[AssetClass::InternationalEquity.index()] = Some(eq.clone());
    arr[AssetClass::Balanced.index()] = Some(bal);
    arr[AssetClass::FixedIncome.index()] = Some(rf.clone());
    arr[AssetClass::MoneyMarket.index()] = Some(rf);
    arr[AssetClass::RealEstate.index()] = Some(eq.clone());
    arr[AssetClass::Alternatives.index()] = Some(eq);
    Some(Arc::new(ScenarioReturnSeries::from_array(arr)))
}

/// The per-product assumptions with every IUL product's index series bound
/// from `scenario` (spec/iul-indexed-crediting FR-6 source 2). `None` when
/// no product is an IUL, so the caller keeps the shared map.
fn index_assumptions_for_scenario<'a>(
    products: &HashMap<String, std::sync::Arc<super::BlockProduct>>,
    assumptions_by_product: &HashMap<String, FlexibleAssumptions<'a>>,
    scenario: &GeneratedScenario,
) -> Option<HashMap<String, FlexibleAssumptions<'a>>> {
    let iul: Vec<(&String, &flexible_engine::product::IndexedCrediting)> = products
        .iter()
        .filter_map(|(key, p)| match &**p {
            super::BlockProduct::UniversalLife(ul) => {
                ul.indexed_crediting.as_ref().map(|ic| (key, ic))
            }
            super::BlockProduct::Fixed(_)
            | super::BlockProduct::DeferredAnnuity(_)
            | super::BlockProduct::Iswl(_)
            | super::BlockProduct::ParWl(_) => None,
        })
        .collect();
    if iul.is_empty() {
        return None;
    }
    let mut out = assumptions_by_product.clone();
    for (key, ic) in iul {
        if let Some(a) = out.remove(key) {
            out.insert(key.clone(), a.with_index_series_from_scenario(ic, scenario));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::scenario::generator::GeneratedMonth;

    fn make_generated_month(month: u32, rate: f64) -> GeneratedMonth {
        GeneratedMonth {
            month,
            risk_free_rate: rate,
            credit_spread: 0.01,
            yield_curve: vec![(3, rate), (120, rate + 0.005)],
            equity_return: None,
            asset_class_returns: None,
            factor_values: [0.02, 0.01, 0.005],
            derived: Vec::new(),
        }
    }

    fn make_airg_month(month: u32, rate: f64) -> GeneratedMonth {
        GeneratedMonth {
            month,
            risk_free_rate: rate,
            credit_spread: 0.01,
            yield_curve: vec![(3, rate), (120, rate + 0.005)],
            equity_return: Some(0.008),
            asset_class_returns: None,
            factor_values: [0.0, 0.0, 0.0], // AIRG: no CIR factors
            derived: Vec::new(),
        }
    }

    /// spec/iul-indexed-crediting FR-6 source 2: with an IUL product in the
    /// block, each scenario gets its own copy of that product's assumptions
    /// carrying the scenario's equity path; without one the shared map is
    /// passed through.
    #[test]
    fn iul_products_get_per_scenario_index_series() {
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use flexible_engine::AssetClass;
        use flexible_engine::fund_bucket::{
            ChargeDeductionStrategy, EligibleValueMethod, IndexSegmentConfig,
        };
        use flexible_engine::product::{IndexedCrediting, UniversalLifeProduct};

        let table = MortalityTable::new(vec![0.001; 102 * 100], 20, 121, 100, 0);
        let mortality = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
        );
        let mut iul = UniversalLifeProduct::new("IUL", 35, 250_000.0, 3_000.0);
        iul.indexed_crediting = Some(IndexedCrediting {
            holding_rate_annual: 0.02,
            buy_in_delay_months: 1,
            charge_strategy: ChargeDeductionStrategy::ProRata,
            strategies: vec![(
                IndexSegmentConfig {
                    term_months: 12,
                    cap: 0.085,
                    par_rate: 1.0,
                    floor: 0.0,
                    index_id: "SP500".to_string(),
                    buy_in_delay_months: 1,
                    eligible_value_method: EligibleValueMethod::default(),
                },
                1.0,
            )],
            index_map: HashMap::from([("SP500".to_string(), "equity".to_string())]),
        });
        let ul = UniversalLifeProduct::new("UL", 35, 250_000.0, 3_000.0);
        let assumptions: HashMap<String, FlexibleAssumptions<'_>> = HashMap::from([
            (
                "IUL".to_string(),
                FlexibleAssumptions::new(&mortality, 0.04),
            ),
            ("UL".to_string(), FlexibleAssumptions::new(&mortality, 0.04)),
        ]);
        let scenario = GeneratedScenario {
            scenario_index: 0,
            months: (0..3)
                .map(|m| {
                    let mut gm = make_generated_month(m, 0.03);
                    gm.asset_class_returns = Some(vec![(AssetClass::Equity, 0.01)]);
                    gm
                })
                .collect(),
        };

        let ul_only = HashMap::from([(
            "UL".to_string(),
            std::sync::Arc::new(super::super::BlockProduct::from(ul.clone())),
        )]);
        assert!(index_assumptions_for_scenario(&ul_only, &assumptions, &scenario).is_none());

        let both = HashMap::from([
            (
                "UL".to_string(),
                std::sync::Arc::new(super::super::BlockProduct::from(ul)),
            ),
            (
                "IUL".to_string(),
                std::sync::Arc::new(super::super::BlockProduct::from(iul)),
            ),
        ]);
        let bound = index_assumptions_for_scenario(&both, &assumptions, &scenario).unwrap();
        assert_eq!(bound.len(), 2);
        assert!(bound["UL"].index_assumptions.is_none());
        let series = &bound["IUL"]
            .index_assumptions
            .as_ref()
            .unwrap()
            .monthly_by_index["SP500"];
        assert_eq!(series.as_slice(), &[0.01, 0.01, 0.01]);
    }

    #[test]
    fn test_convert_cir_scenario() {
        let generated = GeneratedScenario {
            scenario_index: 0,
            months: vec![
                make_generated_month(0, 0.035),
                make_generated_month(1, 0.036),
            ],
        };

        let econ = ScenarioRunner::convert_scenario(&generated);
        assert_eq!(econ.len(), 2);

        let m0 = econ.get(0);
        assert!((m0.risk_free_rate - 0.035).abs() < 1e-10);
        assert!(m0.yield_curve.is_some());
        assert!(m0.factor_values.is_some());
        assert_eq!(m0.factor_values.unwrap(), [0.02, 0.01, 0.005]);
    }

    #[test]
    fn test_convert_airg_scenario() {
        let generated = GeneratedScenario {
            scenario_index: 5,
            months: vec![make_airg_month(0, 0.04), make_airg_month(1, 0.041)],
        };

        let econ = ScenarioRunner::convert_scenario(&generated);
        // 2 AIRG equity periods -> 3 ALM economic months (month 0 inception + months 1..=2
        // carrying Period 1 & Period 2 equity returns aligned with separate-account marches).
        assert_eq!(econ.len(), 3);

        let m0 = econ.get(0);
        assert!((m0.risk_free_rate - 0.04).abs() < 1e-10);
        assert!(m0.yield_curve.is_some());
        // AIRG scenarios should have None factor_values (deterministic inner loop)
        assert!(m0.factor_values.is_none());
        assert_eq!(m0.equity_return, None);
        assert!(econ.get(1).equity_return.is_some());
        assert!(econ.get(2).equity_return.is_some());
    }

    #[test]
    fn test_convert_empty_yield_curve() {
        let gm = GeneratedMonth {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: vec![],
            equity_return: None,
            asset_class_returns: None,
            factor_values: [0.0, 0.0, 0.0],
            derived: Vec::new(),
        };

        let converted = ScenarioRunner::convert_month(&gm);
        assert!(converted.yield_curve.is_none());
    }

    #[test]
    fn run_summaries_reduces_scalars_identically_to_full_run() {
        use crate::alm::credited_rate::PriorMonthEarned;
        use crate::alm::types::{AssetPortfolio, ContractState, PolicyStateEntry};
        use crate::alm::{BlockProduct, SimpleAssetModel};
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use flexible_engine::product::UniversalLifeProduct;
        use flexible_engine::{PolicyOverrides, PolicyState};
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let table = MortalityTable::new(vec![0.001; 102 * 100], 20, 121, 100, 0);
        let mortality = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
        );
        let ul = UniversalLifeProduct::new("UL", 35, 100_000.0, 2_400.0);
        let products = HashMap::from([("UL".to_string(), Arc::new(BlockProduct::from(ul)))]);
        let orchestrator = AlmOrchestrator::new(products);

        let initial_blocks = vec![BlockState {
            block_id: "blk_0".to_string(),
            asset_portfolio: AssetPortfolio::new(10_500.0),
            policies: vec![PolicyStateEntry {
                policy_id: "1".to_string(),
                state: PolicyState::with_details(10_000.0, 100_000.0, 35),
                product_key: "UL".to_string(),
                product_id: "UL".to_string(),
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 2_400.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                vul_returns: None,
                contract: ContractState::None,
            }],
            credited_rates: BTreeMap::from([("UL".to_string(), 0.04)]),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }];

        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("blk_0".to_string(), Box::new(SimpleAssetModel) as _)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("blk_0".to_string(), Box::new(PriorMonthEarned) as _)]);
        let assumptions =
            HashMap::from([("UL".to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);
        let scenarios = vec![
            GeneratedScenario {
                scenario_index: 0,
                months: (0..6).map(|m| make_generated_month(m, 0.03)).collect(),
            },
            GeneratedScenario {
                scenario_index: 1,
                months: (0..6).map(|m| make_generated_month(m, 0.06)).collect(),
            },
        ];
        let cfg = ScenarioRunConfig {
            projection_months: 6,
            seed_credited_rate: 0.04,
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };

        let full = ScenarioRunner::run(
            &scenarios,
            &cfg,
            &initial_blocks,
            &orchestrator,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        let streamed = ScenarioRunner::run_summaries(
            &scenarios,
            &cfg,
            &initial_blocks,
            &orchestrator,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );

        assert_eq!(streamed.num_scenarios, 2);
        assert_eq!(streamed.summaries.len(), 2);
        for (i, summary) in streamed.summaries.iter().enumerate() {
            let (idx, ref alm) = full.scenario_results[i];
            assert_eq!(summary.scenario_index, idx);
            assert_eq!(summary.blocks_processed, alm.block_results.len());
            let expected_av = alm.block_results["blk_0"]
                .last()
                .unwrap()
                .total_account_value;
            let expected_cf: f64 = alm.block_results["blk_0"]
                .iter()
                .map(|m| m.cash_flows.net_cash_flow)
                .sum();
            assert!((summary.final_total_account_value - expected_av).abs() < 1e-9);
            assert!((summary.total_net_cash_flow - expected_cf).abs() < 1e-9);
        }
    }

    #[test]
    fn convert_month_resolves_equity_return_precedence() {
        use actuarial_math::scenario::AssetClass;

        // 1. Interest-only scenario -> None.
        let mut gm = make_generated_month(1, 0.04);
        assert_eq!(ScenarioRunner::convert_month(&gm).equity_return, None);

        // 2. Single-equity AIRG / CIR scenario -> gm.equity_return.
        gm.equity_return = Some(-0.035);
        assert_eq!(
            ScenarioRunner::convert_month(&gm).equity_return,
            Some(-0.035)
        );

        // 3. Multi-asset-class scenario -> AssetClass::Equity overrides gm.equity_return.
        gm.asset_class_returns = Some(vec![
            (AssetClass::FixedIncome, 0.004),
            (AssetClass::Equity, 0.022),
            (AssetClass::InternationalEquity, 0.015),
        ]);
        assert_eq!(
            ScenarioRunner::convert_month(&gm).equity_return,
            Some(0.022)
        );

        // 4. Multi-asset-class without Equity falls back to gm.equity_return.
        gm.asset_class_returns = Some(vec![(AssetClass::FixedIncome, 0.004)]);
        assert_eq!(
            ScenarioRunner::convert_month(&gm).equity_return,
            Some(-0.035)
        );

        // 5. `convert_scenario` shifts `equity_return` by +1 to align ALM month `m >= 1`
        //    with Period `m` (`generated.months[m - 1]`), matching `shared_return_series_for_scenario`.
        let mut g0 = make_generated_month(0, 0.035);
        g0.equity_return = Some(-0.04);
        let mut g1 = make_generated_month(1, 0.036);
        g1.equity_return = Some(0.07);
        let econ = ScenarioRunner::convert_scenario(&GeneratedScenario {
            scenario_index: 0,
            months: vec![g0, g1],
        });
        assert_eq!(econ.get(0).equity_return, None);
        assert_eq!(econ.get(1).equity_return, Some(-0.04));
        assert_eq!(econ.get(2).equity_return, Some(0.07));
        assert!((econ.get(2).risk_free_rate - 0.036).abs() < 1e-12);
    }

    /// `spec/va-dynamic-hedging` T-202: carrying `equity_return` on
    /// `MonthlyEconomicData` must remain 0-ULP bit-identical for all existing
    /// unhedged ALM runs.
    #[test]
    fn populated_equity_return_is_bit_identical_for_unhedged_alm_runs() {
        use crate::alm::credited_rate::PriorMonthEarned;
        use crate::alm::types::{AssetPortfolio, ContractState, PolicyStateEntry};
        use crate::alm::{BlockProduct, SimpleAssetModel};
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use actuarial_math::scenario::AssetClass;
        use flexible_engine::product::UniversalLifeProduct;
        use flexible_engine::{PolicyOverrides, PolicyState};
        use std::collections::BTreeMap;

        let table = MortalityTable::new(vec![0.001; 102 * 100], 20, 121, 100, 0);
        let mortality = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
        );
        let ul = UniversalLifeProduct::new("UL", 35, 100_000.0, 2_400.0);
        let orchestrator = AlmOrchestrator::new(HashMap::from([(
            "UL".to_string(),
            Arc::new(BlockProduct::from(ul)),
        )]));
        let initial_blocks = vec![BlockState {
            block_id: "blk_0".to_string(),
            asset_portfolio: AssetPortfolio::new(10_500.0),
            policies: vec![PolicyStateEntry {
                policy_id: "1".to_string(),
                state: PolicyState::with_details(10_000.0, 100_000.0, 35),
                product_key: "UL".to_string(),
                product_id: "UL".to_string(),
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 2_400.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                vul_returns: None,
                contract: ContractState::None,
            }],
            credited_rates: BTreeMap::from([("UL".to_string(), 0.04)]),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }];
        let asset_models: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("blk_0".to_string(), Box::new(SimpleAssetModel) as _)]);
        let strategies: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("blk_0".to_string(), Box::new(PriorMonthEarned) as _)]);
        let assumptions =
            HashMap::from([("UL".to_string(), FlexibleAssumptions::new(&mortality, 0.04))]);
        let cfg = ScenarioRunConfig {
            projection_months: 6,
            seed_credited_rate: 0.04,
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };

        let base_scenarios = vec![GeneratedScenario {
            scenario_index: 0,
            months: (0..=6).map(|m| make_generated_month(m, 0.035)).collect(),
        }];
        let eq_scenarios = vec![GeneratedScenario {
            scenario_index: 0,
            months: (0..=6)
                .map(|m| {
                    let mut gm = make_generated_month(m, 0.035);
                    let r_eq = if m % 2 == 0 { -0.075 } else { 0.055 };
                    gm.equity_return = Some(r_eq);
                    gm.asset_class_returns = Some(vec![(AssetClass::Equity, r_eq)]);
                    gm
                })
                .collect(),
        }];

        let base = ScenarioRunner::run(
            &base_scenarios,
            &cfg,
            &initial_blocks,
            &orchestrator,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );
        let with_eq = ScenarioRunner::run(
            &eq_scenarios,
            &cfg,
            &initial_blocks,
            &orchestrator,
            &asset_models,
            &strategies,
            &assumptions,
            None,
            None,
        );

        let b_months = &base.scenario_results[0].1.block_results["blk_0"];
        let e_months = &with_eq.scenario_results[0].1.block_results["blk_0"];
        assert_eq!(b_months.len(), e_months.len());
        for (bm, em) in b_months.iter().zip(e_months.iter()) {
            assert_eq!(
                bm.total_account_value.to_bits(),
                em.total_account_value.to_bits()
            );
            assert_eq!(
                bm.cash_flows.net_cash_flow.to_bits(),
                em.cash_flows.net_cash_flow.to_bits()
            );
            assert_eq!(
                bm.ending_asset_portfolio.cash.to_bits(),
                em.ending_asset_portfolio.cash.to_bits()
            );
            assert_eq!(
                bm.ending_asset_portfolio.market_value.to_bits(),
                em.ending_asset_portfolio.market_value.to_bits()
            );
            assert_eq!(bm.earned_rate.to_bits(), em.earned_rate.to_bits());
            assert_eq!(bm.credited_rate.to_bits(), em.credited_rate.to_bits());
        }
    }

    /// `#628` PR 1C / `#643` EQV-02: out-of-order scenario completions `[21, 3, 8]`
    /// must bind each `ScenarioSummary.hedge_outcome` discount curve by explicit
    /// `scenario_index` (matching single-scenario runs and closed-form PVs), and
    /// any dropped, duplicated, or unexpected `scenario_index` must fail before
    /// numeric comparison.
    #[test]
    fn eqv02_out_of_order_scenario_outcomes_preserve_per_id_hedge_curves_and_reject_gaps_or_duplicates()
     {
        use crate::alm::types::{AssetPortfolio, BlockCashFlows, MonthlyBlockResult};
        use actuarial_math::gpu::RateRhoMode;
        use actuarial_math::hedging::{HedgeGreekTarget, MonthlyHedgeAttribution};

        let make_hedged_alm = |terminal_reserve: f64, cash_pnl_m12: f64| -> AlmRunResult {
            let mk_attr = |month: u32, cash_pnl: f64, swap_mtm: f64| {
                Some(Box::new(MonthlyHedgeAttribution {
                    month,
                    rebalanced: true,
                    greeks_age_months: 0,
                    greek_target: HedgeGreekTarget::Cte70,
                    rate_rho_mode: RateRhoMode::DiscountOnly,
                    equity_futures_notional: -50_000.0,
                    swap_notional: 25_000.0,
                    swap_fixed_rate: 0.04,
                    swap_remaining_months: 60,
                    swap_mtm,
                    liability_dollar_delta: 50_000.0,
                    liability_rho: 1_200.0,
                    equity_futures_pnl: cash_pnl,
                    swap_carry_pnl: 0.0,
                    swap_mtm_change: swap_mtm,
                    hedge_gross_pnl: cash_pnl + swap_mtm,
                    transaction_costs: 10.0,
                    roll_costs: 5.0,
                    hedge_net_pnl: cash_pnl + swap_mtm - 15.0,
                    hedge_realized_cash_pnl: cash_pnl,
                    reserve_change: 0.0,
                    net_guarantee_claims_paid: 0.0,
                    economic_liability_change: 0.0,
                    basis_risk_residual: 25.0,
                }))
            };

            let mut m0 = MonthlyBlockResult {
                month: 0,
                credited_rate: 0.0,
                earned_rate: 0.0,
                cash_flows: BlockCashFlows::default(),
                ending_asset_portfolio: AssetPortfolio::new(100_000.0),
                total_account_value: 100_000.0,
                total_reserves: HashMap::from([("best_estimate".into(), 110_000.0)]),
                reserve_movements: Default::default(),
                total_policy_loans: 0.0,
                total_face_amount: 100_000.0,
                total_surrender_value: 100_000.0,
                total_guaranteed_cash_value: 0.0,
                total_side_fund: 0.0,
                total_side_fund_owed: 0.0,
                par_wl: Default::default(),
                by_product: Default::default(),
                policy_count: 1,
                total_eom_inforce: 1.0,
                realized_gains: 0.0,
                va_greeks: None,
                ul_greeks: None,
                hedge_attribution: mk_attr(0, 0.0, 0.0),
                reinsurance: None,
            };
            let mut m12 = m0.clone();
            m12.month = 12;
            m12.total_reserves = HashMap::from([("best_estimate".into(), terminal_reserve)]);
            m12.hedge_attribution = mk_attr(12, cash_pnl_m12, 400.0);
            // Month-0 has zero transaction/roll costs here so closed-form PV concentrates at m=12.
            m0.hedge_attribution.as_mut().unwrap().transaction_costs = 0.0;
            m0.hedge_attribution.as_mut().unwrap().roll_costs = 0.0;

            AlmRunResult {
                block_results: HashMap::from([("VA_BLK".into(), vec![m0, m12])]),
                elapsed: std::time::Duration::from_millis(1),
                reconcile_elapsed: std::time::Duration::ZERO,
                reserve_elapsed: std::time::Duration::ZERO,
                reserve_timing_split: Default::default(),
                block_month_elapsed: std::time::Duration::ZERO,
                liability_step_elapsed: std::time::Duration::ZERO,
                assurance_capture_elapsed: std::time::Duration::ZERO,
                reconciliation_elapsed: std::time::Duration::ZERO,
                diagnostics: Vec::new(),
                diagnostic_summary: Default::default(),
                executed_krd_method: None,
                krd_optimization: Default::default(),
                hedge_summary: Default::default(),
                reinsurance_summary: Default::default(),
                population_observations: Vec::new(),
                population_verification: None,
                contract_value_observations: Vec::new(),
                contract_value_verification: None,
                reinsurance_observations: Vec::new(),
                reinsurance_verification: None,
                reserve_coverage_verification: None,
                asset_verification: None,
                gpu_routing: None,
                gpu_routing_unavailable: false,
                assurance_timing: Default::default(),
                monthly_diagnostic_counts: Default::default(),
                audit_expected_reserve_units: Vec::new(),
                audit_produced_reserve_observations: Vec::new(),
            }
        };

        // Distinct non-sequential scenario IDs with sharply different risk-free curves:
        // scenario 3 -> 1%, scenario 8 -> 12%, scenario 21 -> 24%.
        let mk_scen = |id: u32, rf: f64| GeneratedScenario {
            scenario_index: id,
            months: (0..=12).map(|m| make_generated_month(m, rf)).collect(),
        };
        let scenarios = vec![mk_scen(3, 0.01), mk_scen(8, 0.12), mk_scen(21, 0.24)];

        // Complete scenarios OUT OF ORDER: [21, 3, 8].
        let out_of_order = vec![
            (21, make_hedged_alm(130_000.0, 2_000.0)),
            (3, make_hedged_alm(130_000.0, 2_000.0)),
            (8, make_hedged_alm(130_000.0, 2_000.0)),
        ];
        let summaries = ScenarioRunner::reduce_completed_outcomes(
            &scenarios,
            Some("best_estimate"),
            out_of_order,
        )
        .expect("exact 1-to-1 out-of-order scenario IDs must succeed");

        assert_eq!(
            summaries
                .iter()
                .map(|s| s.scenario_index)
                .collect::<Vec<_>>(),
            vec![3, 8, 21],
            "summaries must finalize in canonical scenario order"
        );

        // Verify each summary used ITS OWN scenario's discount factor exp(-rf * 12 / 12) = exp(-rf)
        // against closed-form analytical PV AND single-scenario reduction bit-identity.
        for (summary, &(expected_id, rf)) in
            summaries
                .iter()
                .zip(&[(3u32, 0.01_f64), (8, 0.12), (21, 0.24)])
        {
            assert_eq!(summary.scenario_index, expected_id);
            let ho = summary.hedge_outcome.expect("hedge_outcome present");
            // Guarantee reserve at m=12: L_12 = 130_000 - 100_000 = 30_000.
            // DF(12): outer_rf_rates has 13 entries (m=0..=12); df_at(12) multiplies k=0..12 (12 steps) = exp(-rf).
            let df_12 = (-rf).exp();
            let expected_unhedged = df_12 * 30_000.0;
            // Net hedge cash flow at m=12: 2_000 - 10 - 5 = 1_985; terminal_swap_mtm = 400.
            let expected_hedged = expected_unhedged - df_12 * 1_985.0 - df_12 * 400.0;
            assert!(
                (ho.unhedged_guarantee_cost_pv - expected_unhedged).abs() < 1e-9,
                "scenario {expected_id}: expected unhedged PV {expected_unhedged}, got {}",
                ho.unhedged_guarantee_cost_pv
            );
            assert!(
                (ho.hedged_guarantee_cost_pv - expected_hedged).abs() < 1e-9,
                "scenario {expected_id}: expected hedged PV {expected_hedged}, got {}",
                ho.hedged_guarantee_cost_pv
            );

            let single = ScenarioRunner::reduce_completed_outcomes(
                &[mk_scen(expected_id, rf)],
                Some("best_estimate"),
                [(expected_id, make_hedged_alm(130_000.0, 2_000.0))],
            )
            .unwrap();
            assert_eq!(
                ho.unhedged_guarantee_cost_pv.to_bits(),
                single[0]
                    .hedge_outcome
                    .unwrap()
                    .unhedged_guarantee_cost_pv
                    .to_bits()
            );
            assert_eq!(
                ho.hedged_guarantee_cost_pv.to_bits(),
                single[0]
                    .hedge_outcome
                    .unwrap()
                    .hedged_guarantee_cost_pv
                    .to_bits()
            );
        }

        // Dropped scenario ID (missing 8) must fail loudly.
        let dropped_err = ScenarioRunner::reduce_completed_outcomes(
            &scenarios,
            Some("best_estimate"),
            [
                (21, make_hedged_alm(130_000.0, 2_000.0)),
                (3, make_hedged_alm(130_000.0, 2_000.0)),
            ],
        )
        .expect_err("dropped scenario_index 8 must fail");
        assert!(dropped_err.contains("8"), "got: {dropped_err}");

        // Duplicated completed scenario ID (3 twice) must fail loudly.
        let dup_out_err = ScenarioRunner::reduce_completed_outcomes(
            &scenarios,
            Some("best_estimate"),
            [
                (21, make_hedged_alm(130_000.0, 2_000.0)),
                (3, make_hedged_alm(130_000.0, 2_000.0)),
                (3, make_hedged_alm(130_000.0, 2_000.0)),
            ],
        )
        .expect_err("duplicate completed scenario_index 3 must fail");
        assert!(
            dup_out_err.contains("duplicate completed outcome for scenario_index 3"),
            "got: {dup_out_err}"
        );

        // Unexpected scenario ID (99 not in expected set) must fail loudly.
        let unexpected_err = ScenarioRunner::reduce_completed_outcomes(
            &scenarios,
            Some("best_estimate"),
            [
                (21, make_hedged_alm(130_000.0, 2_000.0)),
                (3, make_hedged_alm(130_000.0, 2_000.0)),
                (99, make_hedged_alm(130_000.0, 2_000.0)),
            ],
        )
        .expect_err("unexpected scenario_index 99 must fail");
        assert!(unexpected_err.contains("99"), "got: {unexpected_err}");

        // Duplicate scenario_index in input scenario set must fail at preflight.
        let dup_in_err =
            ScenarioRunner::validate_unique_scenario_ids(&[mk_scen(7, 0.03), mk_scen(7, 0.04)])
                .expect_err("duplicate input scenario_index 7 must fail");
        assert!(dup_in_err.contains("7"), "got: {dup_in_err}");
    }

    /// `#632` QLT Acceptance #2 (`REQ-504`):
    /// Two `ReserveCalculationFailed` diagnostics on one policy (`POL_001`) in one
    /// scenario must produce `failed_policies == 1` (one distinct affected
    /// `(policy_id, scenario_index)` pair) and `error_count == 2`, with
    /// `result_quality == ResultQuality::Incomplete`; warning-only and clean
    /// scenarios derive `CompletedWithWarnings` and `Completed` respectively.
    #[test]
    fn qlt_acceptance_2_two_reserve_errors_on_one_policy_report_one_failed_pair_and_two_errors() {
        use crate::alm::types::{AssetPortfolio, BlockCashFlows, MonthlyBlockResult};
        use crate::diagnostics::{Diagnostic, DiagnosticCategory, DiagnosticContext, Severity};
        use actuarial_math::common::ResultQuality;

        let mk_alm = |diagnostics: Vec<Diagnostic>| -> AlmRunResult {
            let m0 = MonthlyBlockResult {
                month: 0,
                credited_rate: 0.0,
                earned_rate: 0.0,
                cash_flows: BlockCashFlows::default(),
                ending_asset_portfolio: AssetPortfolio::new(100_000.0),
                total_account_value: 100_000.0,
                total_reserves: HashMap::from([("statutory".into(), 95_000.0)]),
                reserve_movements: Default::default(),
                total_policy_loans: 0.0,
                total_face_amount: 200_000.0,
                total_surrender_value: 90_000.0,
                total_guaranteed_cash_value: 0.0,
                total_side_fund: 0.0,
                total_side_fund_owed: 0.0,
                par_wl: Default::default(),
                by_product: Default::default(),
                policy_count: 2,
                total_eom_inforce: 2.0,
                realized_gains: 0.0,
                va_greeks: None,
                ul_greeks: None,
                hedge_attribution: None,
                reinsurance: None,
            };
            let diagnostic_summary =
                crate::diagnostics::DiagnosticSummary::from_diagnostics(&diagnostics);
            AlmRunResult {
                block_results: HashMap::from([("BLK_UL".into(), vec![m0])]),
                elapsed: std::time::Duration::from_millis(1),
                reconcile_elapsed: std::time::Duration::ZERO,
                reserve_elapsed: std::time::Duration::ZERO,
                reserve_timing_split: Default::default(),
                block_month_elapsed: std::time::Duration::ZERO,
                liability_step_elapsed: std::time::Duration::ZERO,
                assurance_capture_elapsed: std::time::Duration::ZERO,
                reconciliation_elapsed: std::time::Duration::ZERO,
                diagnostics,
                diagnostic_summary,
                executed_krd_method: None,
                krd_optimization: Default::default(),
                hedge_summary: Default::default(),
                reinsurance_summary: Default::default(),
                population_observations: Vec::new(),
                population_verification: None,
                contract_value_observations: Vec::new(),
                contract_value_verification: None,
                reinsurance_observations: Vec::new(),
                reinsurance_verification: None,
                reserve_coverage_verification: None,
                asset_verification: None,
                gpu_routing: None,
                gpu_routing_unavailable: false,
                assurance_timing: Default::default(),
                monthly_diagnostic_counts: Default::default(),
                audit_expected_reserve_units: Vec::new(),
                audit_produced_reserve_observations: Vec::new(),
            }
        };

        let block_policies = HashMap::from([(
            "BLK_UL".to_string(),
            vec!["POL_001".to_string(), "POL_002".to_string()],
        )]);

        // 1. Two ReserveCalculationFailed diagnostics on POL_001 in scenario 1.
        let s1 = ScenarioSummary::from_alm_result_with_context(
            1,
            mk_alm(vec![
                Diagnostic {
                    severity: Severity::Error,
                    category: DiagnosticCategory::ReserveCalculationFailed,
                    context: DiagnosticContext::alm_reserves("BLK_UL", "POL_001", 12),
                    message: "basis 'statutory' failed for POL_001 at month 12".into(),
                },
                Diagnostic {
                    severity: Severity::Error,
                    category: DiagnosticCategory::ReserveCalculationFailed,
                    context: DiagnosticContext::alm_reserves("BLK_UL", "POL_001", 12),
                    message: "basis 'gaap' failed for POL_001 at month 12".into(),
                },
            ]),
            None,
            &[],
            Some(&block_policies),
        );
        assert_eq!(s1.expected_policies, 2);
        assert_eq!(s1.failed_policies, 1);
        assert_eq!(s1.successful_policies, 1);
        assert_eq!(
            s1.failed_policy_ids,
            std::collections::BTreeSet::from(["POL_001".to_string()])
        );
        assert_eq!(s1.diagnostic_rollup.error_count, 2);
        assert_eq!(s1.diagnostic_rollup.warning_count, 0);
        assert_eq!(
            s1.diagnostic_rollup.categories["ReserveCalculationFailed"]
                .affected_policy_scenario_pairs,
            1
        );
        assert_eq!(s1.result_quality, ResultQuality::Incomplete);

        // 2. Warning-only scenario -> CompletedWithWarnings, zero failed policies.
        let s2 = ScenarioSummary::from_alm_result_with_context(
            2,
            mk_alm(vec![Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::KernelFallback,
                context: DiagnosticContext::alm_reserves("BLK_UL", "POL_002", 6),
                message: "fell back to CPU mirror".into(),
            }]),
            None,
            &[],
            Some(&block_policies),
        );
        assert_eq!(s2.failed_policies, 0);
        assert_eq!(s2.successful_policies, 2);
        assert_eq!(s2.diagnostic_rollup.warning_count, 1);
        assert_eq!(s2.diagnostic_rollup.error_count, 0);
        assert_eq!(s2.result_quality, ResultQuality::CompletedWithWarnings);

        // 3. Clean scenario -> Completed.
        let s3 = ScenarioSummary::from_alm_result_with_context(
            3,
            mk_alm(Vec::new()),
            None,
            &[],
            Some(&block_policies),
        );
        assert_eq!(s3.failed_policies, 0);
        assert_eq!(s3.successful_policies, 2);
        assert_eq!(s3.result_quality, ResultQuality::Completed);
    }

    /// `#632` QLT Acceptance #1 (`REQ-503`) through `ScenarioSummaryMatcher`:
    /// - Expected `[3, 8, 21]` receiving `[3, 8, 8]` reports BOTH `duplicate_ids == [8]`
    ///   and `missing_ids == [21]` (no fail-fast blindness on the duplicate `8`).
    /// - Failed attempt `(21, Some(1), Err(...))` followed by succeeded retry
    ///   `(21, Some(2), Ok(...))` counts `21` once (`completed_unique_count == 3`,
    ///   `retry_count == 1`, `is_exact_bijection() == true`).
    #[test]
    fn qlt_acceptance_1_matcher_reports_duplicate_8_and_missing_21_and_deduplicates_retry_of_21() {
        let mk_scen = |id: u32, rf: f64| GeneratedScenario {
            scenario_index: id,
            months: (0..=2).map(|m| make_generated_month(m, rf)).collect(),
        };
        let empty_alm = || AlmRunResult {
            block_results: HashMap::new(),
            elapsed: std::time::Duration::ZERO,
            reconcile_elapsed: std::time::Duration::ZERO,
            reserve_elapsed: std::time::Duration::ZERO,
            reserve_timing_split: Default::default(),
            block_month_elapsed: std::time::Duration::ZERO,
            liability_step_elapsed: std::time::Duration::ZERO,
            assurance_capture_elapsed: std::time::Duration::ZERO,
            reconciliation_elapsed: std::time::Duration::ZERO,
            diagnostics: Vec::new(),
            diagnostic_summary: Default::default(),
            executed_krd_method: None,
            krd_optimization: Default::default(),
            hedge_summary: Default::default(),
            reinsurance_summary: Default::default(),
            population_observations: Vec::new(),
            population_verification: None,
            contract_value_observations: Vec::new(),
            contract_value_verification: None,
            reinsurance_observations: Vec::new(),
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            gpu_routing: None,
            gpu_routing_unavailable: false,
            assurance_timing: Default::default(),
            monthly_diagnostic_counts: Default::default(),
            audit_expected_reserve_units: Vec::new(),
            audit_produced_reserve_observations: Vec::new(),
        };
        let scenarios = vec![mk_scen(3, 0.01), mk_scen(8, 0.05), mk_scen(21, 0.10)];

        // 1. Feed [3, 8, 8] against expected [3, 8, 21].
        let mut bad_matcher = ScenarioSummaryMatcher::new(&scenarios, None).unwrap();
        bad_matcher.record_outcome(3, empty_alm());
        bad_matcher.record_outcome(8, empty_alm());
        bad_matcher.record_outcome(8, empty_alm());
        let bad_err = bad_matcher
            .finish_with_coverage()
            .expect_err("[3, 8, 8] must fail exact bijection");
        assert_eq!(bad_err.coverage.expected_count, 3);
        assert_eq!(bad_err.coverage.completed_unique_count, 2);
        assert_eq!(bad_err.coverage.duplicate_ids, vec![8]);
        assert_eq!(bad_err.coverage.missing_ids, vec![21]);
        assert!(
            bad_err
                .message
                .contains("duplicate completed outcome for scenario_index 8")
        );
        assert!(bad_err.message.contains("[21]"));

        // 2. Failed attempt 1 of scenario 21 followed by succeeded retry attempt 2
        //    (plus idempotent redelivery of attempt 2) counts 21 once.
        let mut retry_matcher = ScenarioSummaryMatcher::new(&scenarios, None).unwrap();
        retry_matcher.record_attempt(21, Some(1), Err("worker node lost".into()));
        retry_matcher.record_attempt(3, Some(1), Ok(empty_alm()));
        retry_matcher.record_attempt(21, Some(2), Ok(empty_alm()));
        retry_matcher.record_attempt(21, Some(2), Ok(empty_alm())); // idempotent redelivery
        retry_matcher.record_attempt(8, Some(1), Ok(empty_alm()));
        let (summaries, ok_cov) = retry_matcher
            .finish_with_coverage()
            .expect("succeeded retry of 21 must satisfy exact bijection");
        assert!(ok_cov.is_exact_bijection());
        assert_eq!(ok_cov.completed_unique_count, 3);
        assert_eq!(ok_cov.retry_count, 1);
        assert_eq!(ok_cov.retried_ids, vec![21]);
        assert_eq!(
            summaries
                .iter()
                .map(|s| s.scenario_index)
                .collect::<Vec<_>>(),
            vec![3, 8, 21]
        );
    }

    #[test]
    fn summary_carries_reconcile_reserve_and_block_month_elapsed() {
        let alm = AlmRunResult {
            block_results: HashMap::new(),
            elapsed: std::time::Duration::from_millis(11),
            reconcile_elapsed: std::time::Duration::from_millis(23),
            reserve_elapsed: std::time::Duration::from_millis(37),
            reserve_timing_split: Default::default(),
            block_month_elapsed: std::time::Duration::from_millis(53),
            liability_step_elapsed: std::time::Duration::ZERO,
            assurance_capture_elapsed: std::time::Duration::ZERO,
            reconciliation_elapsed: std::time::Duration::ZERO,
            diagnostics: Vec::new(),
            diagnostic_summary: Default::default(),
            executed_krd_method: None,
            krd_optimization: Default::default(),
            hedge_summary: Default::default(),
            reinsurance_summary: Default::default(),
            population_observations: Vec::new(),
            population_verification: None,
            contract_value_observations: Vec::new(),
            contract_value_verification: None,
            reinsurance_observations: Vec::new(),
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            gpu_routing: None,
            gpu_routing_unavailable: false,
            assurance_timing: crate::alm::assurance_timing::AssuranceComponentTimings {
                capture_worker_elapsed: std::time::Duration::from_millis(7),
                population: crate::alm::assurance_timing::FamilyAssuranceTiming {
                    drain: crate::alm::assurance_timing::ComponentTiming {
                        wall: std::time::Duration::from_micros(600),
                        cpu: crate::alm::assurance_timing::CpuTimeSample::Measured(
                            std::time::Duration::from_micros(400),
                        ),
                    },
                    reconcile: crate::alm::assurance_timing::ComponentTiming::skipped(),
                    retained: vec![crate::alm::assurance_timing::RetainedEvidence::new(
                        "policy_month_observations",
                        3,
                    )],
                    ..Default::default()
                },
                ..Default::default()
            },
            monthly_diagnostic_counts: Default::default(),
            audit_expected_reserve_units: Vec::new(),
            audit_produced_reserve_observations: Vec::new(),
        };
        let summary = ScenarioSummary::from_alm_result(7, alm);
        assert_eq!(summary.scenario_index, 7);
        assert_eq!(
            summary.assurance_timing.capture_worker_elapsed,
            std::time::Duration::from_millis(7)
        );
        let mut merged = summary.assurance_timing.clone();
        merged.merge(&summary.assurance_timing);
        assert_eq!(
            merged.capture_worker_elapsed,
            std::time::Duration::from_millis(14)
        );
        assert_eq!(merged.population.drain.wall_ms(), 1);
        assert_eq!(merged.population.retained[0].count, 6);
        assert_eq!(summary.elapsed, std::time::Duration::from_millis(11));
        assert_eq!(
            summary.reconcile_elapsed,
            std::time::Duration::from_millis(23)
        );
        assert_eq!(
            summary.reserve_elapsed,
            std::time::Duration::from_millis(37)
        );
        assert_eq!(
            summary.block_month_elapsed,
            std::time::Duration::from_millis(53)
        );
    }

    #[test]
    fn scenario_summary_parallel_drop_matches_serial_summary() {
        let make_alm = || AlmRunResult {
            block_results: HashMap::new(),
            elapsed: std::time::Duration::from_millis(11),
            reconcile_elapsed: std::time::Duration::from_millis(23),
            reserve_elapsed: std::time::Duration::from_millis(37),
            reserve_timing_split: Default::default(),
            block_month_elapsed: std::time::Duration::from_millis(53),
            liability_step_elapsed: std::time::Duration::ZERO,
            assurance_capture_elapsed: std::time::Duration::ZERO,
            reconciliation_elapsed: std::time::Duration::ZERO,
            diagnostics: Vec::new(),
            diagnostic_summary: crate::diagnostics::DiagnosticSummary::default(),
            executed_krd_method: None,
            krd_optimization: std::collections::BTreeMap::new(),
            hedge_summary: std::collections::BTreeMap::new(),
            reinsurance_summary: std::collections::BTreeMap::new(),
            population_observations: vec![
                actuarial_math::common::PolicyMonthPopulationObservation {
                    scenario_id: 7,
                    block_id: "BLK".into(),
                    month: 1,
                    policy_id: "P1".into(),
                    product_family: "ul".into(),
                    timing: actuarial_math::common::DecrementTiming::DeathBeforeLapse,
                    is_anniversary: false,
                    is_issue_month: true,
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
                    post_exit_cash_flow_kind: actuarial_math::common::PostExitCashFlowKind::None,
                    post_exit_active_flow_amount: 0.0,
                };
                256
            ],
            population_verification: None,
            contract_value_observations: vec![
                    actuarial_math::common::PolicyMonthContractValueObservation {
                        scenario_id: 7,
                        block_id: "BLK".into(),
                        month: 1,
                        policy_id: "P1".into(),
                        product_family:
                            actuarial_math::common::ContractValueProductFamily::UniversalLife,
                        is_exited: false,
                        eom_inforce: 1.0,
                        accounts: Vec::new(),
                        loan: None,
                        guarantees: Vec::new(),
                        lapse_prevention: None,
                        transfers: Vec::new(),
                        expected_presence: None,
                    };
                    256
                ],
            contract_value_verification: None,
            reinsurance_observations: vec![
                actuarial_math::common::PolicyMonthReinsuranceObservation::default();
                64
            ],
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            gpu_routing: None,
            gpu_routing_unavailable: false,
            assurance_timing: crate::alm::assurance_timing::AssuranceComponentTimings {
                capture_worker_elapsed: std::time::Duration::from_millis(7),
                population: crate::alm::assurance_timing::FamilyAssuranceTiming {
                    drain: crate::alm::assurance_timing::ComponentTiming {
                        wall: std::time::Duration::from_micros(600),
                        cpu: crate::alm::assurance_timing::CpuTimeSample::Measured(
                            std::time::Duration::from_micros(400),
                        ),
                    },
                    reconcile: crate::alm::assurance_timing::ComponentTiming::skipped(),
                    retained: vec![crate::alm::assurance_timing::RetainedEvidence::new(
                        "policy_month_observations",
                        256,
                    )],
                    ..Default::default()
                },
                ..Default::default()
            },
            monthly_diagnostic_counts: Default::default(),
            audit_expected_reserve_units: Vec::new(),
            audit_produced_reserve_observations: Vec::new(),
        };
        let scenarios = vec![GeneratedScenario {
            scenario_index: 7,
            months: Vec::new(),
        }];
        let mut serial = ScenarioSummaryMatcher::new(&scenarios, None)
            .unwrap()
            .with_parallel_drop(false);
        let mut parallel = ScenarioSummaryMatcher::new(&scenarios, None)
            .unwrap()
            .with_parallel_drop(true);
        serial.record_outcome(7, make_alm());
        parallel.record_outcome(7, make_alm());
        let s = serial.finish().unwrap().pop().unwrap();
        let p = parallel.finish().unwrap().pop().unwrap();
        assert_eq!(s.scenario_index, p.scenario_index);
        assert_eq!(s.elapsed, p.elapsed);
        assert_eq!(s.reconcile_elapsed, p.reconcile_elapsed);
        assert_eq!(s.assurance_timing, p.assurance_timing);
        assert_eq!(s.result_quality, p.result_quality);
    }
}
