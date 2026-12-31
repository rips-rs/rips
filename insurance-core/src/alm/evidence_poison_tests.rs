//! Deterministic poisoned-mutex tests for all ten ALM assurance-evidence locks (`#764`).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use actuarial_math::common::{GpuRoutingBucket, GpuRoutingReport};
use actuarial_math::fixed::{FixedProductTemplate, NetLevelReserves};
use actuarial_math::reinsurance::ReinsuranceConfig;
use chrono::NaiveDate;
use flexible_engine::{FlexibleAssumptions, PolicyState};

use super::events::{AlmEvent, AlmEventHandler, AlmEventKind};
use super::reserve_backstops::StochasticKernelFamily;
use super::reserve_dispatch::LocalDispatcher;
use super::run_state::{AlmEvidence as E, ScenarioRunState, tests::dummy_prov};
use super::scenario_runner::ScenarioSummary;
use super::tests::{test_block, test_mortality, test_product};
use super::types::{
    AlmRunConfig, AlmRunResult, AssetPortfolio, EconomicScenario, MonthlyEconomicData,
};
use super::{
    AlmOrchestrator, AssetModel, BlockProduct, CreditedRateStrategy, FixedBlockProduct,
    FixedReserveSchedule, PriorMonthEarned, SimpleAssetModel,
};
use crate::diagnostics::{Diagnostic, DiagnosticCategory, DiagnosticCollector, Severity};

fn poison<T: Send>(m: &Mutex<T>) {
    let _ = std::thread::scope(|s| {
        s.spawn(|| {
            let _g = m.lock().unwrap();
            panic!("test poison");
        })
        .join()
    });
    assert!(m.is_poisoned());
}

fn poison_ev(st: &ScenarioRunState, ev: E) {
    match ev {
        E::PopulationObservations => poison(&st.population_observations),
        E::InlinePopulation => poison(&st.inline_population),
        E::ContractValueObservations => poison(&st.contract_value_observations),
        E::InlineContractValue => poison(&st.inline_contract_value),
        E::ReinsuranceObservations => poison(&st.reinsurance_observations),
        E::ReinsuranceRoster => poison(&st.reinsurance_roster),
        E::ReinsuranceCredits => poison(&st.reinsurance_credits_by_treaty),
        E::InlineReinsurance => poison(&st.inline_reinsurance),
        E::ReserveMonthDates => poison(&st.reserve_month_dates),
        E::ReserveCoverageCaptures => poison(&st.reserve_coverage_captures),
        E::InlineReserveCoverage => poison(&st.inline_reserve_coverage),
        E::AssetBlockTrackers => poison(&st.asset_block_trackers),
        E::AssetCaptures => poison(&st.asset_captures),
        E::StochasticReserveProvenance => poison(&st.stochastic_reserve_provenance),
        E::GpuRouting => poison(&st.gpu_routing),
    }
}

#[derive(Clone, Copy)]
enum Trigger {
    Before,
    Started(u32),
    Completed(u32),
}

struct PoisonOn(Arc<OnceLock<Arc<ScenarioRunState>>>, E, Trigger);

impl AlmEventHandler for PoisonOn {
    fn wants(&self, k: AlmEventKind) -> bool {
        matches!(
            (self.2, k),
            (Trigger::Started(_), AlmEventKind::MonthStarted)
                | (Trigger::Completed(_), AlmEventKind::MonthCompleted)
        )
    }
    fn on_event(&self, e: &AlmEvent) {
        let fire = matches!(
            (self.2, e),
            (Trigger::Started(t), AlmEvent::MonthStarted { month })
                | (Trigger::Completed(t), AlmEvent::MonthCompleted { month, .. })
                if *month == t
        );
        if fire && let Some(st) = self.0.get() {
            poison_ev(st, self.1);
        }
    }
}

fn run_case(target: Option<E>, trigger: Trigger, disp: bool) -> (AlmOrchestrator, AlmRunResult) {
    let fa = matches!(
        target,
        Some(
            E::PopulationObservations
                | E::ContractValueObservations
                | E::ReserveCoverageCaptures
                | E::ReinsuranceObservations
                | E::ReinsuranceRoster
                | E::ReinsuranceCredits
        )
    );
    run_case_opt(target, trigger, disp, fa, false)
}

