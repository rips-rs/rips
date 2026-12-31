//! ALM Phase-2/5/6 reinsurance observation capture and reconciliation (`#636` PR 2).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use actuarial_math::common::{
    GrossCededNetLine, NumericalPolicy, PolicyMonthReinsuranceObservation,
    ReinsuranceCoveredObservation, ReinsuranceExpectedEvidence, ReinsuranceFlowKind,
    ReinsuranceVerificationReport, ReportedBlockReinsuranceTotals, ReportedReinsuranceLedgerTotals,
    reconcile_reinsurance_with_roster, settlement_observation_policy_id,
};
use actuarial_math::product::{CashFlowCategory, add_months_to_date};
use actuarial_math::reinsurance::{
    CededMonthFlows, MonthlyBlockReinsurance, PolicyMonthReinsuranceInput, ReinsuranceConfig,
    Treaty,
};
use chrono::NaiveDate;

use super::transaction_generator::{BOOKED_RESERVE_BASIS, reinsurance_period_cash_flows};
use super::types::{MonthlyBlockResult, PolicyStateEntry};

/// Capture one policy-month [`PolicyMonthReinsuranceObservation`] alongside treaty evaluation.
///
/// Pass `flows = Err(())` when treaty math or reserve lookup failed so `lines` remains empty
/// and `reconcile_reinsurance` flags `SkippedTreaty` rather than silently zeroing flows.
#[expect(clippy::too_many_arguments)]
pub(crate) fn observe_policy_month(
    scenario_id: usize,
    block_id: &str,
    month: u32,
    treaty_order: u32,
    treaty: &Treaty,
    entry: &PolicyStateEntry,
    input: &PolicyMonthReinsuranceInput,
    reserve_or_av_unit: f64,
    flows: Result<CededMonthFlows, ()>,
) -> PolicyMonthReinsuranceObservation {
    let active_on_date = treaty.is_active_on(input.projection_date);
    let mut retention = None;
    let mut observed_ceded_naar_unit = None;
    let mut lines = Vec::new();

    if let Ok(f) = flows {
        match treaty {
            Treaty::Coinsurance(c) => {
                let pct = Some(c.ceded_percentage);
                for (flow_kind, gross, ceded) in [
                    (
                        ReinsuranceFlowKind::Premium,
                        input.first_year_premium + input.renewal_premium,
                        f.ceded_premium,
                    ),
                    (
                        ReinsuranceFlowKind::DeathClaim,
                        input.death_claims,
                        f.ceded_death_claim,
                    ),
                    (
                        ReinsuranceFlowKind::SurrenderBenefit,
                        input.surrender_benefits,
                        f.ceded_surrender,
                    ),
                    (
                        ReinsuranceFlowKind::MaturityBenefit,
                        input.maturity_benefit,
                        f.ceded_maturity_benefit,
                    ),
                ] {
                    lines.push(GrossCededNetLine {
                        flow_kind,
                        coverage_id: "base".to_string(),
                        basis: None,
                        gross,
                        ceded,
                        net: gross - ceded,
                        expected_share: pct,
                        ceded_limit: None,
                        is_treaty_only: false,
                    });
                }
                if c.commission_rate.is_some() || f.ceding_commission != 0.0 {
                    lines.push(GrossCededNetLine {
                        flow_kind: ReinsuranceFlowKind::CedingCommission,
                        coverage_id: "base".to_string(),
                        basis: None,
                        gross: 0.0,
                        ceded: f.ceding_commission,
                        net: -f.ceding_commission,
                        expected_share: None,
                        ceded_limit: None,
                        is_treaty_only: true,
                    });
                }
            }
            Treaty::Yrt(y) => {
                let unit_naar = (input.death_benefit_unit - reserve_or_av_unit).max(0.0);
                let ceded_aar_unit = (unit_naar - y.retention).max(0.0);
                if active_on_date {
                    retention = Some(y.retention);
                    observed_ceded_naar_unit = Some(ceded_aar_unit);
                }
                let exp_share = if active_on_date
                    && input.bom_inforce > 0.0
                    && ceded_aar_unit >= 1e-10
                    && unit_naar > 1e-10
                {
                    Some(ceded_aar_unit / unit_naar)
                } else {
                    Some(0.0)
                };
                lines.push(GrossCededNetLine {
                    flow_kind: ReinsuranceFlowKind::YrtPremium,
                    coverage_id: "base".to_string(),
                    basis: None,
                    gross: 0.0,
                    ceded: f.yrt_premium,
                    net: -f.yrt_premium,
                    expected_share: None,
                    ceded_limit: None,
                    is_treaty_only: true,
                });
                lines.push(GrossCededNetLine {
                    flow_kind: ReinsuranceFlowKind::DeathClaim,
                    coverage_id: "base".to_string(),
                    basis: None,
                    gross: input.death_claims,
                    ceded: f.ceded_death_claim,
                    net: input.death_claims - f.ceded_death_claim,
                    expected_share: exp_share,
                    ceded_limit: None,
                    is_treaty_only: false,
                });
            }
        }
    }

    let expected_evidence = Some(ReinsuranceExpectedEvidence {
        gross_premium: input.first_year_premium + input.renewal_premium,
        gross_death_claims: input.death_claims,
        gross_surrender_benefits: input.surrender_benefits,
        gross_maturity_benefit: input.maturity_benefit,
        coinsurance_share: match treaty {
            Treaty::Coinsurance(c) => Some(c.ceded_percentage),
            Treaty::Yrt(_) => None,
        },
        commission_rate: match treaty {
            Treaty::Coinsurance(c) => c.commission_rate,
            Treaty::Yrt(_) => None,
        },
        yrt_period_rate: match treaty {
            Treaty::Coinsurance(_) => None,
            Treaty::Yrt(y) => y
                .rate_at_age(input.attained_age)
                .map(|r| if input.monthly { r / 12.0 } else { r }),
        },
    });

    PolicyMonthReinsuranceObservation {
        scenario_id,
        block_id: block_id.to_string(),
        month,
        policy_id: entry.policy_id.clone(),
        product_id: entry.product_id.clone(),
        treaty_id: treaty.id().to_string(),
        treaty_kind: treaty.kind_str().to_string(),
        treaty_order,
        expected_applicable: true,
        active_on_date,
        coverage_excluded: false,
        bom_inforce: input.bom_inforce,
        death_benefit_unit: input.death_benefit_unit,
        reserve_or_av_unit,
        retention,
        observed_ceded_naar_unit,
        duplicate_recovery_count: 0,
        expected_evidence,
        lines,
    }
}

