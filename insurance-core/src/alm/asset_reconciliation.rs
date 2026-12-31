//! ALM Phase-3/3a/4/6 trace-independent asset reconciliation capture and
//! run-end verification (`spec/asset-reconciliation/`, `#638`).

use std::collections::{BTreeMap, HashMap, HashSet};

use actuarial_math::common::{
    AssetEventKind, AssetVerificationReport, BlockMonthCashObservation,
    HoldingMonthAssetObservation, NumericalPolicy, ReportedPortfolioAssetTotal, reconcile_assets,
};

use super::types::{AssetPortfolio, MonthlyBlockResult};

#[derive(Debug, Clone, Default)]
pub struct BondStepTelemetry {
    pub raw_id: String,
    pub asset_class: String,
    pub opening_par: f64,
    pub purchase_cost: f64,
    pub coupon_paid: f64,
    pub pik_capitalized: f64,
    pub sale_par: f64,
    pub sale_book: f64,
    pub sale_proceeds: f64,
    pub realized_gl: f64,
    pub matured_par: f64,
    pub dust_writeoff: f64,
    pub closing_par: f64,
    pub is_new_purchase: bool,
    pub forced_sale: bool,
}

#[derive(Debug, Clone, Default)]
pub struct MbsStepTelemetry {
    pub raw_id: String,
    pub asset_class: String,
    pub opening_balance: f64,
    pub purchase_cost: f64,
    pub interest: f64,
    pub scheduled_principal: f64,
    pub prepayment: f64,
    pub defaults: f64,
    pub recovery: f64,
    pub dust_writeoff: f64,
    pub closing_balance: f64,
    pub is_new_purchase: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Phase3AssetTelemetry {
    pub bonds: Vec<BondStepTelemetry>,
    pub mbs: Vec<MbsStepTelemetry>,
    pub surviving_bond_slots: Vec<usize>,
    pub surviving_mbs_slots: Vec<usize>,
    pub coupons_paid: f64,
    pub mbs_interest: f64,
    pub mbs_principal: f64,
    pub mbs_recoveries: f64,
    pub swap_net_settlement: f64,
    pub bond_maturities: f64,
    pub sale_proceeds: f64,
    pub purchase_cost: f64,
    pub forced_sales_count: usize,
    pub reinvestment_purchases_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Phase4ValuationTelemetry {
    pub bond_closing_mv: Vec<f64>,
    pub mbs_closing_mv: Vec<f64>,
    pub swap_mtm: f64,
}

#[derive(Debug, Clone)]
pub(super) struct BlockMonthAssetCapture {
    pub holdings: Vec<HoldingMonthAssetObservation>,
    pub block_cash: BlockMonthCashObservation,
}

#[derive(Debug, Default)]
pub(super) struct BlockAssetTracker {
    initialized: bool,
    next_seq: [usize; 2],
    used_ids: HashSet<String>,
    bond_ids: Vec<String>,
    mbs_ids: Vec<String>,
    bond_prev_market: Vec<f64>,
    mbs_prev_market: Vec<f64>,
}

impl BlockAssetTracker {
    fn assign_id(&mut self, kind: usize, raw: &str) -> String {
        if !raw.is_empty() && self.used_ids.insert(raw.to_string()) {
            return raw.to_string();
        }
        let prefix = if kind == 0 { "bond" } else { "mbs" };
        loop {
            self.next_seq[kind] += 1;
            let n = self.next_seq[kind];
            let id = if raw.is_empty() {
                format!("{prefix}#{n}")
            } else {
                format!("{raw}#{n}")
            };
            if self.used_ids.insert(id.clone()) {
                return id;
            }
        }
    }

    fn ensure_initialized(&mut self, p3: &Phase3AssetTelemetry) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        for b in p3.bonds.iter().filter(|b| !b.is_new_purchase) {
            let id = self.assign_id(0, &b.raw_id);
            self.bond_ids.push(id);
            self.bond_prev_market.push(b.opening_par);
        }
        for m in p3.mbs.iter().filter(|m| !m.is_new_purchase) {
            let id = self.assign_id(1, &m.raw_id);
            self.mbs_ids.push(id);
            self.mbs_prev_market.push(m.opening_balance);
        }
    }
}

pub(super) struct CaptureInputs<'a> {
    pub scenario_id: usize,
    pub block_id: &'a str,
    pub month: u32,
    pub opening_cash: f64,
    pub liability_net_cash_flow: f64,
    pub hedge_net_settlement: f64,
    pub realized_gains: f64,
    pub portfolio: &'a AssetPortfolio,
    pub phase3: Option<Phase3AssetTelemetry>,
    pub phase4: Option<Phase4ValuationTelemetry>,
}

fn scatter_mv(len: usize, slots: &[usize], mvs: &[f64]) -> Vec<f64> {
    let mut out = vec![0.0; len];
    for (pos, &slot) in slots.iter().enumerate() {
        if let (Some(dst), Some(&mv)) = (out.get_mut(slot), mvs.get(pos)) {
            *dst = mv;
        }
    }
    out
}

fn push_events(flags: &[(bool, AssetEventKind)]) -> Vec<AssetEventKind> {
    let mut events: Vec<AssetEventKind> = flags
        .iter()
        .filter_map(|&(f, ev)| f.then_some(ev))
        .collect();
    if events.is_empty() {
        events.push(AssetEventKind::Revaluation);
    }
    events
}

