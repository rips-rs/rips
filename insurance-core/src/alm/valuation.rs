//! Unified Phase-5 valuation coordinator across month-0 inception and marched
//! months (`#628` Track 3B, `spec/alm-extension-boundaries` `REQ-301..302`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::NaiveDate;
use flexible_engine::{FlexibleAssumptions, InnerLoopConfig};

use crate::diagnostics::DiagnosticCollector;

use super::asset_model::AssetModel;
use super::block_product::accumulate_account_value_liability;
use super::credited_rate::CreditedRateStrategy;
use super::events::{AlmEvent, AlmEventDispatcher, AlmEventKind};
use super::inner_loop::ReserveComputeContext;
use super::inner_loop_init::InnerLoopInitializer;
use super::types::{
    BlockState, EconomicScenario, MonthlyEconomicData, ParWlBlockTotals, ReserveMovement,
    UlBlockGreeks, VaBlockGreeks,
};
use super::{AlmOrchestrator, reinsurance};

/// Run-scoped Phase-5 valuation coordinator shared by month-0 inception and
/// marched months `1..=N` (`REQ-301`).
pub struct ValuationCoordinator<'a, 'o> {
    pub orchestrator: &'o AlmOrchestrator,
    pub inner_loop_configs: Option<&'o HashMap<String, InnerLoopConfig<'a>>>,
    pub inner_loop_initializers: Option<&'o HashMap<String, Box<dyn InnerLoopInitializer>>>,
    pub assumptions_by_product: &'o HashMap<String, FlexibleAssumptions<'a>>,
    pub credited_rate_strategies: Option<&'o HashMap<String, Box<dyn CreditedRateStrategy>>>,
}

/// Per-block, per-month Phase-5 valuation request (`REQ-301`).
pub struct BlockValuationRequest<'a, 'b> {
    pub block: &'b mut BlockState,
    pub block_id: &'b str,
    pub month: u32,
    pub valuation_date: NaiveDate,
    pub credited_rate: f64,
    pub parallel_policies: bool,
    pub econ: &'a MonthlyEconomicData,
    pub economic_scenario: &'a EconomicScenario,
    pub asset_model: Option<&'a dyn AssetModel>,
    pub existing_reinsurance: Option<Box<actuarial_math::reinsurance::MonthlyBlockReinsurance>>,
    pub emit_reserves_event: bool,
}

/// Unified Phase-5 valuation result consumed by month-0 inception and Phase-6
/// marched-month assembly (`REQ-301`).
#[derive(Debug)]
pub struct BlockValuationOutcome {
    pub total_reserves: HashMap<String, f64>,
    pub reserve_movements: HashMap<String, ReserveMovement>,
    pub par_wl_levels: ParWlBlockTotals,
    pub monthly_reinsurance: Option<Box<actuarial_math::reinsurance::MonthlyBlockReinsurance>>,
    pub reinsurance_credits_by_treaty: BTreeMap<String, HashMap<String, f64>>,
    pub reinsurance_observations: Vec<actuarial_math::common::PolicyMonthReinsuranceObservation>,
    pub reinsurance_roster: Vec<actuarial_math::common::ReinsuranceCoveredObservation>,
    pub va_greeks: Option<HashMap<String, VaBlockGreeks>>,
    pub ul_greeks: Option<HashMap<String, UlBlockGreeks>>,
    pub(super) reserve_coverage: Option<super::reserve_coverage::ReserveCoverageCapture>,
}