fn run_case_opt(
    target: Option<E>,
    trigger: Trigger,
    disp: bool,
    force_full: bool,
    audit_first: bool,
) -> (AlmOrchestrator, AlmRunResult) {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let wl = FixedBlockProduct {
        product_code: "WL_CO".into(),
        issue_age: 35,
        template: FixedProductTemplate::WholeLife {
            premium_years: 60,
            cash_value_factors: None,
            loan: None,
        },
        characteristics: HashMap::new(),
        loan_utilization: 0.0,
    };
    let reins: ReinsuranceConfig = toml::from_str("[[treaties]]\ntreaty_type=\"coinsurance\"\ntreaty_id=\"CO_25\"\nceded_percentage=0.25\ncommission_rate=0.10\neffective_date=\"2025-01-01\"\n[[assignments]]\ntreaty_id=\"CO_25\"\nproduct_codes=[\"UL_E\",\"WL_CO\"]\n").unwrap();
    let mut orch = AlmOrchestrator::new(
        [
            (
                "UL_E".into(),
                Arc::new(BlockProduct::UniversalLife(test_product("UL_E"))),
            ),
            ("WL_CO".into(), Arc::new(BlockProduct::Fixed(wl))),
        ]
        .into(),
    )
    .with_reinsurance(reins)
    .unwrap();
    if force_full {
        orch = orch.with_reconciliation_mode(actuarial_math::common::ReconciliationMode::FullAudit);
    }
    let net_res = NetLevelReserves {
        net_premium: 0.015,
        terminal: vec![0.0, 0.12, 0.24, 0.36],
    };
    let sched = FixedReserveSchedule {
        basis: "statutory".into(),
        reserves: net_res,
    };
    orch.fixed_reserves.insert("WL_CO".into(), Arc::new(sched));
    if disp {
        orch = orch.with_reserve_dispatcher(Arc::new(LocalDispatcher::default()));
    }
    let slot = Arc::new(OnceLock::new());
    if let Some(ev) = target {
        orch.add_event_handler(Arc::new(PoisonOn(Arc::clone(&slot), ev, trigger)));
    }
    orch.begin_scenario_run();
    let st = orch.scenario_state();
    let _ = slot.set(Arc::clone(&st));
    if let (Some(ev), Trigger::Before) = (target, trigger) {
        poison_ev(&st, ev);
    }
    let months = (0..=2)
        .map(|m| MonthlyEconomicData {
            month: m,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: vec![],
            equity_return: Some(0.0),
        })
        .collect();
    let cfg = AlmRunConfig {
        projection_months: 2,
        projection_start_date: start,
        economic_scenario: EconomicScenario { months },
        seed_credited_rate: 0.04,
    };
    static MORT: OnceLock<actuarial_math::mortality::MortalityAssumptionSet> = OnceLock::new();
    let mort = MORT.get_or_init(test_mortality);
    let mut b_ul = test_block("BLK_E", "UL_E", 1);
    b_ul.asset_portfolio = AssetPortfolio::new(50_000.0);
    b_ul.policies[0].issue_date = start;
    b_ul.policies[0].state = PolicyState::with_details(10_000.0, 250_000.0, 35);
    let mut b_wl = test_block("BLK_WL", "WL_CO", 1);
    b_wl.asset_portfolio = AssetPortfolio::new(20_000.0);
    b_wl.policies[0].state = PolicyState::with_details(0.0, 250_000.0, 35);
    b_wl.policies[0].state.policy_month = 13;
    b_wl.policies[0].overrides.premium_mode = Some(12);
    if audit_first {
        orch.audit_policy_ids =
            std::collections::HashSet::from([b_ul.policies[0].policy_id.clone()]);
    }
    let mut blocks = [b_ul, b_wl];
    let assets: HashMap<String, Box<dyn AssetModel>> = ["BLK_E", "BLK_WL"]
        .map(|k| (k.into(), Box::new(SimpleAssetModel) as _))
        .into();
    let strats: HashMap<String, Box<dyn CreditedRateStrategy>> = ["BLK_E", "BLK_WL"]
        .map(|k| (k.into(), Box::new(PriorMonthEarned) as _))
        .into();
    let assump = ["UL_E", "WL_CO"]
        .map(|k| (k.into(), FlexibleAssumptions::new(mort, 0.04)))
        .into();
    let res = orch.run_with_diagnostics_inner(
        &mut blocks,
        &cfg,
        &assets,
        &strats,
        &assump,
        None,
        None,
        &DiagnosticCollector::new(),
        true,
    );
    (orch, res)
}