pub(super) fn build_block_month_capture(
    inp: CaptureInputs<'_>,
    tracker: &mut BlockAssetTracker,
) -> BlockMonthAssetCapture {
    let mut block_cash = BlockMonthCashObservation {
        scenario_id: inp.scenario_id,
        block_id: inp.block_id.to_string(),
        month: inp.month,
        opening_cash: inp.opening_cash,
        liability_net_cash_flow: inp.liability_net_cash_flow,
        hedge_net_settlement: inp.hedge_net_settlement,
        closing_cash: inp.portfolio.cash,
        reported_book_value: inp.portfolio.book_value,
        reported_market_value: inp.portfolio.market_value,
        reported_realized_gains: inp.realized_gains,
        policy_loans: inp.portfolio.policy_loans,
        hedge_open_swap_mtm: inp.portfolio.hedge_open_swap_mtm(),
        ..BlockMonthCashObservation::default()
    };

    let mut holdings = Vec::new();
    if let (Some(p3), Some(p4)) = (inp.phase3, inp.phase4) {
        tracker.ensure_initialized(&p3);
        let bond_mvs = scatter_mv(
            p3.bonds.len(),
            &p3.surviving_bond_slots,
            &p4.bond_closing_mv,
        );
        let mbs_mvs = scatter_mv(p3.mbs.len(), &p3.surviving_mbs_slots, &p4.mbs_closing_mv);
        holdings.reserve(p3.bonds.len() + p3.mbs.len());
        let mut slot_bond_ids = Vec::with_capacity(p3.bonds.len());
        let mut slot_mbs_ids = Vec::with_capacity(p3.mbs.len());

        for (idx, b) in p3.bonds.iter().enumerate() {
            let (holding_id, opening_market) = if b.is_new_purchase {
                (tracker.assign_id(0, &b.raw_id), 0.0)
            } else {
                (tracker.bond_ids[idx].clone(), tracker.bond_prev_market[idx])
            };
            slot_bond_ids.push(holding_id.clone());
            let closing_market = bond_mvs[idx];
            let events = push_events(&[
                (b.is_new_purchase, AssetEventKind::Reinvestment),
                (b.is_new_purchase, AssetEventKind::Purchase),
                (b.forced_sale, AssetEventKind::ForcedSale),
                (b.matured_par > 0.0, AssetEventKind::Maturity),
                (b.pik_capitalized > 0.0, AssetEventKind::PikCapitalization),
                (b.coupon_paid > 0.0, AssetEventKind::Coupon),
            ]);
            let unrealized_revaluation = closing_market
                - (opening_market + b.purchase_cost
                    - b.sale_proceeds
                    - b.matured_par
                    - b.dust_writeoff
                    + b.realized_gl);
            holdings.push(HoldingMonthAssetObservation {
                scenario_id: inp.scenario_id,
                block_id: inp.block_id.to_string(),
                month: inp.month,
                holding_id,
                asset_class: b.asset_class.clone(),
                events,
                opening_units: b.opening_par,
                purchases_units: b.purchase_cost,
                pik_capitalization_units: b.pik_capitalized,
                sales_units: b.sale_par,
                defaults_units: b.dust_writeoff,
                maturities_units: b.matured_par,
                closing_units: b.closing_par,
                opening_book: b.opening_par,
                purchase_cost: b.purchase_cost,
                book_sold: b.sale_book,
                matured_book: b.matured_par,
                defaults_book: b.dust_writeoff,
                closing_book: b.closing_par,
                opening_market,
                sale_proceeds: b.sale_proceeds,
                matured_principal: b.matured_par,
                defaults_market: b.dust_writeoff,
                realized_gain_loss: b.realized_gl,
                unrealized_revaluation,
                closing_market,
                coupon_accrued: b.coupon_paid,
                coupon_paid: b.coupon_paid,
                ..HoldingMonthAssetObservation::default()
            });
        }

        for (idx, m) in p3.mbs.iter().enumerate() {
            let (holding_id, opening_market) = if m.is_new_purchase {
                (tracker.assign_id(1, &m.raw_id), 0.0)
            } else {
                (tracker.mbs_ids[idx].clone(), tracker.mbs_prev_market[idx])
            };
            slot_mbs_ids.push(holding_id.clone());
            let closing_market = mbs_mvs[idx];
            let events = push_events(&[
                (m.is_new_purchase, AssetEventKind::Reinvestment),
                (m.is_new_purchase, AssetEventKind::Purchase),
                (
                    m.scheduled_principal > 0.0,
                    AssetEventKind::ScheduledAmortization,
                ),
                (m.prepayment > 0.0, AssetEventKind::Prepayment),
                (m.defaults > 0.0, AssetEventKind::Default),
                (m.recovery > 0.0, AssetEventKind::Recovery),
                (m.interest > 0.0, AssetEventKind::Coupon),
            ]);
            let paydowns = m.scheduled_principal + m.prepayment;
            let defaults_total = m.defaults + m.dust_writeoff;
            let unrealized_revaluation =
                closing_market - (opening_market + m.purchase_cost - paydowns - defaults_total);
            holdings.push(HoldingMonthAssetObservation {
                scenario_id: inp.scenario_id,
                block_id: inp.block_id.to_string(),
                month: inp.month,
                holding_id,
                asset_class: m.asset_class.clone(),
                events,
                opening_units: m.opening_balance,
                purchases_units: m.purchase_cost,
                scheduled_amortization_units: m.scheduled_principal,
                prepayments_units: m.prepayment,
                defaults_units: defaults_total,
                closing_units: m.closing_balance,
                opening_book: m.opening_balance,
                purchase_cost: m.purchase_cost,
                principal_paydowns_book: paydowns,
                defaults_book: defaults_total,
                closing_book: m.closing_balance,
                opening_market,
                principal_paydowns_cash: paydowns,
                defaults_market: defaults_total,
                unrealized_revaluation,
                closing_market,
                coupon_accrued: m.interest,
                coupon_paid: m.interest,
                ..HoldingMonthAssetObservation::default()
            });
        }

        tracker.bond_ids = p3
            .surviving_bond_slots
            .iter()
            .map(|&s| slot_bond_ids[s].clone())
            .collect();
        tracker.bond_prev_market = p3
            .surviving_bond_slots
            .iter()
            .map(|&s| bond_mvs[s])
            .collect();
        tracker.mbs_ids = p3
            .surviving_mbs_slots
            .iter()
            .map(|&s| slot_mbs_ids[s].clone())
            .collect();
        tracker.mbs_prev_market = p3.surviving_mbs_slots.iter().map(|&s| mbs_mvs[s]).collect();

        block_cash.coupons_paid = p3.coupons_paid;
        block_cash.mbs_interest = p3.mbs_interest;
        block_cash.mbs_principal = p3.mbs_principal;
        block_cash.mbs_recoveries = p3.mbs_recoveries;
        block_cash.swap_net_settlement = p3.swap_net_settlement;
        block_cash.bond_maturities = p3.bond_maturities;
        block_cash.sale_proceeds = p3.sale_proceeds;
        block_cash.purchase_cost = p3.purchase_cost;
        block_cash.forced_sales_count = p3.forced_sales_count;
        block_cash.reinvestment_purchases_count = p3.reinvestment_purchases_count;
        block_cash.swap_mtm = p4.swap_mtm;
    }

    BlockMonthAssetCapture {
        holdings,
        block_cash,
    }
}