/// Capture block-month treaty-level Month-0 settlement and per-basis reserve credit observations.
pub(crate) fn observe_treaty_month_settlement(
    scenario_id: usize,
    block_id: &str,
    month: u32,
    reinsurance: &ReinsuranceConfig,
    monthly_reinsurance: Option<&MonthlyBlockReinsurance>,
    credits_by_treaty: &BTreeMap<String, HashMap<String, f64>>,
) -> Vec<PolicyMonthReinsuranceObservation> {
    let mut tids: BTreeSet<&str> = credits_by_treaty.keys().map(String::as_str).collect();
    if let Some(mr) = monthly_reinsurance {
        tids.extend(mr.by_treaty.keys().map(String::as_str));
    }
    let mut out = Vec::new();
    for (rank, tid) in tids.into_iter().enumerate() {
        let mut lines = Vec::new();
        if month == 0
            && let Some(tr) = monthly_reinsurance.and_then(|mr| mr.by_treaty.get(tid))
        {
            lines.push(GrossCededNetLine {
                flow_kind: ReinsuranceFlowKind::InitialConsideration,
                coverage_id: "month0_opening".to_string(),
                basis: None,
                gross: 0.0,
                ceded: tr.initial_consideration,
                net: -tr.initial_consideration,
                expected_share: None,
                ceded_limit: None,
                is_treaty_only: true,
            });
            lines.push(GrossCededNetLine {
                flow_kind: ReinsuranceFlowKind::InitialCommission,
                coverage_id: "month0_opening".to_string(),
                basis: None,
                gross: 0.0,
                ceded: tr.initial_commission,
                net: -tr.initial_commission,
                expected_share: None,
                ceded_limit: None,
                is_treaty_only: true,
            });
        }
        if let Some(cmap) = credits_by_treaty.get(tid) {
            let pct = match reinsurance.treaty_by_id(tid) {
                Some(Treaty::Coinsurance(c)) if c.ceded_percentage > 0.0 => {
                    Some(c.ceded_percentage)
                }
                _ => None,
            };
            let sorted: BTreeMap<&str, f64> = cmap.iter().map(|(b, &v)| (b.as_str(), v)).collect();
            for (basis, credit) in sorted {
                let gross = match pct {
                    Some(p) => credit / p,
                    None => credit,
                };
                lines.push(GrossCededNetLine {
                    flow_kind: ReinsuranceFlowKind::ReserveCredit,
                    coverage_id: "treaty_reserve".to_string(),
                    basis: Some(basis.to_string()),
                    gross,
                    ceded: credit,
                    net: gross - credit,
                    expected_share: pct,
                    ceded_limit: None,
                    is_treaty_only: false,
                });
            }
        }
        if lines.is_empty() {
            continue;
        }
        let kind = match reinsurance.treaty_by_id(tid) {
            Some(t) => t.kind_str(),
            None => "coinsurance",
        };
        let policy_id = settlement_observation_policy_id(month, tid);
        out.push(PolicyMonthReinsuranceObservation {
            scenario_id,
            block_id: block_id.to_string(),
            month,
            policy_id,
            product_id: "__treaty__".to_string(),
            treaty_id: tid.to_string(),
            treaty_kind: kind.to_string(),
            treaty_order: (rank + 1) as u32,
            expected_applicable: true,
            active_on_date: true,
            coverage_excluded: false,
            bom_inforce: 1.0,
            death_benefit_unit: 0.0,
            reserve_or_av_unit: 0.0,
            retention: None,
            observed_ceded_naar_unit: None,
            duplicate_recovery_count: 0,
            expected_evidence: None,
            lines,
        });
    }
    out
}

/// Independently derive synthetic settlement roster keys from month-0 opening
/// inputs and nonempty per-basis credit maps (including zero-valued entries) (`#828`).
pub(crate) fn settlement_roster_for_month(
    scenario_id: usize,
    block_id: &str,
    month: u32,
    monthly_reinsurance: Option<&MonthlyBlockReinsurance>,
    credits_by_treaty: &BTreeMap<String, HashMap<String, f64>>,
) -> Vec<ReinsuranceCoveredObservation> {
    let mut tids: BTreeSet<&str> = credits_by_treaty
        .iter()
        .filter(|(_, cmap)| !cmap.is_empty())
        .map(|(tid, _)| tid.as_str())
        .collect();
    if month == 0
        && let Some(mr) = monthly_reinsurance
    {
        tids.extend(mr.by_treaty.keys().map(String::as_str));
    }
    tids.into_iter()
        .map(|tid| ReinsuranceCoveredObservation {
            scenario_id,
            block_id: block_id.to_string(),
            month,
            policy_id: settlement_observation_policy_id(month, tid),
            treaty_id: tid.to_string(),
        })
        .collect()
}

pub(crate) type TreatyCreditsByBlockMonth =
    BTreeMap<(String, u32), BTreeMap<String, HashMap<String, f64>>>;

/// Assemble reported block & ledger totals across all projected months and invoke
/// `actuarial_math::common::reconcile_reinsurance_with_roster`.
pub(crate) fn reconcile_alm_reinsurance(
    scenario_id: usize,
    projection_start_date: NaiveDate,
    observations: &[PolicyMonthReinsuranceObservation],
    roster: &[ReinsuranceCoveredObservation],
    block_results: &HashMap<String, Vec<MonthlyBlockResult>>,
    credits_by_block_month: &TreatyCreditsByBlockMonth,
    numerical_policy: &NumericalPolicy,
) -> Result<ReinsuranceVerificationReport, String> {
    let mut block_ids: Vec<&String> = block_results.keys().collect();
    block_ids.sort_unstable();
    let mut block_totals = Vec::new();
    let mut ledger_totals = Vec::new();
    for block_id in block_ids {
        let mut prev_stat_credit = 0.0_f64;
        for m in &block_results[block_id] {
            let credits = credits_by_block_month.get(&(block_id.clone(), m.month));
            block_totals.extend(block_totals_for_month(scenario_id, block_id, m, credits));
            let (row, curr) = ledger_row_for_month(
                scenario_id,
                block_id,
                projection_start_date,
                m,
                prev_stat_credit,
            );
            if let Some(r) = row {
                ledger_totals.push(r);
            }
            prev_stat_credit = curr;
        }
    }
    reconcile_reinsurance_with_roster(
        observations,
        roster,
        &block_totals,
        &ledger_totals,
        numerical_policy,
    )
}