fn assert_crit(diags: &[Diagnostic], needle: &str, month: u32) -> Vec<String> {
    let msgs: Vec<String> = diags
        .iter()
        .filter(|d| {
            d.severity == Severity::Critical
                && d.category == DiagnosticCategory::UnexpectedCalculationResult
                && d.context.month == Some(month)
        })
        .map(|d| d.message.clone())
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains(needle)),
        "want {needle:?} m{month}, got {diags:#?}"
    );
    msgs
}

fn check_reports(r: &AlmRunResult, flags: [bool; 5]) {
    let got = [
        r.population_verification.is_some(),
        r.contract_value_verification.is_some(),
        r.reinsurance_verification.is_some(),
        r.reserve_coverage_verification.is_some(),
        r.asset_verification.is_some(),
    ];
    assert_eq!(got, flags, "{:#?}", r.diagnostics);
}

#[test]
fn healthy_and_upstream_dependency_isolation() {
    let (_o, r) = run_case(None, Trigger::Before, true);
    check_reports(&r, [true; 5]);
    assert!(r.gpu_routing.is_some() && !r.gpu_routing_unavailable);
    assert!(
        r.diagnostics
            .iter()
            .all(|d| d.severity != Severity::Critical)
    );
    for (tr, m) in [(Trigger::Before, 0), (Trigger::Started(1), 1)] {
        let (_o, r) = run_case(Some(E::ReserveMonthDates), tr, false);
        let msgs = assert_crit(&r.diagnostics, "reserve_month_dates", m);
        assert!(
            msgs.iter().all(|s| !s.contains("reserve_coverage_captures")
                && !s.contains("inline_reserve_coverage"))
        );
        check_reports(&r, [true, true, true, false, true]);
    }
    let (_o, r) = run_case(Some(E::AssetBlockTrackers), Trigger::Started(1), false);
    let msgs = assert_crit(&r.diagnostics, "asset_block_trackers", 1);
    assert!(msgs.iter().all(|s| !s.contains("asset_captures")));
    check_reports(&r, [true, true, true, true, false]);
}

#[test]
fn month_zero_marched_and_drain_only_poisoning_fail_closed() {
    let cases = [
        (
            E::PopulationObservations,
            "population_observations",
            [false, true, true, true, true],
        ),
        (
            E::InlinePopulation,
            "inline_population",
            [false, true, true, true, true],
        ),
        (
            E::ContractValueObservations,
            "contract_value_observations",
            [true, false, true, true, true],
        ),
        (
            E::InlineContractValue,
            "inline_contract_value",
            [true, false, true, true, true],
        ),
        (
            E::ReinsuranceObservations,
            "reinsurance_observations",
            [true, true, false, true, true],
        ),
        (
            E::ReinsuranceRoster,
            "reinsurance_roster",
            [true, true, false, true, true],
        ),
        (
            E::ReinsuranceCredits,
            "reinsurance_credits_by_treaty",
            [true, true, false, true, true],
        ),
        (
            E::InlineReinsurance,
            "inline_reinsurance",
            [true, true, false, true, true],
        ),
        (
            E::ReserveCoverageCaptures,
            "reserve_coverage_captures",
            [true, true, true, false, true],
        ),
        (
            E::InlineReserveCoverage,
            "inline_reserve_coverage",
            [true, true, true, false, true],
        ),
        (
            E::AssetCaptures,
            "asset_captures",
            [true, true, true, true, false],
        ),
    ];
    for (ev, name, flags) in [
        cases[1], cases[3], cases[4], cases[5], cases[6], cases[7], cases[8], cases[9],
    ] {
        let (_o, r) = run_case(Some(ev), Trigger::Before, false);
        let want_m = if matches!(ev, E::InlinePopulation | E::InlineContractValue) {
            1
        } else {
            0
        };
        assert_crit(&r.diagnostics, name, want_m);
        check_reports(&r, flags);
    }
    for (ev, name, flags) in cases {
        let (_o, r) = run_case(Some(ev), Trigger::Started(1), false);
        assert_crit(&r.diagnostics, name, 1);
        check_reports(&r, flags);
    }
    for (ev, name, flags) in cases
        .into_iter()
        .chain([(E::GpuRouting, "gpu_routing", [true; 5])])
    {
        let (_o, r) = run_case(Some(ev), Trigger::Completed(2), true);
        assert_crit(&r.diagnostics, name, 2);
        check_reports(&r, flags);
        let gr = ev == E::GpuRouting;
        assert_eq!(
            (r.gpu_routing_unavailable, r.gpu_routing.is_none()),
            (gr, gr)
        );
        let force_full = matches!(
            ev,
            E::PopulationObservations
                | E::ContractValueObservations
                | E::ReserveCoverageCaptures
                | E::ReinsuranceObservations
                | E::ReinsuranceRoster
                | E::ReinsuranceCredits
        );
        assert_eq!(
            r.population_observations.is_empty(),
            !force_full || !flags[0]
        );
        assert_eq!(
            r.contract_value_observations.is_empty(),
            !force_full || !flags[1]
        );
        assert_eq!(
            r.reinsurance_observations.is_empty(),
            !force_full || !flags[2]
        );
    }
}