pub(super) fn reconcile_alm_assets(
    scenario_id: usize,
    captures: &BTreeMap<(String, u32), BlockMonthAssetCapture>,
    block_results: &HashMap<String, Vec<MonthlyBlockResult>>,
    numerical_policy: &NumericalPolicy,
) -> Result<AssetVerificationReport, String> {
    use actuarial_math::common::{
        AssetEventKind, AssetReconciliationException, AssetReconciliationExceptionKind as K,
        MAX_STORED_ASSET_EXCEPTIONS,
    };
    let mut holdings = Vec::new();
    let mut block_cash = Vec::new();
    for cap in captures.values() {
        holdings.extend(cap.holdings.iter().cloned());
        block_cash.push(cap.block_cash.clone());
    }
    let mut expected_keys: std::collections::BTreeSet<(String, u32)> =
        std::collections::BTreeSet::new();
    let mut by_month: BTreeMap<u32, ReportedPortfolioAssetTotal> = BTreeMap::new();
    for &(_, month) in captures.keys() {
        by_month
            .entry(month)
            .or_insert_with(|| ReportedPortfolioAssetTotal {
                scenario_id,
                month,
                ..ReportedPortfolioAssetTotal::default()
            });
    }
    for (block_id, results) in block_results {
        for r in results.iter().filter(|r| r.month > 0) {
            expected_keys.insert((block_id.clone(), r.month));
            let tot = by_month
                .entry(r.month)
                .or_insert_with(|| ReportedPortfolioAssetTotal {
                    scenario_id,
                    month: r.month,
                    ..ReportedPortfolioAssetTotal::default()
                });
            tot.reported_cash += r.ending_asset_portfolio.cash;
            tot.reported_book_value += r.ending_asset_portfolio.book_value;
            tot.reported_market_value += r.ending_asset_portfolio.market_value;
            tot.reported_realized_gains += r.realized_gains;
        }
    }
    let totals: Vec<ReportedPortfolioAssetTotal> = by_month.into_values().collect();
    let mut report = reconcile_assets(&holdings, &block_cash, &totals, numerical_policy)?;

    // Determine numerical PortfolioTieOutMismatch months from full totals (never from
    // `report.exceptions`, which may already be truncated to MAX_STORED_ASSET_EXCEPTIONS).
    use actuarial_math::common::asset_reconciliation::{
        ASSET_CASH_FLOW_METRIC_ID, ASSET_VALUE_METRIC_ID,
    };
    use actuarial_math::common::compare_deterministic_value;
    let cash_rule = numerical_policy
        .metric(ASSET_CASH_FLOW_METRIC_ID)?
        .deterministic
        .as_ref()
        .ok_or_else(|| {
            format!("metric `{ASSET_CASH_FLOW_METRIC_ID}` missing deterministic rule")
        })?;
    let val_rule = numerical_policy
        .metric(ASSET_VALUE_METRIC_ID)?
        .deterministic
        .as_ref()
        .ok_or_else(|| format!("metric `{ASSET_VALUE_METRIC_ID}` missing deterministic rule"))?;
    let mut port_sum: BTreeMap<u32, (f64, f64, f64, f64)> = BTreeMap::new();
    for b in &block_cash {
        if !b.all_floats_finite() {
            continue;
        }
        let ps = port_sum.entry(b.month).or_insert((0.0, 0.0, 0.0, 0.0));
        ps.0 += b.closing_cash;
        ps.1 += b.reported_book_value;
        ps.2 += b.reported_market_value;
        ps.3 += b.reported_realized_gains;
    }
    let mut numerical_portfolio_months: std::collections::BTreeSet<u32> =
        std::collections::BTreeSet::new();
    for pt in &totals {
        if ![
            pt.reported_cash,
            pt.reported_book_value,
            pt.reported_market_value,
            pt.reported_realized_gains,
        ]
        .into_iter()
        .all(f64::is_finite)
        {
            continue;
        }
        let (sc_cash, sc_book, sc_mkt, sc_gl) = port_sum
            .get(&pt.month)
            .copied()
            .unwrap_or((0.0, 0.0, 0.0, 0.0));
        let any_mismatch = [
            (cash_rule, sc_cash, pt.reported_cash),
            (val_rule, sc_book, pt.reported_book_value),
            (val_rule, sc_mkt, pt.reported_market_value),
            (cash_rule, sc_gl, pt.reported_realized_gains),
        ]
        .into_iter()
        .any(|(rule, exp, act)| !compare_deterministic_value(rule, exp, act).is_passed());
        if any_mismatch {
            numerical_portfolio_months.insert(pt.month);
        }
    }

    let mut coverage_added = 0usize;
    for (block_id, month) in &expected_keys {
        if !captures.contains_key(&(block_id.clone(), *month))
            && !numerical_portfolio_months.contains(month)
        {
            report.exceptions.push(AssetReconciliationException {
                scenario_id,
                block_id: block_id.clone(),
                month: *month,
                holding_id: "__block_month__".into(),
                event_kind: AssetEventKind::PortfolioTieOut,
                kind: K::PortfolioTieOutMismatch,
                expected: Some(1.0),
                actual: Some(0.0),
                abs_diff: Some(1.0),
                reason: format!("missing asset capture for block `{block_id}` at m{month}"),
            });
            coverage_added += 1;
        }
    }
    for (block_id, month) in captures.keys() {
        if !expected_keys.contains(&(block_id.clone(), *month))
            && !numerical_portfolio_months.contains(month)
        {
            report.exceptions.push(AssetReconciliationException {
                scenario_id,
                block_id: block_id.clone(),
                month: *month,
                holding_id: "__block_month__".into(),
                event_kind: AssetEventKind::PortfolioTieOut,
                kind: K::PortfolioTieOutMismatch,
                expected: Some(0.0),
                actual: Some(1.0),
                abs_diff: Some(1.0),
                reason: format!(
                    "unexpected capture-only asset observation for block `{block_id}` at m{month}"
                ),
            });
            coverage_added += 1;
        }
    }
    if coverage_added > 0 {
        report.exceptions.sort_by(|a, b| {
            (
                a.scenario_id,
                a.kind == K::CohortMaterialityBreached,
                a.block_id.as_str(),
                a.month,
                a.holding_id.as_str(),
                a.kind,
            )
                .cmp(&(
                    b.scenario_id,
                    b.kind == K::CohortMaterialityBreached,
                    b.block_id.as_str(),
                    b.month,
                    b.holding_id.as_str(),
                    b.kind,
                ))
        });
        *report
            .exception_counts_by_kind
            .entry(K::PortfolioTieOutMismatch)
            .or_insert(0) += coverage_added;
        report.total_exception_count += coverage_added;
        report.exceptions_truncated = report.total_exception_count > MAX_STORED_ASSET_EXCEPTIONS;
        report.exceptions.truncate(MAX_STORED_ASSET_EXCEPTIONS);
        report.first_differing_event = report.exceptions.first().cloned();
        report.ast03_passed = false;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::asset_model::SimpleAssetModel;
    use crate::alm::bond_portfolio::{
        BondHolding, BondPortfolioAssetModel, ReinvestmentAllocation,
    };
    use crate::alm::credited_rate::PriorMonthEarned;
    use crate::alm::mbs::{DefaultModel, MbsHolding};
    use crate::alm::reinvestment::LiquidationConfig;
    use crate::alm::swap::{IrsHolding, SwapDirection};
    use crate::alm::tests::test_mortality;
    use crate::alm::types::{BlockState, ContractState, EconomicScenario, MonthlyEconomicData};
    use crate::alm::yield_curve::YieldCurve;
    use crate::alm::{
        AlmOrchestrator, AlmParallelConfig, AlmRunConfig, BlockProduct, CreditedRateStrategy,
    };
    use actuarial_math::common::AssetReconciliationExceptionKind;
    use chrono::NaiveDate;
    use flexible_engine::{
        FlexibleAssumptions, LoanState, PolicyOverrides, PolicyState, UniversalLifeProduct,
    };
    use std::sync::Arc;

    fn test_econ(months: u32, with_curve: bool) -> EconomicScenario {
        let curve = with_curve.then(|| YieldCurve::new(vec![(12, 0.04), (120, 0.05)]));
        EconomicScenario {
            months: (0..=months)
                .map(|month| MonthlyEconomicData {
                    month,
                    risk_free_rate: 0.04,
                    credit_spread: 0.01,
                    yield_curve: curve.clone(),
                    factor_values: None,
                    derived: Vec::new(),
                    equity_return: Some(0.0),
                })
                .collect(),
        }
    }

    fn mk_block(id: &str, prem: f64, av: f64, loan: f64, port: AssetPortfolio) -> BlockState {
        let d = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut st = PolicyState::with_details(av, 100_000.0, 40);
        if loan > 0.0 {
            st.loan_state = Some(LoanState {
                loan_balance: loan,
                loaned_av: loan,
                accrued_interest: 0.0,
                overloan: false,
            });
        }
        BlockState {
            block_id: id.into(),
            policies: vec![super::super::types::PolicyStateEntry {
                policy_id: format!("{id}_P1"),
                product_id: "UL_AST".into(),
                product_key: "ul_k".into(),
                issue_date: d,
                state: st,
                overrides: PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: prem,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                vul_returns: None,
                contract: ContractState::None,
            }],
            asset_portfolio: port,
            credited_rates: BTreeMap::new(),
            credited_rate_histories: BTreeMap::new(),
            credited_rate_history: Vec::new(),
            earned_rate_history: Vec::new(),
            month_results: Vec::new(),
            dividend_scales: BTreeMap::new(),
        }
    }

    fn mk_bond(id: &str, par: f64, coupon: f64, rem: u32, pik: f64) -> BondHolding {
        BondHolding {
            holding_id: id.into(),
            par_value: par,
            coupon_rate: coupon,
            remaining_months: rem,
            purchase_yield: 0.04,
            rating: "1".into(),
            asset_class: "Corporate".into(),
            purchase_spread: 0.01,
            purchase_month: 0,
            default_charge: 0.0,
            expense_charge: 0.0,
            reset_interval_months: None,
            pik_fraction: pik,
            pik_rate_trigger: None,
        }
    }

    fn ul_setup() -> (
        HashMap<String, Arc<BlockProduct>>,
        HashMap<String, FlexibleAssumptions<'static>>,
    ) {
        let mort = Box::leak(Box::new(test_mortality()));
        let ul = UniversalLifeProduct::new("UL_AST", 40, 100_000.0, 1_200.0);
        (
            HashMap::from([("ul_k".into(), Arc::new(BlockProduct::UniversalLife(ul)))]),
            HashMap::from([("ul_k".into(), FlexibleAssumptions::new(mort, 0.04))]),
        )
    }

    #[test]
    fn simple_loans_hedge_continuity_and_defect_detection() {
        let (products, assump) = ul_setup();
        let mut block = mk_block(
            "BLK_S",
            1_200.0,
            10_000.0,
            2_500.0,
            AssetPortfolio::new(100_000.0),
        );
        let cfg = AlmRunConfig {
            projection_months: 2,
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            economic_scenario: test_econ(2, false),
            seed_credited_rate: 0.04,
        };
        let assets: HashMap<String, Box<dyn crate::alm::AssetModel>> =
            HashMap::from([("BLK_S".into(), Box::new(SimpleAssetModel) as _)]);
        let strat: HashMap<String, Box<dyn CreditedRateStrategy>> =
            HashMap::from([("BLK_S".into(), Box::new(PriorMonthEarned) as _)]);
        let res = AlmOrchestrator::new(products).run(
            std::slice::from_mut(&mut block),
            &cfg,
            &assets,
            &strat,
            &assump,
            None,
            None,
        );
        let rep = res.asset_verification.as_ref().expect("asset_verification");
        assert!(
            rep.all_passed() && (rep.block_months_checked, rep.total_exception_count) == (2, 0)
        );
        let m2 = block.month_results.last().unwrap();
        assert_eq!(
            m2.ending_asset_portfolio.book_value,
            m2.ending_asset_portfolio.market_value
        );

        // Multi-month hedge cash bridge continuity + injected AST-03 / AST-01 defect detection.
        let mut br = res.block_results;
        let mut tracker = BlockAssetTracker::default();
        let (mut p1, mut p2) = (AssetPortfolio::new(1_040.0), AssetPortfolio::new(1_035.0));
        (
            p1.book_value,
            p1.market_value,
            p2.book_value,
            p2.market_value,
        ) = (1_040.0, 1_040.0, 1_035.0, 1_035.0);
        let cap1 = build_block_month_capture(
            CaptureInputs {
                scenario_id: 0,
                block_id: "BLK_S",
                month: 1,
                opening_cash: 1_000.0,
                liability_net_cash_flow: 10.0,
                hedge_net_settlement: 30.0,
                realized_gains: 0.0,
                portfolio: &p1,
                phase3: None,
                phase4: None,
            },
            &mut tracker,
        );
        let cap2 = build_block_month_capture(
            CaptureInputs {
                scenario_id: 0,
                block_id: "BLK_S",
                month: 2,
                opening_cash: 1_040.0,
                liability_net_cash_flow: 0.0,
                hedge_net_settlement: -5.0,
                realized_gains: 0.0,
                portfolio: &p2,
                phase3: None,
                phase4: None,
            },
            &mut tracker,
        );
        for (idx, p) in [(1, p1), (2, p2)] {
            br.get_mut("BLK_S").unwrap()[idx].ending_asset_portfolio = p;
        }
        let pol = NumericalPolicy::default_policy();
        let mut caps = BTreeMap::from([(("BLK_S".into(), 1), cap1), (("BLK_S".into(), 2), cap2)]);
        assert!(
            reconcile_alm_assets(0, &caps, &br, &pol)
                .unwrap()
                .all_passed()
        );

        br.get_mut("BLK_S").unwrap()[2].ending_asset_portfolio.cash += 50.0;
        let bad_port = reconcile_alm_assets(0, &caps, &br, &pol).unwrap();
        assert!(
            !bad_port.ast03_passed
                && bad_port
                    .exception_counts_by_kind
                    .contains_key(&AssetReconciliationExceptionKind::PortfolioTieOutMismatch)
        );

        caps.get_mut(&("BLK_S".into(), 1))
            .unwrap()
            .holdings
            .push(HoldingMonthAssetObservation {
                scenario_id: 0,
                block_id: "BLK_S".into(),
                month: 1,
                holding_id: "BAD_H".into(),
                asset_class: "Corporate".into(),
                opening_units: 100.0,
                closing_units: 100.0,
                opening_book: 100.0,
                closing_book: 90.0,
                opening_market: 100.0,
                closing_market: 100.0,
                ..Default::default()
            });
        assert!(
            !reconcile_alm_assets(0, &caps, &br, &pol)
                .unwrap()
                .ast01_passed
        );
    }

    #[test]
    fn bond_portfolio_lifecycle_and_eqv_seq_parallel_0ulp_parity() {
        let (products, assump) = ul_setup();
        let cfg = AlmRunConfig {
            projection_months: 4,
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            economic_scenario: test_econ(4, true),
            seed_credited_rate: 0.04,
        };
        let mk_model = |liq: bool| {
            let mut m = BondPortfolioAssetModel::new();
            m.reinvestment_threshold = 5_000.0;
            m.reinvestment_allocation = ReinvestmentAllocation {
                allocations: vec![(60, 0.5), (120, 0.5)],
            };
            if liq {
                m.liquidation = Some(LiquidationConfig::default());
            }
            m
        };
        let build_blocks = || {
            let mut mbs = MbsHolding::new(20_000.0, 20_000.0, 0.055, 120, 120, "1", "MBS");
            mbs.holding_id = "MBS_1".into();
            mbs.default_model = Some(DefaultModel {
                recovery_lag_months: 1,
                ..DefaultModel::non_agency(0.06, 0.50)
            });
            let p1 = AssetPortfolio {
                bonds: vec![
                    mk_bond("BND_MAT", 15_000.0, 0.045, 2, 0.0),
                    mk_bond("BND_PIK", 25_000.0, 0.05, 60, 0.5),
                ],
                mbs: vec![mbs],
                swaps: vec![IrsHolding::new(
                    10_000.0,
                    0.05,
                    SwapDirection::ReceiveFixed,
                    24,
                    "s",
                )],
                ..AssetPortfolio::new(12_000.0)
            };
            let p2 = AssetPortfolio {
                bonds: vec![mk_bond("BND_SELL", 30_000.0, 0.03, 36, 0.0)],
                ..AssetPortfolio::new(-8_000.0)
            };
            vec![
                mk_block("BLK_POS", 60_000.0, 20_000.0, 0.0, p1),
                mk_block("BLK_NEG", 0.0, 50_000.0, 0.0, p2),
            ]
        };

        let mut runs = Vec::new();
        for thresh in [usize::MAX, 1] {
            let orch = AlmOrchestrator::with_parallel_config(
                products.clone(),
                AlmParallelConfig {
                    block_parallel_threshold: thresh,
                    policy_parallel_threshold: usize::MAX,
                },
            );
            let assets: HashMap<String, Box<dyn crate::alm::AssetModel>> = HashMap::from([
                ("BLK_POS".into(), Box::new(mk_model(true)) as _),
                ("BLK_NEG".into(), Box::new(mk_model(true)) as _),
            ]);
            let strat: HashMap<String, Box<dyn CreditedRateStrategy>> = HashMap::from([
                ("BLK_POS".into(), Box::new(PriorMonthEarned) as _),
                ("BLK_NEG".into(), Box::new(PriorMonthEarned) as _),
            ]);
            let mut blocks = build_blocks();
            runs.push(orch.run(&mut blocks, &cfg, &assets, &strat, &assump, None, None));
        }

        let (seq, par) = (
            runs[0].asset_verification.as_ref().unwrap(),
            runs[1].asset_verification.as_ref().unwrap(),
        );
        assert!(seq.all_passed(), "seq failed: {seq:#?}");
        assert_eq!(seq, par);
        assert!(
            seq.holdings_checked > 0
                && seq.block_scopes.iter().any(|s| s.forced_sales_count > 0)
                && seq
                    .block_scopes
                    .iter()
                    .any(|s| s.reinvestment_purchases_count > 0)
        );
        for bid in ["BLK_POS", "BLK_NEG"] {
            for (a, b) in runs[0].block_results[bid]
                .iter()
                .zip(runs[1].block_results[bid].iter())
            {
                assert_eq!(
                    (
                        a.ending_asset_portfolio.cash.to_bits(),
                        a.ending_asset_portfolio.book_value.to_bits(),
                        a.ending_asset_portfolio.market_value.to_bits(),
                        a.realized_gains.to_bits()
                    ),
                    (
                        b.ending_asset_portfolio.cash.to_bits(),
                        b.ending_asset_portfolio.book_value.to_bits(),
                        b.ending_asset_portfolio.market_value.to_bits(),
                        b.realized_gains.to_bits()
                    )
                );
            }
        }

        let mut leg_blk = mk_block(
            "BLK_LEG",
            0.0,
            10_000.0,
            0.0,
            AssetPortfolio {
                bonds: vec![mk_bond("LEG_B1", 10_000.0, 0.04, 24, 0.0)],
                ..AssetPortfolio::new(-5_000.0)
            },
        );
        let leg = AlmOrchestrator::new(products).run(
            std::slice::from_mut(&mut leg_blk),
            &cfg,
            &HashMap::from([("BLK_LEG".into(), Box::new(mk_model(false)) as _)]),
            &HashMap::from([("BLK_LEG".into(), Box::new(PriorMonthEarned) as _)]),
            &assump,
            None,
            None,
        );
        let leg_rep = leg.asset_verification.as_ref().unwrap();
        assert!(
            leg_rep.all_passed()
                && leg_rep
                    .block_scopes
                    .iter()
                    .any(|s| s.forced_sales_count > 0)
        );
    }

    #[test]
    fn dropped_block_month_captures_fail_ast03() {
        use AssetReconciliationExceptionKind as K;
        let pol = NumericalPolicy::default_policy();
        let (products, assump) = ul_setup();
        let tmpl_cfg = AlmRunConfig {
            projection_months: 1,
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            economic_scenario: test_econ(1, false),
            seed_credited_rate: 0.04,
        };
        let mut tmpl_blk = mk_block("BLK_T", 0.0, 10_000.0, 0.0, AssetPortfolio::new(0.0));
        let tmpl_res = AlmOrchestrator::new(products.clone()).run(
            std::slice::from_mut(&mut tmpl_blk),
            &tmpl_cfg,
            &HashMap::from([("BLK_T".into(), Box::new(SimpleAssetModel) as _)]),
            &HashMap::from([("BLK_T".into(), Box::new(PriorMonthEarned) as _)]),
            &assump,
            None,
            None,
        );
        let tmpl_m = tmpl_res.block_results["BLK_T"][0].clone();
        let mk_res = |m: u32, port: AssetPortfolio| {
            let mut r = tmpl_m.clone();
            r.month = m;
            r.ending_asset_portfolio = port;
            r.realized_gains = 0.0;
            r
        };
        let mk_port = |cash: f64| {
            let mut p = AssetPortfolio::new(cash);
            p.book_value = cash;
            p.market_value = cash;
            p
        };
        let build_block = |id: &str, init_cash: f64, cf: f64| {
            let mut tr = BlockAssetTracker::default();
            let mut caps = BTreeMap::new();
            let mut res = vec![mk_res(0, mk_port(init_cash))];
            let mut cash = init_cash;
            for m in 1..=3u32 {
                let open = cash;
                cash += cf;
                let port = mk_port(cash);
                let cap = build_block_month_capture(
                    CaptureInputs {
                        scenario_id: 0,
                        block_id: id,
                        month: m,
                        opening_cash: open,
                        liability_net_cash_flow: cf,
                        hedge_net_settlement: 0.0,
                        realized_gains: 0.0,
                        portfolio: &port,
                        phase3: None,
                        phase4: None,
                    },
                    &mut tr,
                );
                caps.insert((id.to_string(), m), cap);
                res.push(mk_res(m, port));
            }
            (caps, res)
        };
        let (caps_a, res_a) = build_block("BLK_A", 1_000.0, 10.0);
        let br_a = HashMap::from([("BLK_A".to_string(), res_a)]);
        let clean = reconcile_alm_assets(0, &caps_a, &br_a, &pol).unwrap();
        assert!(clean.all_passed() && clean.portfolio_months_checked == 3);

        // Single block: drop interior m2 -> MissingInteriorBlockMonth + PortfolioTieOutMismatch.
        let mut drop2 = caps_a.clone();
        drop2.remove(&("BLK_A".into(), 2));
        let r2 = reconcile_alm_assets(0, &drop2, &br_a, &pol).unwrap();
        assert!(!r2.ast03_passed);
        assert_eq!(
            r2.exception_counts_by_kind
                .get(&K::MissingInteriorBlockMonth),
            Some(&1)
        );
        assert!(
            r2.exception_counts_by_kind
                .contains_key(&K::PortfolioTieOutMismatch)
        );

        // Leading m1 / trailing m3 -> PortfolioTieOutMismatch only.
        for m in [1u32, 3] {
            let mut d = caps_a.clone();
            d.remove(&("BLK_A".into(), m));
            let r = reconcile_alm_assets(0, &d, &br_a, &pol).unwrap();
            assert!(!r.ast03_passed);
            assert!(
                !r.exception_counts_by_kind
                    .contains_key(&K::MissingInteriorBlockMonth)
            );
            assert!(
                r.exception_counts_by_kind
                    .contains_key(&K::PortfolioTieOutMismatch)
            );
        }

        // Two blocks: drop m2 across both blocks -> 2 MissingInteriorBlockMonth + PortfolioTieOutMismatch.
        let (caps_b, res_b) = build_block("BLK_B", 500.0, 5.0);
        let mut caps_ab = caps_a.clone();
        caps_ab.extend(caps_b);
        caps_ab.retain(|&(_, m), _| m != 2);
        let br_ab = HashMap::from([
            ("BLK_A".to_string(), br_a["BLK_A"].clone()),
            ("BLK_B".to_string(), res_b),
        ]);
        let r_ab = reconcile_alm_assets(0, &caps_ab, &br_ab, &pol).unwrap();
        assert!(!r_ab.ast03_passed);
        assert_eq!(
            r_ab.exception_counts_by_kind
                .get(&K::MissingInteriorBlockMonth),
            Some(&2)
        );
        assert!(
            r_ab.exception_counts_by_kind
                .contains_key(&K::PortfolioTieOutMismatch)
        );

        // Zero-valued missing capture still fails explicitly via coverage check.
        let (caps_z, res_z) = build_block("BLK_Z", 0.0, 0.0);
        let br_z = HashMap::from([("BLK_Z".to_string(), res_z)]);
        let mut drop_z = caps_z.clone();
        drop_z.remove(&("BLK_Z".into(), 1));
        let rz = reconcile_alm_assets(0, &drop_z, &br_z, &pol).unwrap();
        assert!(!rz.ast03_passed);
        assert_eq!(
            rz.exception_counts_by_kind.get(&K::PortfolioTieOutMismatch),
            Some(&1)
        );

        // Unexpected capture-only month (zero-valued) fails explicitly.
        let mut extra = caps_z;
        let mut tr = BlockAssetTracker::default();
        extra.insert(
            ("BLK_Z".into(), 4),
            build_block_month_capture(
                CaptureInputs {
                    scenario_id: 0,
                    block_id: "BLK_Z",
                    month: 4,
                    opening_cash: 0.0,
                    liability_net_cash_flow: 0.0,
                    hedge_net_settlement: 0.0,
                    realized_gains: 0.0,
                    portfolio: &AssetPortfolio::new(0.0),
                    phase3: None,
                    phase4: None,
                },
                &mut tr,
            ),
        );
        let rex = reconcile_alm_assets(0, &extra, &br_z, &pol).unwrap();
        assert!(!rex.ast03_passed);
        assert!(
            rex.exception_counts_by_kind
                .contains_key(&K::PortfolioTieOutMismatch)
        );

        // Completely empty captures with positive-month block_results fails closed.
        let rempty = reconcile_alm_assets(0, &BTreeMap::new(), &br_a, &pol).unwrap();
        assert!(!rempty.ast03_passed);
        assert_eq!(rempty.portfolio_months_checked, 3);

        // Orchestration guard in alm/mod.rs: clearing asset_captures on completed positive-month run
        // still runs reconcile_alm_assets and fails AST-03; 0-month run stays None.
        let st_slot = Arc::new(std::sync::OnceLock::<
            Arc<crate::alm::run_state::ScenarioRunState>,
        >::new());
        struct ClearCaps(Arc<std::sync::OnceLock<Arc<crate::alm::run_state::ScenarioRunState>>>);
        impl crate::alm::events::AlmEventHandler for ClearCaps {
            fn wants(&self, k: crate::alm::events::AlmEventKind) -> bool {
                k == crate::alm::events::AlmEventKind::MonthCompleted
            }
            fn on_event(&self, e: &crate::alm::events::AlmEvent) {
                if matches!(e, crate::alm::events::AlmEvent::MonthCompleted { .. })
                    && let Some(st) = self.0.get()
                {
                    st.asset_captures.lock().unwrap().clear();
                }
            }
        }
        let mut orch = AlmOrchestrator::new(products.clone());
        orch.add_event_handler(Arc::new(ClearCaps(Arc::clone(&st_slot))));
        orch.begin_scenario_run();
        let _ = st_slot.set(orch.scenario_state());
        let mut blk = mk_block("BLK_CL", 100.0, 10_000.0, 0.0, mk_port(1_000.0));
        let cfg1 = AlmRunConfig {
            projection_months: 1,
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            economic_scenario: test_econ(1, false),
            seed_credited_rate: 0.04,
        };
        let cleared = orch.run_with_diagnostics_inner(
            std::slice::from_mut(&mut blk),
            &cfg1,
            &HashMap::from([("BLK_CL".into(), Box::new(SimpleAssetModel) as _)]),
            &HashMap::from([("BLK_CL".into(), Box::new(PriorMonthEarned) as _)]),
            &assump,
            None,
            None,
            &crate::diagnostics::DiagnosticCollector::new(),
            true,
        );
        let cleared_rep = cleared
            .asset_verification
            .as_ref()
            .expect("must fail closed");
        assert!(!cleared_rep.ast03_passed);
        assert!(
            cleared_rep
                .exception_counts_by_kind
                .contains_key(&K::PortfolioTieOutMismatch)
        );

        let mut blk0 = mk_block("BLK_0", 100.0, 10_000.0, 0.0, mk_port(1_000.0));
        let cfg0 = AlmRunConfig {
            projection_months: 0,
            projection_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            economic_scenario: test_econ(0, false),
            seed_credited_rate: 0.04,
        };
        let zero_m = AlmOrchestrator::new(products).run(
            std::slice::from_mut(&mut blk0),
            &cfg0,
            &HashMap::from([("BLK_0".into(), Box::new(SimpleAssetModel) as _)]),
            &HashMap::from([("BLK_0".into(), Box::new(PriorMonthEarned) as _)]),
            &assump,
            None,
            None,
        );
        assert!(zero_m.asset_verification.is_none());

        // [PR #824 Stage 4 regression] 120 positive-month results with cash/book/market=100.0
        // and empty captures -> exactly 360 numerical PortfolioTieOutMismatch (no redundant
        // coverage exceptions, counts NOT rebuilt from the truncated 256-entry preview).
        let br_120 = HashMap::from([(
            "BLK_120".to_string(),
            (1..=120u32).map(|m| mk_res(m, mk_port(100.0))).collect(),
        )]);
        let r_120 = reconcile_alm_assets(0, &BTreeMap::new(), &br_120, &pol).unwrap();
        assert!(!r_120.ast03_passed && r_120.exceptions_truncated);
        assert_eq!(r_120.exceptions.len(), 256);
        assert_eq!(r_120.total_exception_count, 360);
        assert_eq!(
            r_120
                .exception_counts_by_kind
                .get(&K::PortfolioTieOutMismatch),
            Some(&360)
        );
        assert_eq!(
            r_120.exception_counts_by_kind.values().sum::<usize>(),
            r_120.total_exception_count
        );

        // 300 zero-valued positive-month results with empty captures -> 300 coverage exceptions
        // counted accurately while preview is truncated to 256.
        let br_300z = HashMap::from([(
            "BLK_300Z".to_string(),
            (1..=300u32).map(|m| mk_res(m, mk_port(0.0))).collect(),
        )]);
        let r_300z = reconcile_alm_assets(0, &BTreeMap::new(), &br_300z, &pol).unwrap();
        assert!(!r_300z.ast03_passed && r_300z.exceptions_truncated);
        assert_eq!(r_300z.exceptions.len(), 256);
        assert_eq!(r_300z.total_exception_count, 300);
        assert_eq!(
            r_300z
                .exception_counts_by_kind
                .get(&K::PortfolioTieOutMismatch),
            Some(&300)
        );
    }
}