pub(super) fn is_synthetic_settlement_policy(policy_id: &str) -> bool {
    policy_id.starts_with("__treaty_") && policy_id.ends_with("__")
}

pub(super) fn block_totals_for_month(
    scenario_id: usize,
    block_id: &str,
    m: &MonthlyBlockResult,
    credits: Option<&BTreeMap<String, HashMap<String, f64>>>,
) -> Vec<ReportedBlockReinsuranceTotals> {
    let mut tids: BTreeSet<&str> = credits
        .map(|c| c.keys().map(String::as_str).collect())
        .unwrap_or_default();
    if let Some(mr) = m.reinsurance.as_deref() {
        tids.extend(mr.by_treaty.keys().map(String::as_str));
    }
    let mut out = Vec::with_capacity(tids.len());
    for tid in tids {
        let reserve_credit: BTreeMap<String, f64> = credits
            .and_then(|c| c.get(tid))
            .map(|cm| cm.iter().map(|(b, &v)| (b.clone(), v)).collect())
            .unwrap_or_default();
        if let Some(tr) = m
            .reinsurance
            .as_deref()
            .and_then(|mr| mr.by_treaty.get(tid))
        {
            out.push(ReportedBlockReinsuranceTotals {
                scenario_id,
                block_id: block_id.to_string(),
                month: m.month,
                treaty_id: tr.treaty_id.clone(),
                treaty_kind: tr.treaty_kind.clone(),
                flows: tr.flows,
                initial_consideration: tr.initial_consideration,
                initial_commission: tr.initial_commission,
                reserve_credit,
                net_ceded_cash_flow: tr.net_cash_flow(),
            });
        } else if !reserve_credit.is_empty() {
            out.push(ReportedBlockReinsuranceTotals {
                scenario_id,
                block_id: block_id.to_string(),
                month: m.month,
                treaty_id: tid.to_string(),
                treaty_kind: "coinsurance".to_string(),
                flows: CededMonthFlows::default(),
                initial_consideration: 0.0,
                initial_commission: 0.0,
                reserve_credit,
                net_ceded_cash_flow: 0.0,
            });
        }
    }
    out
}