#[test]
fn provenance_gpu_routing_reset_and_summary_propagate_poison() {
    let srp = "stochastic_reserve_provenance";
    let (orch, r) = run_case(
        Some(E::StochasticReserveProvenance),
        Trigger::Completed(2),
        false,
    );
    assert_crit(&r.diagnostics, srp, 2);
    assert!(
        ScenarioSummary::from_alm_result(4, r)
            .diagnostic_rollup
            .critical_count
            > 0
    );
    let (dc, c2, coll) = (
        DiagnosticCollector::new(),
        DiagnosticCollector::new(),
        DiagnosticCollector::new(),
    );
    orch.record_provenance_entries([("k".into(), dummy_prov())], &dc, "B", 1);
    assert!(orch.stochastic_reserve_provenance().is_err());
    assert!(orch.take_stochastic_reserve_provenance().is_err());
    orch.begin_scenario_run();
    assert!(orch.stochastic_reserve_provenance().unwrap().is_empty());
    orch.record_provenance_entries([("k".into(), dummy_prov())], &dc, "B", 1);
    assert_eq!(orch.take_stochastic_reserve_provenance().unwrap().len(), 1);
    orch.begin_scenario_run();
    poison_ev(&orch.scenario_state(), E::StochasticReserveProvenance);
    let mut staged = super::stochastic_dispatch::StagedDispatchCommit::default();
    staged.push_basis("s".into(), "c1".into(), 10.0, dummy_prov(), vec![], vec![]);
    staged.commit(&orch, &mut HashMap::new(), true, &c2, "RILA_BLK", 0);
    for (k, m) in [("c1", 1), ("c2", 1), ("c3", 2)] {
        orch.record_provenance_entries([(k.into(), dummy_prov())], &c2, "VA", m);
    }
    let s2 = c2.snapshot();
    assert_eq!(s2.len(), 3);
    for m in [0, 1, 2] {
        assert_crit(&s2, srp, m);
    }
    let (_on, rn) = run_case(Some(E::GpuRouting), Trigger::Before, false);
    assert!(rn.gpu_routing.is_none() && !rn.gpu_routing_unavailable);
    let (od, rd) = run_case(Some(E::GpuRouting), Trigger::Before, true);
    assert_crit(&rd.diagnostics, "gpu_routing", 2);
    let sm = ScenarioSummary::from_alm_result(3, rd);
    assert!(
        sm.gpu_routing.is_none()
            && sm.gpu_routing_unavailable
            && sm.diagnostic_rollup.critical_count > 0
    );
    od.begin_scenario_run();
    poison_ev(&od.scenario_state(), E::GpuRouting);
    let u = BTreeSet::from([(StochasticKernelFamily::UlStandard, "stat".into())]);
    od.record_pass_gpu_routing(u, None, "BLK_E", 1, &coll);
    assert!(od.scenario_state().is_tainted(E::GpuRouting));
    assert_crit(&coll.snapshot(), "gpu_routing", 1);
    od.begin_scenario_run();
    let st = od.scenario_state();
    st.gpu_routing
        .lock()
        .unwrap()
        .record("s", "ul_standard", GpuRoutingBucket::CpuMirror);
    let dr = AlmOrchestrator::drain_evidence(&st, &st.gpu_routing, E::GpuRouting, &dc, 2);
    assert_eq!(dr.as_ref().map(GpuRoutingReport::total_units), Some(1));
    let (_, r_in) = run_case_opt(
        Some(E::ReinsuranceObservations),
        Trigger::Before,
        false,
        false,
        true,
    );
    assert_crit(&r_in.diagnostics, "reinsurance_observations", 1);
    check_reports(&r_in, [true, true, false, true, true]);
    assert!(r_in.reinsurance_observations.is_empty());
    for audit_first in [false, true] {
        let (_, r_pop) = run_case_opt(
            Some(E::PopulationObservations),
            Trigger::Before,
            false,
            false,
            audit_first,
        );
        assert_crit(
            &r_pop.diagnostics,
            "population_observations",
            if audit_first { 1 } else { 2 },
        );
        check_reports(&r_pop, [false, true, true, true, true]);
        assert!(r_pop.population_observations.is_empty());

        let (_, r_cv) = run_case_opt(
            Some(E::ContractValueObservations),
            Trigger::Before,
            false,
            false,
            audit_first,
        );
        assert_crit(
            &r_cv.diagnostics,
            "contract_value_observations",
            if audit_first { 1 } else { 2 },
        );
        check_reports(&r_cv, [true, false, true, true, true]);
        assert!(r_cv.contract_value_observations.is_empty());
    }
}