impl<'a, 'o> ValuationCoordinator<'a, 'o> {
    /// Canonical 7-step Phase-5 valuation sequence shared across `month == 0`
    /// and `month >= 1` (`REQ-301`, `REQ-302`).
    pub fn evaluate_block_month(
        &self,
        req: BlockValuationRequest<'_, '_>,
        collector: &DiagnosticCollector,
        dispatcher: &AlmEventDispatcher,
    ) -> BlockValuationOutcome {
        let orch = self.orchestrator;
        let BlockValuationRequest {
            block,
            block_id,
            month,
            valuation_date,
            credited_rate,
            parallel_policies,
            econ,
            economic_scenario,
            asset_model,
            existing_reinsurance,
            emit_reserves_event,
        } = req;

        let scenario = orch.scenario_state();
        let block_month_dates: Option<Arc<BTreeMap<u32, NaiveDate>>> = match scenario.lock_evidence(
            &scenario.reserve_month_dates,
            super::run_state::AlmEvidence::ReserveMonthDates,
        ) {
            Ok(mut by_block) => {
                let dates = by_block.entry(block_id.to_string()).or_default();
                #[cfg(test)]
                if Arc::strong_count(dates) > 1 {
                    scenario
                        .reserve_month_dates_full_clones
                        .fetch_add(1, Ordering::Relaxed);
                }
                Arc::make_mut(dates).insert(month, valuation_date);
                let snap = Arc::clone(dates);
                #[cfg(test)]
                scenario
                    .reserve_month_dates_ptrs
                    .lock()
                    .expect("reserve_month_dates_ptrs lock poisoned")
                    .entry(block_id.to_string())
                    .or_default()
                    .push(Arc::as_ptr(&snap) as usize);
                Some(snap)
            }
            Err(err) => {
                scenario.record_evidence_poison(
                    collector,
                    &err,
                    super::run_state::AlmEvidence::ReserveMonthDates,
                    block_id,
                    month,
                );
                None
            }
        };

        // 1 & 2. Inner-loop firing/carry, duration & KRD publication, and duration-gap diagnostics.
        let mut reserve_observations =
            super::reserve_coverage::Phase5ReserveObs::empty_for(orch.reconciliation_mode);
        let mut dispatched_ids = std::collections::HashSet::new();
        let (mut total_reserves, mut reins_credits_by_treaty, reserve_movements) =
            if let Some(configs) = self.inner_loop_configs {
                let firing_started = std::time::Instant::now();
                let outcome = {
                    let reserve_ctx = ReserveComputeContext {
                        econ,
                        economic_scenario,
                        asset_portfolio: &block.asset_portfolio,
                        credited_rate_history: &block.credited_rate_history,
                        earned_rate_history: &block.earned_rate_history,
                        current_credited_rate: credited_rate,
                        initializers: self.inner_loop_initializers,
                        assumptions_by_product: self.assumptions_by_product,
                        credited_rate_strategies: self.credited_rate_strategies,
                    };
                    if parallel_policies {
                        orch.compute_block_reserves_parallel(
                            &block.policies,
                            month,
                            valuation_date,
                            configs,
                            block_id,
                            collector,
                            &reserve_ctx,
                        )
                    } else {
                        orch.compute_block_reserves(
                            &block.policies,
                            month,
                            valuation_date,
                            configs,
                            block_id,
                            collector,
                            &reserve_ctx,
                        )
                    }
                };
                let elapsed_nanos = firing_started.elapsed().as_nanos() as u64;
                let scenario = orch.scenario_state();
                scenario
                    .reserve_nanos
                    .fetch_add(elapsed_nanos, Ordering::Relaxed);
                let bucket = match outcome.interval_kind {
                    super::inner_loop::ReserveIntervalKind::Firing => {
                        &scenario.reserve_firing_nanos
                    }
                    super::inner_loop::ReserveIntervalKind::Carry => &scenario.reserve_carry_nanos,
                    super::inner_loop::ReserveIntervalKind::NoWork => {
                        &scenario.reserve_no_work_nanos
                    }
                };
                bucket.fetch_add(elapsed_nanos, Ordering::Relaxed);
                if let Some(d) = outcome.liability_duration {
                    block.asset_portfolio.liability_duration = Some(d);
                }
                if let Some(env) = outcome
                    .liability_measures
                    .key_rate_envelope
                    .clone()
                    .or_else(|| orch.peek_va_krd_envelope(block_id, month, &block.policies))
                {
                    block.asset_portfolio.liability_key_rate = Some(Box::new(env));
                }
                if let Some(model) = asset_model {
                    orch.emit_duration_gaps(
                        block,
                        econ,
                        model,
                        collector,
                        block_id,
                        outcome.liability_measures,
                    );
                }
                reserve_observations = outcome.reserve_observations;
                dispatched_ids = outcome.dispatched_ids;
                (
                    outcome.reserves,
                    outcome.reinsurance_credits_by_treaty,
                    outcome.movements,
                )
            } else {
                (HashMap::new(), BTreeMap::new(), HashMap::new())
            };

        if let super::reserve_coverage::Phase5ReserveObs::Full(ref mut obs_vec) =
            reserve_observations
        {
            for obs in obs_vec {
                if obs.source_date.is_none() {
                    obs.source_date = obs
                        .source_month
                        .and_then(|m| block_month_dates.as_ref()?.get(&m).copied());
                }
            }
        }

        // 3. Fixed, ISWL, and Par WL statutory reserve schedules.
        let par_wl_levels = orch.add_fixed_reserves(&block.policies, &mut total_reserves);

        // 4. Reinsurance fixed-schedule reserve credits & month-0 vs. marched-month settlement.
        let mut monthly_reinsurance = existing_reinsurance;
        let mut reinsurance_observations = Vec::new();
        let mut reinsurance_roster = Vec::new();
        if let Some(reins) = orch.active_reinsurance() {
            reinsurance::accumulate_fixed_reinsurance_credits(
                &orch.fixed_reserves,
                &block.policies,
                reins,
                valuation_date,
                &mut reins_credits_by_treaty,
            );
            if month == 0 {
                monthly_reinsurance = reinsurance::apply_month0_opening_transfer(
                    reins,
                    &reins_credits_by_treaty,
                    &mut block.asset_portfolio,
                );
            } else {
                let reserve_credit = reinsurance::sum_reserve_credits(&reins_credits_by_treaty);
                if !reserve_credit.is_empty() {
                    if let Some(ref mut mr) = monthly_reinsurance {
                        mr.reserve_credit = reserve_credit;
                    } else {
                        monthly_reinsurance = Some(Box::new(
                            actuarial_math::reinsurance::MonthlyBlockReinsurance {
                                by_treaty: BTreeMap::new(),
                                reserve_credit,
                                net_ceded_cash_flow: 0.0,
                            },
                        ));
                    }
                }
            }
            let sid = orch.current_outer_scenario_index() as usize;
            reinsurance_roster = super::reinsurance_reconciliation::settlement_roster_for_month(
                sid,
                block_id,
                month,
                monthly_reinsurance.as_deref(),
                &reins_credits_by_treaty,
            );
            reinsurance_observations =
                super::reinsurance_reconciliation::observe_treaty_month_settlement(
                    sid,
                    block_id,
                    month,
                    reins,
                    monthly_reinsurance.as_deref(),
                    &reins_credits_by_treaty,
                );
        }

        // 5. Deferred-annuity account-value liability.
        accumulate_account_value_liability(&orch.products, &block.policies, &mut total_reserves);

        // 6. Block-level reserve adjustments co-firing whenever formulaic reserves are present.
        if !total_reserves.is_empty()
            && let Some(adj) = orch.block_adjustments.get(&block.block_id)
        {
            for ra in &adj.reserve_adjustments {
                let amount = ra.amount_at(month);
                if amount != 0.0 {
                    total_reserves.insert(ra.name.clone(), amount);
                }
            }
        }

        if emit_reserves_event
            && !total_reserves.is_empty()
            && dispatcher.wants(AlmEventKind::ReservesComputed)
        {
            dispatcher.emit(&AlmEvent::ReservesComputed {
                block_id: block_id.to_string(),
                month,
                reserves: total_reserves.clone(),
            });
        }

        // 7. Drain per-block VA and UL AD Greeks recorded during the firing.
        let va_greeks = orch.take_va_block_greeks(block_id, month);
        let ul_greeks = orch.take_ul_block_greeks(block_id, month);

        let reserve_coverage = block_month_dates
            .as_ref()
            .filter(|_| !scenario.is_tainted(super::run_state::AlmEvidence::ReserveMonthDates))
            .map(|dates| {
                let capture_started = std::time::Instant::now();
                let scenario_id = orch.current_outer_scenario_index() as usize;
                let cap = match reserve_observations {
                    super::reserve_coverage::Phase5ReserveObs::Full(obs) => {
                        super::reserve_coverage::ReserveCoverageCapture::Batch(
                            super::reserve_coverage::capture_block_month_reserve_coverage(
                                scenario_id,
                                block_id,
                                month,
                                valuation_date,
                                &block.policies,
                                orch,
                                self.inner_loop_configs,
                                econ,
                                obs,
                                &dispatched_ids,
                                &total_reserves,
                                dates.as_ref(),
                                parallel_policies,
                            ),
                        )
                    }
                    super::reserve_coverage::Phase5ReserveObs::Compact(obs) => {
                        super::reserve_coverage::ReserveCoverageCapture::Inline(
                            super::reserve_coverage::capture_block_month_reserve_coverage_inline(
                                scenario_id,
                                block_id,
                                month,
                                valuation_date,
                                &block.policies,
                                orch,
                                self.inner_loop_configs,
                                econ,
                                obs,
                                &dispatched_ids,
                                &total_reserves,
                                dates.as_ref(),
                                parallel_policies,
                            ),
                        )
                    }
                };
                super::run_state::add_elapsed(
                    &orch.scenario_state().assurance_capture_nanos,
                    capture_started,
                );
                cap
            });

        BlockValuationOutcome {
            total_reserves,
            reserve_movements,
            par_wl_levels,
            monthly_reinsurance,
            reinsurance_credits_by_treaty: reins_credits_by_treaty,
            reinsurance_observations,
            reinsurance_roster,
            va_greeks,
            ul_greeks,
            reserve_coverage,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::{Arc, Mutex};

    use actuarial_math::annuity::{DeferredAnnuityTemplate, FixedAnnuityTemplate};
    use actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState;
    use chrono::NaiveDate;
    use flexible_engine::{PolicyOverrides, PolicyState};

    use crate::alm::block_adjustments::{BlockAdjustments, ReserveAdjustment, ScheduleEntry};
    use crate::alm::events::{AlmEvent, AlmEventHandler, AlmEventKind};
    use crate::alm::types::{
        AssetPortfolio, BlockState, ContractState, EconomicScenario, MonthlyEconomicData,
        PolicyStateEntry,
    };
    use crate::alm::{
        ACCOUNT_VALUE_BASIS, AlmOrchestrator, BlockProduct, BlockValuationRequest,
        DeferredAnnuityBlockProduct, ValuationCoordinator,
    };
    use crate::diagnostics::DiagnosticCollector;

    struct ReservesCounter(Mutex<Vec<u32>>);
    impl AlmEventHandler for ReservesCounter {
        fn wants(&self, kind: AlmEventKind) -> bool {
            kind == AlmEventKind::ReservesComputed
        }
        fn on_event(&self, event: &AlmEvent) {
            if let AlmEvent::ReservesComputed { month, .. } = event {
                self.0.lock().unwrap().push(*month);
            }
        }
    }

    #[test]
    fn valuation_coordinator_unifies_month0_and_marched_months_consistently() {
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
        let mut orch = AlmOrchestrator::new(HashMap::from([(
            "myga_k".into(),
            Arc::new(BlockProduct::DeferredAnnuity(da)),
        )]));
        let counter = Arc::new(ReservesCounter(Mutex::new(Vec::new())));
        orch.add_event_handler(counter.clone());
        orch.set_block_adjustments(HashMap::from([(
            "b1".into(),
            BlockAdjustments {
                expense_adjustments: Vec::new(),
                reserve_adjustments: vec![ReserveAdjustment {
                    name: "aat_addon".into(),
                    schedule: vec![ScheduleEntry {
                        month: 0,
                        amount: 500.0,
                    }],
                }],
            },
        )]));

        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut block = BlockState {
            block_id: "b1".into(),
            policies: vec![PolicyStateEntry {
                policy_id: "P1".into(),
                product_id: "MYGA".into(),
                product_key: "myga_k".into(),
                issue_date: start,
                state: PolicyState::with_details(25_000.0, 0.0, 55),
                overrides: PolicyOverrides {
                    face_amount: 0.0,
                    annual_premium: 25_000.0,
                    premium_mode: None,
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::DeferredAnnuity {
                    state: DeferredAnnuityState {
                        account_value: 25_000.0,
                        ..Default::default()
                    },
                },
            }],
            asset_portfolio: AssetPortfolio::new(25_000.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };

        let econ0 = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.0),
        };
        let scen = EconomicScenario {
            months: vec![econ0.clone(), MonthlyEconomicData { month: 1, ..econ0 }],
        };
        let empty = HashMap::new();
        let coord = ValuationCoordinator {
            orchestrator: &orch,
            inner_loop_configs: None,
            inner_loop_initializers: None,
            assumptions_by_product: &empty,
            credited_rate_strategies: None,
        };
        let coll = DiagnosticCollector::new();

        for (month, date, emit) in [
            (0, start, false),
            (1, NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(), true),
        ] {
            let out = coord.evaluate_block_month(
                BlockValuationRequest {
                    block: &mut block,
                    block_id: "b1",
                    month,
                    valuation_date: date,
                    credited_rate: 0.04,
                    parallel_policies: false,
                    econ: &scen.months[month as usize],
                    economic_scenario: &scen,
                    asset_model: None,
                    existing_reinsurance: None,
                    emit_reserves_event: emit,
                },
                &coll,
                &orch.event_dispatcher,
            );
            assert_eq!(out.total_reserves[ACCOUNT_VALUE_BASIS], 25_000.0);
            assert_eq!(out.total_reserves["aat_addon"], 500.0);
        }
        assert_eq!(*counter.0.lock().unwrap(), vec![1]);
    }

    #[test]
    fn valuation_coordinator_separates_month0_opening_transfer_from_marched_reserve_credit() {
        use crate::alm::{FixedBlockProduct, FixedReserveSchedule};
        use actuarial_math::fixed::{FixedProductTemplate, NetLevelReserves};
        use actuarial_math::reinsurance::ReinsuranceConfig;

        let wl = FixedBlockProduct {
            product_code: "WL_CO".into(),
            issue_age: 40,
            template: FixedProductTemplate::WholeLife {
                premium_years: 60,
                cash_value_factors: None,
                loan: None,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let reins: ReinsuranceConfig = toml::from_str(
            "[[treaties]]\ntreaty_type = \"coinsurance\"\ntreaty_id = \"CO_30\"\n\
             ceded_percentage = 0.30\ncommission_rate = 0.10\neffective_date = \"2025-01-01\"\n\
             [[assignments]]\ntreaty_id = \"CO_30\"\nproduct_codes = [\"WL_CO\"]\n",
        )
        .unwrap();
        let mut orch = AlmOrchestrator::new(HashMap::from([(
            "WL_CO".into(),
            Arc::new(BlockProduct::Fixed(wl)),
        )]))
        .with_reinsurance(reins)
        .unwrap();
        orch.fixed_reserves.insert(
            "WL_CO".into(),
            Arc::new(FixedReserveSchedule {
                basis: "statutory".into(),
                reserves: NetLevelReserves {
                    net_premium: 0.015,
                    terminal: vec![0.0, 0.12, 0.24],
                },
            }),
        );

        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut st = PolicyState::with_details(0.0, 100_000.0, 40);
        st.policy_month = 13; // 12 months completed => per_unit = 0.12, gross = 12,000
        let mut block = BlockState {
            block_id: "wl_b".into(),
            policies: vec![PolicyStateEntry {
                policy_id: "W1".into(),
                product_id: "WL_CO".into(),
                product_key: "WL_CO".into(),
                issue_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                state: st,
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 1_500.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::None,
            }],
            asset_portfolio: AssetPortfolio::new(20_000.0),
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        };
        let econ0 = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.0,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        };
        let scen = EconomicScenario {
            months: vec![econ0.clone(), MonthlyEconomicData { month: 1, ..econ0 }],
        };
        let empty = HashMap::new();
        let coord = ValuationCoordinator {
            orchestrator: &orch,
            inner_loop_configs: None,
            inner_loop_initializers: None,
            assumptions_by_product: &empty,
            credited_rate_strategies: None,
        };
        let coll = DiagnosticCollector::new();

        let m0 = coord.evaluate_block_month(
            BlockValuationRequest {
                block: &mut block,
                block_id: "wl_b",
                month: 0,
                valuation_date: start,
                credited_rate: 0.0,
                parallel_policies: false,
                econ: &scen.months[0],
                economic_scenario: &scen,
                asset_model: None,
                existing_reinsurance: None,
                emit_reserves_event: false,
            },
            &coll,
            &orch.event_dispatcher,
        );
        assert!((m0.total_reserves["statutory"] - 12_000.0).abs() < 1e-9);
        let mr0 = m0.monthly_reinsurance.expect("month-0 opening transfer");
        assert!((mr0.reserve_credit["statutory"] - 3_600.0).abs() < 1e-9);
        assert!((mr0.net_ceded_cash_flow - (-3_240.0)).abs() < 1e-9);
        assert!((block.asset_portfolio.cash - 16_760.0).abs() < 1e-9);

        // Advance to 24 completed months (policy_month = 25 => gross = 24,000, credit = 7,200);
        // marched month stamps reserve_credit without repeating opening portfolio cash transfer.
        block.policies[0].state.policy_month = 25;
        let m1 = coord.evaluate_block_month(
            BlockValuationRequest {
                block: &mut block,
                block_id: "wl_b",
                month: 1,
                valuation_date: NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(),
                credited_rate: 0.0,
                parallel_policies: false,
                econ: &scen.months[1],
                economic_scenario: &scen,
                asset_model: None,
                existing_reinsurance: None,
                emit_reserves_event: true,
            },
            &coll,
            &orch.event_dispatcher,
        );
        assert!((m1.total_reserves["statutory"] - 24_000.0).abs() < 1e-9);
        let mr1 = m1.monthly_reinsurance.expect("marched reserve credit");
        assert!((mr1.reserve_credit["statutory"] - 7_200.0).abs() < 1e-9);
        assert_eq!(mr1.net_ceded_cash_flow, 0.0);
        assert!((block.asset_portfolio.cash - 16_760.0).abs() < 1e-9);
    }

    #[test]
    fn reserve_month_dates_360_months_never_full_clone_map() {
        use crate::alm::asset_model::SimpleAssetModel;
        use crate::alm::credited_rate::PriorMonthEarned;
        use crate::alm::tests::test_mortality;
        use crate::alm::types::{AssetPortfolio, BlockState, PolicyStateEntry};
        use crate::alm::{AlmRunConfig, BlockProduct, CreditedRateStrategy};
        use actuarial_math::common::ExpectedReserveKind;
        use chrono::Months;
        use flexible_engine::{
            FlexibleAssumptions, InnerLoopConfig, InnerLoopFrequency, InnerLoopValuation,
            UniversalLifeProduct,
        };
        use std::sync::atomic::Ordering;

        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let ul = UniversalLifeProduct::new("UL_DATES", 40, 100_000.0, 1_200.0);
        let policies: Vec<PolicyStateEntry> = (1..=3)
            .map(|i| PolicyStateEntry {
                policy_id: format!("D{i}"),
                product_id: "UL_DATES".into(),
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
                contract: crate::alm::types::ContractState::None,
            })
            .collect();
        let mut block = BlockState {
            block_id: "BLK_DATES".into(),
            policies,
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
            HashMap::from([("BLK_DATES".into(), Box::new(PriorMonthEarned) as _)]);
        let assets: HashMap<String, Box<dyn crate::alm::AssetModel>> =
            HashMap::from([("BLK_DATES".into(), Box::new(SimpleAssetModel) as _)]);
        let m0 = MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: Some(0.0),
        };
        let econ = EconomicScenario {
            months: (0..=360)
                .map(|month| MonthlyEconomicData {
                    month,
                    ..m0.clone()
                })
                .collect(),
        };
        let cfg = AlmRunConfig {
            projection_months: 360,
            projection_start_date: start,
            economic_scenario: econ,
            seed_credited_rate: 0.04,
        };
        let orch = AlmOrchestrator::new(HashMap::from([(
            "ul_k".into(),
            Arc::new(BlockProduct::UniversalLife(ul)),
        )]))
        .with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
        let res = orch.run(
            std::slice::from_mut(&mut block),
            &cfg,
            &assets,
            &strategies,
            &assump_map,
            Some(&il_map),
            None,
        );
        assert!(
            res.reserve_coverage_verification
                .as_ref()
                .unwrap()
                .all_passed()
        );

        let st = orch.scenario_state();
        assert_eq!(
            st.reserve_month_dates_full_clones.load(Ordering::Relaxed),
            0
        );
        let ptrs = st.reserve_month_dates_ptrs.lock().unwrap();
        let blk_ptrs = &ptrs["BLK_DATES"];
        assert_eq!(blk_ptrs.len(), 361);
        assert!(blk_ptrs.iter().all(|&p| p == blk_ptrs[0]));
        let dates = st.reserve_month_dates.lock().unwrap();
        let blk_dates = &dates["BLK_DATES"];
        assert_eq!(blk_dates.len(), 361);
        for m in 0..=360u32 {
            assert_eq!(
                blk_dates[&m],
                start.checked_add_months(Months::new(m)).unwrap()
            );
        }
        let exp = orch.retained_expected_reserve_units();
        assert!(exp.iter().any(|u| {
            u.month >= 13
                && u.expected_kind == ExpectedReserveKind::ValidCarry
                && u.expected_source_month
                    .is_some_and(|sm| u.expected_source_date == Some(blk_dates[&sm]))
        }));
    }
}