pub(super) fn ledger_row_for_month(
    scenario_id: usize,
    block_id: &str,
    projection_start_date: NaiveDate,
    m: &MonthlyBlockResult,
    prev_stat_credit: f64,
) -> (Option<ReportedReinsuranceLedgerTotals>, f64) {
    let curr_stat_credit = match m
        .reinsurance
        .as_deref()
        .and_then(|re| re.reserve_credit.get(BOOKED_RESERVE_BASIS))
    {
        Some(&v) => v,
        None => 0.0,
    };
    let row_opt = if m.reinsurance.is_some() || prev_stat_credit != 0.0 {
        let mut row = ReportedReinsuranceLedgerTotals {
            scenario_id,
            block_id: block_id.to_string(),
            month: m.month,
            booked_reserve_basis: Some(BOOKED_RESERVE_BASIS.to_string()),
            reserve_credit_change_posted: None,
            ..Default::default()
        };
        if let Some(period) =
            reinsurance_period_cash_flows(m, add_months_to_date(projection_start_date, m.month))
        {
            for item in &period.items {
                if let CashFlowCategory::Custom(name) = &item.category {
                    match name.as_str() {
                        "ceded_premium" => {
                            row.coinsurance_ceded_premium_posted += item.amount;
                        }
                        "yrt_premium" => row.yrt_premium_posted += item.amount,
                        "ceding_commission" => {
                            row.ceding_commission_posted += item.amount;
                        }
                        "ceded_death_claim" => {
                            row.death_claim_recovery_posted += item.amount;
                        }
                        "ceded_surrender" => {
                            row.surrender_recovery_posted += item.amount;
                        }
                        "ceded_maturity_benefit" => {
                            row.maturity_recovery_posted += item.amount;
                        }
                        _ => {}
                    }
                }
            }
        }
        let raw_chg = curr_stat_credit - prev_stat_credit;
        row.reserve_credit_change_posted = Some(if raw_chg.abs() < 1e-10 { 0.0 } else { raw_chg });
        Some(row)
    } else {
        None
    };
    (row_opt, curr_stat_credit)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use actuarial_math::common::{NumericalPolicy, ReinsuranceExceptionKind, ReinsuranceFlowKind};
    use actuarial_math::fixed::{FixedProductTemplate, NetLevelReserves};
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };
    use actuarial_math::reinsurance::{
        CoinsuranceTreaty, ReinsuranceConfig, Treaty, TreatyAssignment, YrtTreaty,
    };
    use flexible_engine::{
        FlexibleAssumptions, PolicyOverrides, PolicyState, UniversalLifeProduct,
    };

    use super::*;
    use crate::alm::credited_rate::{CreditedRateStrategy, PriorMonthEarned};
    use crate::alm::scenario_runner::ScenarioSummary;
    use crate::alm::types::{
        AlmRunConfig, AssetPortfolio, BlockState, ContractState, EconomicScenario,
        MonthlyEconomicData,
    };
    use crate::alm::{
        AlmOrchestrator, AlmParallelConfig, AssetModel, BlockProduct, FixedBlockProduct,
        FixedReserveSchedule, SimpleAssetModel,
    };
    use crate::diagnostics::DiagnosticCollector;

    fn d0() -> NaiveDate {
        NaiveDate::from_ymd_opt(2025, 1, 1).unwrap()
    }

    fn mort(qx: f64) -> MortalityAssumptionSet {
        let tbl = MortalityTable::new(vec![qx; 66 * 101], 20, 85, 101, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &tbl,
            &[],
        ))
    }

    fn cfg(months: u32) -> AlmRunConfig {
        let months_vec = (0..=months)
            .map(|month| MonthlyEconomicData {
                month,
                risk_free_rate: 0.04,
                credit_spread: 0.01,
                yield_curve: None,
                factor_values: None,
                derived: Vec::new(),
                equity_return: None,
            })
            .collect();
        AlmRunConfig {
            projection_months: months,
            seed_credited_rate: 0.04,
            economic_scenario: EconomicScenario { months: months_vec },
            projection_start_date: d0(),
        }
    }

    fn entry(id: &str, code: &str, face: f64, av: f64, inforce: f64, pm: u32) -> PolicyStateEntry {
        let mut state = PolicyState::with_details(av, face, 40);
        state.inforce = inforce;
        state.policy_month = pm;
        PolicyStateEntry {
            policy_id: id.into(),
            state,
            product_key: code.into(),
            product_id: code.into(),
            overrides: PolicyOverrides {
                face_amount: face,
                annual_premium: 1_200.0,
                premium_mode: Some(12),
                minimum_monthly_premium: None,
            },
            issue_date: d0(),
            vul_returns: None,
            contract: ContractState::None,
        }
    }

    fn setup_products() -> (
        HashMap<String, Arc<BlockProduct>>,
        Arc<FixedReserveSchedule>,
        ReinsuranceConfig,
    ) {
        let ul = UniversalLifeProduct::new("UL_CO", 40, 200_000.0, 1_200.0);
        let wl = FixedBlockProduct {
            product_code: "WL_CO".into(),
            issue_age: 40,
            template: FixedProductTemplate::WholeLife {
                premium_years: 20,
                cash_value_factors: None,
                loan: None,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let tm = FixedBlockProduct {
            product_code: "TM_YRT".into(),
            issue_age: 40,
            template: FixedProductTemplate::Term {
                term_years: 20,
                premium_term: None,
                is_decreasing: false,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let prods = HashMap::from([
            ("UL_CO".into(), Arc::new(BlockProduct::UniversalLife(ul))),
            ("WL_CO".into(), Arc::new(BlockProduct::Fixed(wl))),
            ("TM_YRT".into(), Arc::new(BlockProduct::Fixed(tm))),
        ]);
        let sched = Arc::new(FixedReserveSchedule {
            basis: "statutory".into(),
            reserves: NetLevelReserves {
                net_premium: 0.02,
                terminal: vec![0.0, 0.15, 0.25],
            },
        });
        let reins = ReinsuranceConfig {
            treaties: vec![
                Treaty::Coinsurance(CoinsuranceTreaty {
                    treaty_id: "TR_CO".into(),
                    ceded_percentage: 0.40,
                    commission_rate: Some(0.25),
                    effective_date: d0(),
                    expiry_date: None,
                }),
                Treaty::Yrt(YrtTreaty {
                    treaty_id: "TR_YRT".into(),
                    retention: 50_000.0,
                    yrt_rates: vec![0.006; 30],
                    min_age: 35,
                    effective_date: d0(),
                    expiry_date: None,
                }),
            ],
            assignments: vec![
                TreatyAssignment {
                    treaty_id: "TR_CO".into(),
                    product_codes: vec!["UL_CO".into(), "WL_CO".into()],
                },
                TreatyAssignment {
                    treaty_id: "TR_YRT".into(),
                    product_codes: vec!["TM_YRT".into()],
                },
            ],
        };
        (prods, sched, reins)
    }

    fn run_block(
        prods: HashMap<String, Arc<BlockProduct>>,
        sched: Option<Arc<FixedReserveSchedule>>,
        reins: Option<ReinsuranceConfig>,
        parallel: AlmParallelConfig,
        policies: Vec<PolicyStateEntry>,
    ) -> crate::alm::types::AlmRunResult {
        run_block_opt(
            prods,
            sched,
            reins,
            parallel,
            policies,
            actuarial_math::common::ReconciliationMode::FullAudit,
            Default::default(),
        )
    }

    fn run_block_opt(
        prods: HashMap<String, Arc<BlockProduct>>,
        sched: Option<Arc<FixedReserveSchedule>>,
        reins: Option<ReinsuranceConfig>,
        parallel: AlmParallelConfig,
        policies: Vec<PolicyStateEntry>,
        mode: actuarial_math::common::ReconciliationMode,
        audit: std::collections::HashSet<String>,
    ) -> crate::alm::types::AlmRunResult {
        let m = mort(0.012);
        let assump: HashMap<String, FlexibleAssumptions<'_>> = prods
            .keys()
            .map(|k| (k.clone(), FlexibleAssumptions::new(&m, 0.04)))
            .collect();
        let am: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("BLK".into(), Box::new(SimpleAssetModel) as _)]);
        let st: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("BLK".into(), Box::new(PriorMonthEarned) as _)]);
        let mut orch =
            AlmOrchestrator::with_parallel_config(prods, parallel).with_reconciliation_mode(mode);
        orch.audit_policy_ids = audit;
        if let Some(s) = sched {
            orch.fixed_reserves.insert("WL_CO".into(), s);
        }
        if let Some(r) = reins {
            orch = orch.with_reinsurance(r).unwrap();
        }
        let mut blocks = [mk_block(policies)];
        let col = DiagnosticCollector::new();
        orch.run_with_diagnostics(&mut blocks, &cfg(4), &am, &st, &assump, None, None, &col)
    }

    fn mixed_policies() -> Vec<PolicyStateEntry> {
        let mut policies = Vec::new();
        for i in 0..25 {
            let inf = [0.5, 0.85, 1.0][i % 3];
            policies.push(entry(
                &format!("UL_{i:02}"),
                "UL_CO",
                200_000.0,
                15_000.0,
                inf,
                1,
            ));
            let face = if i % 2 == 0 { 40_000.0 } else { 200_000.0 };
            policies.push(entry(&format!("TM_{i:02}"), "TM_YRT", face, 0.0, inf, 1));
        }
        for i in 0..16 {
            policies.push(entry(
                &format!("WL_{i:02}"),
                "WL_CO",
                100_000.0,
                0.0,
                0.85,
                13,
            ));
        }
        policies
    }

    fn mk_block(policies: Vec<PolicyStateEntry>) -> BlockState {
        BlockState {
            block_id: "BLK".into(),
            asset_portfolio: AssetPortfolio::new(500_000.0),
            policies,
            credited_rates: BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }
    }

    #[test]
    fn mixed_reinsurance_block_passes_reconciliation_and_seq_par_bit_identical() {
        let (prods, sched, reins) = setup_products();
        let policies = mixed_policies();

        let seq = run_block(
            prods.clone(),
            Some(sched.clone()),
            Some(reins.clone()),
            AlmParallelConfig::sequential(),
            policies.clone(),
        );
        let par = run_block(
            prods,
            Some(sched),
            Some(reins),
            AlmParallelConfig {
                block_parallel_threshold: 1,
                policy_parallel_threshold: 1,
            },
            policies,
        );

        let rv = seq
            .reinsurance_verification
            .as_ref()
            .expect("reinsurance_verification present");
        assert!(rv.all_passed(), "{:?}", rv.exceptions);
        assert!(rv.observations_checked > 0 && rv.block_months_checked > 0);
        let mut saw_policy_ev = false;
        for o in &seq.reinsurance_observations {
            if is_synthetic_settlement_policy(&o.policy_id) {
                assert!(o.expected_evidence.is_none());
            } else {
                saw_policy_ev = true;
                assert!(
                    o.expected_evidence.is_some(),
                    "missing expected_evidence on {} m{} {}",
                    o.policy_id,
                    o.month,
                    o.treaty_id
                );
            }
        }
        assert!(saw_policy_ev);
        assert_eq!(seq.reinsurance_verification, par.reinsurance_verification);
        assert_eq!(
            serde_json::to_string(&seq.reinsurance_observations).unwrap(),
            serde_json::to_string(&par.reinsurance_observations).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&seq.reinsurance_verification).unwrap(),
            serde_json::to_string(&par.reinsurance_verification).unwrap()
        );
        let summary = ScenarioSummary::from_alm_result(0, seq);
        assert!(summary.reinsurance_verification.is_some());
    }

    #[test]
    fn unceded_block_emits_none_reinsurance_verification() {
        let (prods, sched, _) = setup_products();
        let policies = vec![entry("U1", "UL_CO", 100_000.0, 5_000.0, 1.0, 1)];
        let res = run_block(
            prods,
            Some(sched),
            None,
            AlmParallelConfig::sequential(),
            policies,
        );
        assert!(res.reinsurance_observations.is_empty());
        assert!(res.reinsurance_verification.is_none());
    }

    #[test]
    fn perturbed_alm_reinsurance_observation_fails_loudly_without_netting() {
        let (prods, sched, reins) = setup_products();
        let policies = vec![
            entry("U1", "UL_CO", 200_000.0, 10_000.0, 1.0, 1),
            entry("U2", "UL_CO", 200_000.0, 10_000.0, 1.0, 1),
        ];
        let res = run_block(
            prods,
            Some(sched),
            Some(reins),
            AlmParallelConfig::sequential(),
            policies,
        );
        let mut obs = res.reinsurance_observations.clone();
        let mut flipped = 0;
        for o in &mut obs {
            if o.month == 1
                && o.treaty_id == "TR_CO"
                && let Some(l) = o
                    .lines
                    .iter_mut()
                    .find(|l| l.flow_kind == ReinsuranceFlowKind::DeathClaim)
            {
                let delta = if flipped == 0 { 10.0 } else { -10.0 };
                l.ceded += delta;
                l.net -= delta;
                flipped += 1;
                if flipped == 2 {
                    break;
                }
            }
        }
        assert_eq!(flipped, 2);
        let rep = reconcile_alm_reinsurance(
            0,
            d0(),
            &obs,
            &[],
            &res.block_results,
            &BTreeMap::new(),
            &NumericalPolicy::default_policy(),
        )
        .unwrap();
        assert!(!rep.rei01_passed);
        assert_eq!(
            rep.exception_counts_by_kind[&ReinsuranceExceptionKind::ExpectedCededShareMismatch],
            2
        );
    }

    #[test]
    fn inline_reinsurance_matches_full_audit_handles_runoff_and_resets() {
        use actuarial_math::common::{FamilyReconciliationMode as FM, ReconciliationMode as RM};
        let (prods, sched, reins) = setup_products();
        let audit = std::collections::HashSet::from(["UL_00".into(), "WL_00".into()]);
        let par = AlmParallelConfig {
            block_parallel_threshold: 1,
            policy_parallel_threshold: 1,
        };
        let run = |p, m, a| {
            run_block_opt(
                prods.clone(),
                Some(sched.clone()),
                Some(reins.clone()),
                p,
                mixed_policies(),
                m,
                a,
            )
        };
        assert!(
            run(
                AlmParallelConfig::sequential(),
                RM::InlineInvariants,
                Default::default()
            )
            .reinsurance_observations
            .is_empty()
        );
        let (r1, rp, rf) = (
            run(
                AlmParallelConfig::sequential(),
                RM::InlineInvariants,
                audit.clone(),
            ),
            run(par.clone(), RM::InlineInvariants, audit.clone()),
            run(par, RM::FullAudit, audit.clone()),
        );
        let (vs, vp, vf) = (
            r1.reinsurance_verification.as_ref().unwrap(),
            rp.reinsurance_verification.as_ref().unwrap(),
            rf.reinsurance_verification.as_ref().unwrap(),
        );
        assert_eq!(
            serde_json::to_string(vs).unwrap(),
            serde_json::to_string(vp).unwrap()
        );
        assert!(
            vs.all_passed()
                && vs.cohort_bias.percentiles_omitted
                && !vf.cohort_bias.percentiles_omitted
        );
        assert_eq!(
            (
                vs.observations_checked,
                vs.block_months_checked,
                vs.total_exception_count
            ),
            (
                vf.observations_checked,
                vf.block_months_checked,
                vf.total_exception_count
            )
        );
        assert_eq!(
            (&vp.exceptions, &vp.first_differing_event),
            (&vf.exceptions, &vf.first_differing_event)
        );
        let rel = |a: f64, b: f64| {
            if b == 0.0 {
                a == 0.0
            } else {
                (a - b).abs() <= 1e-9_f64.max(b.abs() * 1e-9)
            }
        };
        assert_eq!(vp.block_scopes.len(), vf.block_scopes.len());
        for (a, b) in vp.block_scopes.iter().zip(&vf.block_scopes) {
            assert_eq!(
                (
                    a.scenario_id,
                    &a.block_id,
                    a.observation_count,
                    a.exception_count
                ),
                (
                    b.scenario_id,
                    &b.block_id,
                    b.observation_count,
                    b.exception_count
                )
            );
            assert!(
                rel(a.ceded_cash_flow_abs_sum, b.ceded_cash_flow_abs_sum)
                    && rel(a.net_ceded_cash_flow_sum, b.net_ceded_cash_flow_sum)
                    && rel(a.abs_residual_sum, b.abs_residual_sum),
                "block_scope float drift: inline={a:?} full={b:?}"
            );
        }
        assert!(
            rel(vs.cohort_bias.max_abs_error, vf.cohort_bias.max_abs_error)
                && rel(
                    vs.cohort_bias.signed_aggregate_diff,
                    vf.cohort_bias.signed_aggregate_diff
                )
        );
        let (ti, tf) = (
            &r1.assurance_timing.reinsurance,
            &rf.assurance_timing.reinsurance,
        );
        assert_eq!(
            (
                ti.mode,
                &ti.evaluated,
                ti.retained[0].count as usize,
                ti.retained[1].count
            ),
            (
                Some(FM::inline()),
                &tf.evaluated,
                r1.reinsurance_observations.len(),
                0
            )
        );
        assert!(!r1.reinsurance_observations.is_empty());
        let fa_sub: Vec<_> = rf
            .reinsurance_observations
            .into_iter()
            .filter(|o| {
                audit.contains(&o.policy_id) && !is_synthetic_settlement_policy(&o.policy_id)
            })
            .collect();
        assert_eq!(r1.reinsurance_observations, fa_sub);
        // Reset check via run_preserving_caches on a single orchestrator.
        let m = mort(0.012);
        let assump: HashMap<_, _> = prods
            .keys()
            .map(|k| (k.clone(), FlexibleAssumptions::new(&m, 0.04)))
            .collect();
        let am: HashMap<String, Box<dyn AssetModel>> =
            [("BLK".into(), Box::new(SimpleAssetModel) as _)].into();
        let st: HashMap<String, Box<dyn CreditedRateStrategy>> =
            [("BLK".into(), Box::new(PriorMonthEarned) as _)].into();
        let mut o = AlmOrchestrator::with_parallel_config(prods, AlmParallelConfig::sequential())
            .with_reconciliation_mode(RM::InlineInvariants)
            .with_reinsurance(reins)
            .unwrap();
        o.fixed_reserves.insert("WL_CO".into(), sched);
        let a = o.run_preserving_caches(
            vec![mk_block(mixed_policies())],
            &cfg(4),
            &am,
            &st,
            &assump,
            None,
            None,
        );
        let b = o.run_preserving_caches(
            vec![mk_block(mixed_policies())],
            &cfg(4),
            &am,
            &st,
            &assump,
            None,
            None,
        );
        assert_eq!(a.reinsurance_verification, b.reinsurance_verification);
    }

    #[test]
    fn removed_real_alm_reinsurance_line_fails_rei02_even_with_reduced_totals() {
        let (prods, sched, reins) = setup_products();
        let policies = vec![
            entry("U1", "UL_CO", 200_000.0, 10_000.0, 1.0, 1),
            entry("T1", "TM_YRT", 200_000.0, 0.0, 1.0, 1),
        ];
        let mut res = run_block(
            prods,
            Some(sched),
            Some(reins),
            AlmParallelConfig::sequential(),
            policies,
        );
        let mut obs = res.reinsurance_observations.clone();
        let mut removed = Vec::new();
        for tid in ["TR_CO", "TR_YRT"] {
            let pos = obs
                .iter_mut()
                .find(|o| {
                    o.month == 1
                        && o.treaty_id == tid
                        && o.lines.iter().any(|l| {
                            l.flow_kind == ReinsuranceFlowKind::DeathClaim && l.ceded > 1e-6
                        })
                })
                .expect("policy obs with positive death claim recovery");
            let idx = pos
                .lines
                .iter()
                .position(|l| l.flow_kind == ReinsuranceFlowKind::DeathClaim)
                .unwrap();
            let line = pos.lines.remove(idx);
            removed.push((tid.to_string(), line.ceded));
            let m1 = res
                .block_results
                .get_mut("BLK")
                .unwrap()
                .iter_mut()
                .find(|m| m.month == 1)
                .unwrap();
            let mr = m1.reinsurance.as_deref_mut().unwrap();
            let tr = mr.by_treaty.get_mut(tid).unwrap();
            tr.flows.ceded_death_claim -= line.ceded;
            mr.net_ceded_cash_flow -= line.ceded;
        }
        let rep = reconcile_alm_reinsurance(
            0,
            d0(),
            &obs,
            &[],
            &res.block_results,
            &BTreeMap::new(),
            &NumericalPolicy::default_policy(),
        )
        .unwrap();
        assert!(rep.rei01_passed && !rep.rei02_passed && rep.rei03_passed);
        assert_eq!(
            rep.exception_counts_by_kind
                .get(&ReinsuranceExceptionKind::MissingExpectedLine),
            Some(&2),
            "{:?}",
            rep.exceptions
        );
        for (tid, exp_c) in removed {
            assert!(rep.exceptions.iter().any(|e| {
                e.kind == ReinsuranceExceptionKind::MissingExpectedLine
                    && e.treaty_id == tid
                    && e.flow_kind == ReinsuranceFlowKind::DeathClaim
                    && e.expected.is_some_and(|v| (v - exp_c).abs() < 1e-9)
                    && e.actual.is_none()
                    && e.abs_diff.is_none()
            }));
        }
    }

    #[test]
    fn alm_drop_after_capture_fails_rei02_in_full_audit_and_inline_and_roster_boundaries() {
        use crate::alm::events::{AlmEvent, AlmEventHandler, AlmEventKind};
        use crate::alm::run_state::ScenarioRunState;
        use crate::alm::valuation::{BlockValuationRequest, ValuationCoordinator};
        use actuarial_math::common::{ReconciliationMode as RM, ReinsuranceInlineAccumulator};
        use std::sync::OnceLock;

        let (prods, sched, reins) = setup_products();
        let m = mort(0.012);
        let assump: HashMap<String, FlexibleAssumptions<'_>> = prods
            .keys()
            .map(|k| (k.clone(), FlexibleAssumptions::new(&m, 0.04)))
            .collect();
        let am: HashMap<String, Box<dyn AssetModel>> =
            HashMap::from([("BLK".into(), Box::new(SimpleAssetModel) as _)]);
        let st: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("BLK".into(), Box::new(PriorMonthEarned) as _)]);

        // 1. End-to-end FullAudit drop-after-capture (real policy UL_00 m1 + synthetic __treaty_month0_TR_CO__ m0).
        struct DropObs(
            Arc<OnceLock<Arc<ScenarioRunState>>>,
            std::sync::atomic::AtomicUsize,
        );
        impl AlmEventHandler for DropObs {
            fn wants(&self, k: AlmEventKind) -> bool {
                k == AlmEventKind::MonthCompleted
            }
            fn on_event(&self, e: &AlmEvent) {
                if let AlmEvent::MonthCompleted { month: 1, .. } = e
                    && let Some(rs) = self.0.get()
                    && let Ok(mut map) = rs.reinsurance_observations.lock()
                {
                    let mut removed = 0usize;
                    if let Some(v0) = map.get_mut(&("BLK".into(), 0)) {
                        let before = v0.len();
                        v0.retain(|o| o.policy_id != settlement_observation_policy_id(0, "TR_CO"));
                        removed += before - v0.len();
                    }
                    if let Some(v1) = map.get_mut(&("BLK".into(), 1)) {
                        let before = v1.len();
                        v1.retain(|o| !(o.policy_id == "UL_00" && o.treaty_id == "TR_CO"));
                        removed += before - v1.len();
                    }
                    self.1
                        .fetch_add(removed, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        let slot = Arc::new(OnceLock::new());
        let drop_handler = Arc::new(DropObs(
            Arc::clone(&slot),
            std::sync::atomic::AtomicUsize::new(0),
        ));
        let mut orch =
            AlmOrchestrator::with_parallel_config(prods.clone(), AlmParallelConfig::sequential())
                .with_reconciliation_mode(RM::FullAudit)
                .with_reinsurance(reins.clone())
                .unwrap();
        orch.fixed_reserves.insert("WL_CO".into(), sched.clone());
        orch.add_event_handler(Arc::clone(&drop_handler) as _);
        orch.begin_scenario_run();
        let _ = slot.set(orch.scenario_state());
        let mut blocks = [mk_block(vec![
            entry("UL_00", "UL_CO", 200_000.0, 10_000.0, 1.0, 1),
            entry("WL_00", "WL_CO", 100_000.0, 0.0, 1.0, 13),
        ])];
        let fa_res = orch.run_with_diagnostics_inner(
            &mut blocks,
            &cfg(1),
            &am,
            &st,
            &assump,
            None,
            None,
            &DiagnosticCollector::new(),
            true,
        );
        assert_eq!(
            drop_handler.1.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "DropObs must remove both m0 settlement and m1 UL_00 observations"
        );
        let fa_rv = fa_res.reinsurance_verification.as_ref().unwrap();
        assert!(!fa_rv.rei02_passed);
        assert!(fa_rv.exceptions.iter().any(|e| {
            e.kind == ReinsuranceExceptionKind::MissingExpectedObservation
                && e.month == 0
                && e.policy_id == settlement_observation_policy_id(0, "TR_CO")
        }));
        assert!(fa_rv.exceptions.iter().any(|e| {
            e.kind == ReinsuranceExceptionKind::MissingExpectedObservation
                && e.month == 1
                && e.policy_id == "UL_00"
                && e.treaty_id == "TR_CO"
        }));

        // 2. Real Phase-2 + Phase-5 capture fed into record_reinsurance_capture for both modes
        //    with omitted totals, synthetic settlement drop, roster-only month, and audit_policy_ids.
        let mut c_block = mk_block(vec![
            entry("UL_00", "UL_CO", 200_000.0, 10_000.0, 1.0, 1),
            entry("WL_00", "WL_CO", 100_000.0, 0.0, 1.0, 13),
        ]);
        let mk_orch = |mode| {
            let mut o = AlmOrchestrator::with_parallel_config(
                prods.clone(),
                AlmParallelConfig::sequential(),
            )
            .with_reconciliation_mode(mode)
            .with_reinsurance(reins.clone())
            .unwrap();
            o.fixed_reserves.insert("WL_CO".into(), sched.clone());
            o
        };
        let p2_full = mk_orch(RM::FullAudit);
        let col = DiagnosticCollector::new();
        let c = cfg(2);
        let p2 = p2_full.step_block_liabilities_only(
            &mut c_block,
            1,
            d0(),
            c.economic_scenario.get(1),
            BTreeMap::from([("UL_CO".into(), 0.04), ("WL_CO".into(), 0.04)]),
            None,
            &assump,
            &col,
        );
        let val = ValuationCoordinator {
            orchestrator: &p2_full,
            inner_loop_configs: None,
            inner_loop_initializers: None,
            assumptions_by_product: &assump,
            credited_rate_strategies: None,
        }
        .evaluate_block_month(
            BlockValuationRequest {
                block: &mut c_block,
                block_id: "BLK",
                month: 1,
                valuation_date: add_months_to_date(d0(), 1),
                credited_rate: 0.04,
                parallel_policies: false,
                econ: c.economic_scenario.get(1),
                economic_scenario: &c.economic_scenario,
                asset_model: None,
                existing_reinsurance: p2.monthly_reinsurance,
                emit_reserves_event: false,
            },
            &col,
            &crate::alm::events::AlmEventDispatcher::default(),
        );
        let mut obs = p2.reinsurance_observations;
        obs.extend(val.reinsurance_observations);
        let mut roster = p2.reinsurance_roster;
        roster.extend(val.reinsurance_roster);
        assert!(roster.iter().any(|r| r.policy_id == "UL_00"));
        let s1_id = settlement_observation_policy_id(1, "TR_CO");
        assert!(roster.iter().any(|r| r.policy_id == s1_id));
        obs.retain(|o| o.policy_id != "UL_00" && o.policy_id != s1_id);
        let empty_mr = |month| MonthlyBlockResult {
            month,
            credited_rate: 0.04,
            earned_rate: 0.04,
            cash_flows: Default::default(),
            ending_asset_portfolio: AssetPortfolio::new(0.0),
            total_account_value: 0.0,
            total_reserves: HashMap::new(),
            reserve_movements: HashMap::new(),
            total_policy_loans: 0.0,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            by_product: BTreeMap::new(),
            policy_count: 0,
            total_eom_inforce: 0.0,
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        };
        let mr_empty = empty_mr(1);
        let m2_roster = vec![ReinsuranceCoveredObservation {
            scenario_id: 0,
            block_id: "BLK".into(),
            month: 2,
            policy_id: "WL_00".into(),
            treaty_id: "TR_CO".into(),
        }];
        let mr2 = empty_mr(2);
        let np = NumericalPolicy::default_policy();
        let (o_fa, mut o_in) = (mk_orch(RM::FullAudit), mk_orch(RM::InlineInvariants));
        o_in.audit_policy_ids = std::collections::HashSet::from(["WL_00".into()]);
        o_fa.begin_scenario_run();
        o_in.begin_scenario_run();
        let (s_fa, s_in) = (o_fa.scenario_state(), o_in.scenario_state());
        for (o, s) in [(&o_fa, &s_fa), (&o_in, &s_in)] {
            o.record_reinsurance_capture(
                s,
                "BLK",
                1,
                d0(),
                &mr_empty,
                obs.clone(),
                roster.clone(),
                BTreeMap::new(),
                &col,
            );
            o.record_reinsurance_capture(
                s,
                "BLK",
                2,
                d0(),
                &mr2,
                Vec::new(),
                m2_roster.clone(),
                BTreeMap::new(),
                &col,
            );
        }
        assert!(s_in.reinsurance_roster.lock().unwrap().is_empty());
        let fa_obs = s_fa
            .reinsurance_observations
            .lock()
            .unwrap()
            .values()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        let fa_ros = s_fa
            .reinsurance_roster
            .lock()
            .unwrap()
            .values()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        let r_fa = reconcile_alm_reinsurance(
            0,
            d0(),
            &fa_obs,
            &fa_ros,
            &HashMap::from([("BLK".into(), vec![mr_empty, mr2])]),
            &BTreeMap::new(),
            &np,
        )
        .unwrap();
        let r_in_acc: ReinsuranceInlineAccumulator = s_in
            .inline_reinsurance
            .lock()
            .unwrap()
            .remove("BLK")
            .unwrap()
            .acc;
        let r_in = r_in_acc.finish(&np).unwrap();
        assert!(!r_fa.rei02_passed && !r_in.rei02_passed);
        assert_eq!(
            (
                r_in.observations_checked,
                r_in.block_months_checked,
                r_in.exception_counts_by_kind
                    .get(&ReinsuranceExceptionKind::MissingExpectedObservation),
                &r_in.exceptions,
                &r_in.first_differing_event
            ),
            (
                r_fa.observations_checked,
                r_fa.block_months_checked,
                Some(&3),
                &r_fa.exceptions,
                &r_fa.first_differing_event
            )
        );
        let retained_in: Vec<_> = s_in
            .reinsurance_observations
            .lock()
            .unwrap()
            .values()
            .flatten()
            .cloned()
            .collect();
        assert!(
            !retained_in.is_empty()
                && retained_in.iter().all(
                    |o| o.policy_id == "WL_00" && !is_synthetic_settlement_policy(&o.policy_id)
                )
        );
        assert_eq!(
            r_fa.block_scopes[0].exception_count,
            r_in.block_scopes[0].exception_count
        );
        assert_eq!(
            r_in.exceptions
                .iter()
                .filter(|e| e.kind == ReinsuranceExceptionKind::MissingExpectedObservation)
                .count(),
            3
        );

        // 3. Inactive-date YRT rostered (passes clean; fails when dropped), lapse-before-cycle & failed-step excluded.
        let mut yrt_later = reins.clone();
        if let Treaty::Yrt(y) = &mut yrt_later.treaties[1] {
            y.effective_date = NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
        }
        let mut o_inact =
            AlmOrchestrator::with_parallel_config(prods.clone(), AlmParallelConfig::sequential())
                .with_reconciliation_mode(RM::FullAudit)
                .with_reinsurance(yrt_later)
                .unwrap();
        o_inact.fixed_reserves.insert("WL_CO".into(), sched);
        let mut bad_p = entry("FAIL", "MISSING_KEY", 100_000.0, 10_000.0, 1.0, 1);
        bad_p.product_id = "TM_YRT".into();
        let mut b_edge = mk_block(vec![
            entry("TM_INACT", "TM_YRT", 200_000.0, 0.0, 1.0, 1),
            entry("UL_LAPSE", "UL_CO", 200_000.0, -10.0, 1.0, 1),
            bad_p,
        ]);
        let p2_e = o_inact.step_block_liabilities_only(
            &mut b_edge,
            1,
            d0(),
            c.economic_scenario.get(1),
            BTreeMap::from([("UL_CO".into(), 0.04), ("TM_YRT".into(), 0.04)]),
            None,
            &assump,
            &col,
        );
        assert!(
            p2_e.reinsurance_roster
                .iter()
                .any(|r| r.policy_id == "TM_INACT" && r.treaty_id == "TR_YRT")
        );
        assert!(
            !p2_e
                .reinsurance_roster
                .iter()
                .any(|r| r.policy_id == "UL_LAPSE" || r.policy_id == "FAIL")
        );
        assert!(
            p2_e.reinsurance_observations
                .iter()
                .any(|o| o.policy_id == "TM_INACT" && !o.active_on_date)
        );
        // Clean inactive-date run passes end-to-end.
        let mut b_ok = mk_block(vec![entry("TM_INACT", "TM_YRT", 200_000.0, 0.0, 1.0, 1)]);
        let ok_res = o_inact.run_with_diagnostics(
            std::slice::from_mut(&mut b_ok),
            &c,
            &am,
            &st,
            &assump,
            None,
            None,
            &col,
        );
        assert!(
            ok_res
                .reinsurance_verification
                .as_ref()
                .unwrap()
                .all_passed()
        );

        // 4. settlement_roster_for_month uses nonempty credit maps (incl. zero-valued) and ignores empty maps.
        let sr = settlement_roster_for_month(
            0,
            "BLK",
            1,
            None,
            &BTreeMap::from([
                ("TR_CO".into(), HashMap::from([("gaap".into(), 0.0)])),
                ("TR_EMPTY".into(), HashMap::new()),
            ]),
        );
        assert_eq!(sr.len(), 1);
        assert_eq!(
            (sr[0].treaty_id.as_str(), sr[0].policy_id.as_str()),
            ("TR_CO", s1_id.as_str())
        );
    }
}