#[test]
fn inline_reserve_coverage_surfaces_streamed_absorb_error_fail_closed() {
    use actuarial_math::common::{
        CURRENT_NUMERICAL_POLICY_VERSION, NumericalPolicy, RESERVE_COVERAGE_STAT_METRIC_ID,
        ReconciliationMode,
    };
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mort = test_mortality();
    let mut metrics = NumericalPolicy::default_policy().metrics;
    metrics.remove(RESERVE_COVERAGE_STAT_METRIC_ID);
    let bad_policy = NumericalPolicy::try_new(CURRENT_NUMERICAL_POLICY_VERSION, metrics).unwrap();
    let orch = AlmOrchestrator::new(HashMap::from([(
        "UL_E".into(),
        Arc::new(BlockProduct::UniversalLife(test_product("UL_E"))),
    )]))
    .with_reconciliation_mode(ReconciliationMode::InlineInvariants)
    .with_numerical_policy(bad_policy);
    let mut block = test_block("BLK_ERR", "UL_E", 2);
    block.asset_portfolio = AssetPortfolio::new(50_000.0);
    let cfg = AlmRunConfig {
        projection_months: 1,
        projection_start_date: start,
        economic_scenario: EconomicScenario {
            months: (0..=1)
                .map(|month| MonthlyEconomicData {
                    month,
                    risk_free_rate: 0.04,
                    credit_spread: 0.01,
                    yield_curve: None,
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: Some(0.0),
                })
                .collect(),
        },
        seed_credited_rate: 0.04,
    };
    let assets: HashMap<String, Box<dyn AssetModel>> =
        HashMap::from([("BLK_ERR".into(), Box::new(SimpleAssetModel) as _)]);
    let strats: HashMap<String, Box<dyn CreditedRateStrategy>> =
        HashMap::from([("BLK_ERR".into(), Box::new(PriorMonthEarned) as _)]);
    let assump = HashMap::from([("UL_E".into(), FlexibleAssumptions::new(&mort, 0.04))]);
    let res = orch.run(
        std::slice::from_mut(&mut block),
        &cfg,
        &assets,
        &strats,
        &assump,
        None,
        None,
    );
    assert!(res.reserve_coverage_verification.is_none());
    assert!(
        res.diagnostics.iter().any(|d| {
            d.severity == Severity::Error
                && d.category == DiagnosticCategory::UnexpectedCalculationResult
                && d.message
                    .contains("reserve coverage verification failed to run")
                && d.message.contains(RESERVE_COVERAGE_STAT_METRIC_ID)
        }),
        "expected UnexpectedCalculationResult mentioning {RESERVE_COVERAGE_STAT_METRIC_ID}, got {:#?}",
        res.diagnostics
    );
}
