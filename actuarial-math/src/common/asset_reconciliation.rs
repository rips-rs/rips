//! Pure holding-month, cash bridge, and portfolio asset reconciliation
//! (`spec/asset-reconciliation/`, `#638` `AST-01..03`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::controls::{
    BasisApplicability, ControlDefinition, ControlFrequency, ControlScope, ControlSeverity,
    ProductApplicability,
};
use super::numerical::{
    CohortBiasSummary, DeterministicPointOutcome, DeterministicRule, MaterialityRule,
    NumericalPolicy, check_consistent_policy_hashes, compare_deterministic_value,
    evaluate_cohort_bias, merge_cohort_bias_summaries,
};

pub const ASSET_RECONCILIATION_EVIDENCE_KEY: &str = "asset_reconciliation";
pub const ASSET_RECONCILIATION_COHORT_ID: &str = "asset_reconciliation_bridges";
pub const ASSET_CASH_FLOW_METRIC_ID: &str = "cash_flow";
pub const ASSET_VALUE_METRIC_ID: &str = "account_value";
pub const MAX_STORED_ASSET_EXCEPTIONS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetEventKind {
    Purchase,
    Sale,
    ForcedSale,
    Reinvestment,
    Coupon,
    PikCapitalization,
    ScheduledAmortization,
    Prepayment,
    Default,
    Recovery,
    Maturity,
    Impairment,
    Revaluation,
    SwapSettlement,
    HedgeSettlement,
    LiabilityTransfer,
    Expense,
    InternalTransfer,
    SettlementTiming,
    OpeningContinuity,
    PortfolioTieOut,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HoldingMonthAssetObservation {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub holding_id: String,
    pub asset_class: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<AssetEventKind>,
    pub opening_units: f64,
    pub purchases_units: f64,
    pub pik_capitalization_units: f64,
    pub sales_units: f64,
    pub scheduled_amortization_units: f64,
    pub prepayments_units: f64,
    pub defaults_units: f64,
    pub maturities_units: f64,
    pub closing_units: f64,
    pub opening_book: f64,
    pub purchase_cost: f64,
    pub book_amortization: f64,
    pub book_sold: f64,
    pub matured_book: f64,
    pub principal_paydowns_book: f64,
    pub defaults_book: f64,
    pub recoveries_book: f64,
    pub impairment: f64,
    pub closing_book: f64,
    pub opening_market: f64,
    pub sale_proceeds: f64,
    pub matured_principal: f64,
    pub principal_paydowns_cash: f64,
    pub defaults_market: f64,
    pub market_impairment: f64,
    pub realized_gain_loss: f64,
    pub unrealized_revaluation: f64,
    pub closing_market: f64,
    pub accrued_interest_opening: f64,
    pub coupon_accrued: f64,
    pub coupon_paid: f64,
    pub accrued_interest_sold_or_written_off: f64,
    pub accrued_interest_closing: f64,
    pub settlement_receivable_payable_delta: f64,
}

impl HoldingMonthAssetObservation {
    fn all_floats_finite(&self) -> bool {
        [
            self.opening_units,
            self.purchases_units,
            self.pik_capitalization_units,
            self.sales_units,
            self.scheduled_amortization_units,
            self.prepayments_units,
            self.defaults_units,
            self.maturities_units,
            self.closing_units,
            self.opening_book,
            self.purchase_cost,
            self.book_amortization,
            self.book_sold,
            self.matured_book,
            self.principal_paydowns_book,
            self.defaults_book,
            self.recoveries_book,
            self.impairment,
            self.closing_book,
            self.opening_market,
            self.sale_proceeds,
            self.matured_principal,
            self.principal_paydowns_cash,
            self.defaults_market,
            self.market_impairment,
            self.realized_gain_loss,
            self.unrealized_revaluation,
            self.closing_market,
            self.accrued_interest_opening,
            self.coupon_accrued,
            self.coupon_paid,
            self.accrued_interest_sold_or_written_off,
            self.accrued_interest_closing,
            self.settlement_receivable_payable_delta,
        ]
        .into_iter()
        .all(f64::is_finite)
    }

    fn primary_event(&self) -> AssetEventKind {
        self.events
            .first()
            .copied()
            .unwrap_or(AssetEventKind::Coupon)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BlockMonthCashObservation {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub opening_cash: f64,
    pub liability_net_cash_flow: f64,
    pub coupons_paid: f64,
    pub mbs_interest: f64,
    pub mbs_principal: f64,
    pub mbs_recoveries: f64,
    pub swap_net_settlement: f64,
    pub hedge_net_settlement: f64,
    pub bond_maturities: f64,
    pub sale_proceeds: f64,
    pub purchase_cost: f64,
    pub investment_expenses: f64,
    pub internal_transfers_in: f64,
    pub internal_transfers_out: f64,
    pub settlement_timing_delta: f64,
    pub closing_cash: f64,
    pub forced_sales_count: usize,
    pub reinvestment_purchases_count: usize,
    pub reported_book_value: f64,
    pub reported_market_value: f64,
    pub reported_realized_gains: f64,
    pub policy_loans: f64,
    pub swap_mtm: f64,
    pub hedge_open_swap_mtm: f64,
}

impl BlockMonthCashObservation {
    pub fn all_floats_finite(&self) -> bool {
        [
            self.opening_cash,
            self.liability_net_cash_flow,
            self.coupons_paid,
            self.mbs_interest,
            self.mbs_principal,
            self.mbs_recoveries,
            self.swap_net_settlement,
            self.hedge_net_settlement,
            self.bond_maturities,
            self.sale_proceeds,
            self.purchase_cost,
            self.investment_expenses,
            self.internal_transfers_in,
            self.internal_transfers_out,
            self.settlement_timing_delta,
            self.closing_cash,
            self.reported_book_value,
            self.reported_market_value,
            self.reported_realized_gains,
            self.policy_loans,
            self.swap_mtm,
            self.hedge_open_swap_mtm,
        ]
        .into_iter()
        .all(f64::is_finite)
    }

    pub fn expected_closing_cash(&self) -> f64 {
        self.opening_cash
            + self.liability_net_cash_flow
            + self.coupons_paid
            + self.mbs_interest
            + self.mbs_principal
            + self.mbs_recoveries
            + self.swap_net_settlement
            + self.hedge_net_settlement
            + self.bond_maturities
            + self.sale_proceeds
            - self.purchase_cost
            - self.investment_expenses
            + self.internal_transfers_in
            - self.internal_transfers_out
            + self.settlement_timing_delta
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportedPortfolioAssetTotal {
    pub scenario_id: usize,
    pub month: u32,
    pub reported_cash: f64,
    pub reported_book_value: f64,
    pub reported_market_value: f64,
    pub reported_realized_gains: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetReconciliationExceptionKind {
    UnitsRollForwardMismatch,
    BookCarryingMismatch,
    MarketValuationMismatch,
    PurchaseGainDisallowed,
    RealizedGainMismatch,
    MaturityPrincipalMismatch,
    PostMaturityBalanceRetained,
    AccruedInterestMismatch,
    NonFiniteAssetValue,
    CashBridgeMismatch,
    ConsolidatedTransferMismatch,
    MissedCashCouponOrPik,
    SettlementTimingMismatch,
    BlockBookTieOutMismatch,
    BlockMarketTieOutMismatch,
    BlockRealizedGainTieOutMismatch,
    HoldingOpeningContinuityMismatch,
    CashOpeningContinuityMismatch,
    PortfolioTieOutMismatch,
    DuplicateHoldingObservation,
    CohortMaterialityBreached,
    DuplicateBlockCashObservation,
    MissingInteriorBlockMonth,
}

impl AssetReconciliationExceptionKind {
    #[inline]
    pub const fn control_id(self) -> &'static str {
        match self {
            Self::UnitsRollForwardMismatch
            | Self::BookCarryingMismatch
            | Self::MarketValuationMismatch
            | Self::PurchaseGainDisallowed
            | Self::RealizedGainMismatch
            | Self::MaturityPrincipalMismatch
            | Self::PostMaturityBalanceRetained
            | Self::AccruedInterestMismatch
            | Self::NonFiniteAssetValue => "AST-01",
            Self::CashBridgeMismatch
            | Self::ConsolidatedTransferMismatch
            | Self::MissedCashCouponOrPik
            | Self::SettlementTimingMismatch => "AST-02",
            Self::BlockBookTieOutMismatch
            | Self::BlockMarketTieOutMismatch
            | Self::BlockRealizedGainTieOutMismatch
            | Self::HoldingOpeningContinuityMismatch
            | Self::CashOpeningContinuityMismatch
            | Self::PortfolioTieOutMismatch
            | Self::DuplicateHoldingObservation
            | Self::CohortMaterialityBreached
            | Self::DuplicateBlockCashObservation
            | Self::MissingInteriorBlockMonth => "AST-03",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssetReconciliationException {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub holding_id: String,
    pub event_kind: AssetEventKind,
    pub kind: AssetReconciliationExceptionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abs_diff: Option<f64>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AssetBlockMonthScopeSummary {
    pub scenario_id: usize,
    pub block_id: String,
    pub month: u32,
    pub holdings_count: usize,
    pub forced_sales_count: usize,
    pub reinvestment_purchases_count: usize,
    pub opening_cash: f64,
    pub closing_cash: f64,
    pub cash_bridge_diff: f64,
    pub book_tie_out_diff: f64,
    pub market_tie_out_diff: f64,
    pub realized_gains_diff: f64,
    pub exception_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssetVerificationReport {
    pub numerical_policy_hash: String,
    pub holdings_checked: usize,
    pub block_months_checked: usize,
    pub portfolio_months_checked: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_scopes: Vec<AssetBlockMonthScopeSummary>,
    pub cohort_bias: CohortBiasSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_differing_event: Option<AssetReconciliationException>,
    pub total_exception_count: usize,
    pub exceptions_truncated: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exception_counts_by_kind: BTreeMap<AssetReconciliationExceptionKind, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<AssetReconciliationException>,
    pub ast01_passed: bool,
    pub ast02_passed: bool,
    pub ast03_passed: bool,
}

impl AssetVerificationReport {
    #[inline]
    pub const fn all_passed(&self) -> bool {
        self.ast01_passed && self.ast02_passed && self.ast03_passed
    }
}

type ScopeKey = (usize, String, u32);
type HoldingKey = (usize, String, u32, String);
type PortfolioKey = (usize, u32);

struct Ctx<'a> {
    cash_rule: &'a DeterministicRule,
    val_rule: &'a DeterministicRule,
    exceptions: Vec<AssetReconciliationException>,
    scopes: BTreeMap<ScopeKey, AssetBlockMonthScopeSummary>,
    bias: Vec<(String, f64, f64, bool)>,
}

impl<'a> Ctx<'a> {
    fn scope_mut(&mut self, sid: usize, bid: &str, m: u32) -> &mut AssetBlockMonthScopeSummary {
        self.scopes
            .entry((sid, bid.to_string(), m))
            .or_insert_with(|| AssetBlockMonthScopeSummary {
                scenario_id: sid,
                block_id: bid.to_string(),
                month: m,
                ..Default::default()
            })
    }

    #[expect(clippy::too_many_arguments)]
    fn flag(
        &mut self,
        sid: usize,
        bid: &str,
        m: u32,
        hid: &str,
        ev: AssetEventKind,
        kind: AssetReconciliationExceptionKind,
        vals: (Option<f64>, Option<f64>),
        reason: impl Into<String>,
    ) {
        self.scope_mut(sid, bid, m).exception_count += 1;
        let abs_diff = match vals {
            (Some(e), Some(a)) if e.is_finite() && a.is_finite() => Some((a - e).abs()),
            _ => None,
        };
        self.exceptions.push(AssetReconciliationException {
            scenario_id: sid,
            block_id: bid.to_string(),
            month: m,
            holding_id: hid.to_string(),
            event_kind: ev,
            kind,
            expected: vals.0,
            actual: vals.1,
            abs_diff,
            reason: reason.into(),
        });
    }

    #[expect(clippy::too_many_arguments)]
    fn check(
        &mut self,
        use_cash_rule: bool,
        who: (usize, &str, u32, &str),
        ev: AssetEventKind,
        tag: &str,
        vals: (f64, f64),
        kind: AssetReconciliationExceptionKind,
        record_bias: bool,
    ) -> f64 {
        let (sid, bid, m, hid) = who;
        let (expected, actual) = vals;
        let rule = if use_cash_rule {
            self.cash_rule
        } else {
            self.val_rule
        };
        let out = compare_deterministic_value(rule, expected, actual);
        let (passed, diff) = match out {
            DeterministicPointOutcome::Passed { abs_diff, .. } => (true, abs_diff),
            DeterministicPointOutcome::FailedTolerance { abs_diff, .. } => (false, abs_diff),
            DeterministicPointOutcome::FailedNonFinite { .. } => (false, f64::NAN),
        };
        if record_bias {
            self.bias.push((
                format!("{sid}:{bid}:{m}:{hid}:{tag}"),
                expected,
                actual,
                passed,
            ));
        }
        if !passed {
            self.flag(
                sid,
                bid,
                m,
                hid,
                ev,
                kind,
                (Some(expected), Some(actual)),
                format!("{hid}: expected {expected:.6}, got {actual:.6}"),
            );
        }
        diff
    }
}

fn get_rule<'a>(
    policy: &'a NumericalPolicy,
    metric_id: &str,
) -> Result<(&'a DeterministicRule, Option<&'a MaterialityRule>), String> {
    let mp = policy.metric(metric_id)?;
    let det = mp
        .deterministic
        .as_ref()
        .ok_or_else(|| format!("metric `{metric_id}` missing deterministic rule"))?;
    Ok((det, mp.materiality.as_ref()))
}

fn exc_key(
    e: &AssetReconciliationException,
) -> (
    usize,
    bool,
    &str,
    u32,
    &str,
    AssetReconciliationExceptionKind,
) {
    (
        e.scenario_id,
        e.kind == AssetReconciliationExceptionKind::CohortMaterialityBreached,
        &e.block_id,
        e.month,
        &e.holding_id,
        e.kind,
    )
}

fn verify_holding(ctx: &mut Ctx<'_>, h: &HoldingMonthAssetObservation) {
    if !h.all_floats_finite() {
        ctx.flag(
            h.scenario_id,
            &h.block_id,
            h.month,
            &h.holding_id,
            h.primary_event(),
            AssetReconciliationExceptionKind::NonFiniteAssetValue,
            (None, None),
            format!("non-finite asset values on holding `{}`", h.holding_id),
        );
        return;
    }

    let who = (
        h.scenario_id,
        h.block_id.as_str(),
        h.month,
        h.holding_id.as_str(),
    );
    let ev = h.primary_event();

    let exp_units = h.opening_units + h.purchases_units + h.pik_capitalization_units
        - h.sales_units
        - h.scheduled_amortization_units
        - h.prepayments_units
        - h.defaults_units
        - h.maturities_units;
    ctx.check(
        false,
        who,
        ev,
        "units",
        (exp_units, h.closing_units),
        AssetReconciliationExceptionKind::UnitsRollForwardMismatch,
        false,
    );

    if (h.purchases_units > 0.0 || h.purchase_cost > 0.0)
        && h.sales_units == 0.0
        && h.sale_proceeds == 0.0
        && h.maturities_units == 0.0
        && h.matured_principal == 0.0
    {
        ctx.check(
            true,
            who,
            AssetEventKind::Purchase,
            "purchase_gain",
            (0.0, h.realized_gain_loss),
            AssetReconciliationExceptionKind::PurchaseGainDisallowed,
            false,
        );
    }

    if h.sales_units > 0.0
        || h.sale_proceeds != 0.0
        || h.book_sold != 0.0
        || h.maturities_units > 0.0
        || h.matured_principal != 0.0
    {
        let exp_realized = (h.sale_proceeds - h.book_sold) + (h.matured_principal - h.matured_book);
        let rev_ev = if h.events.contains(&AssetEventKind::ForcedSale) {
            AssetEventKind::ForcedSale
        } else if h.maturities_units > 0.0 || h.matured_principal != 0.0 {
            AssetEventKind::Maturity
        } else {
            AssetEventKind::Sale
        };
        ctx.check(
            true,
            who,
            rev_ev,
            "realized_gl",
            (exp_realized, h.realized_gain_loss),
            AssetReconciliationExceptionKind::RealizedGainMismatch,
            false,
        );
    }

    if h.maturities_units > 0.0 || h.matured_principal != 0.0 {
        ctx.check(
            true,
            who,
            AssetEventKind::Maturity,
            "maturity_principal",
            (h.maturities_units, h.matured_principal),
            AssetReconciliationExceptionKind::MaturityPrincipalMismatch,
            false,
        );
        if h.purchases_units == 0.0 && h.sales_units == 0.0 && h.opening_units == h.maturities_units
        {
            let tol = ctx.val_rule.abs_tol;
            if h.closing_units.abs() > tol
                || h.closing_book.abs() > tol
                || h.closing_market.abs() > tol
            {
                ctx.flag(
                    h.scenario_id,
                    &h.block_id,
                    h.month,
                    &h.holding_id,
                    AssetEventKind::Maturity,
                    AssetReconciliationExceptionKind::PostMaturityBalanceRetained,
                    (Some(0.0), Some(h.closing_book)),
                    "matured holding retained non-zero closing balance",
                );
            }
        }
    }

    let exp_book =
        h.opening_book + h.purchase_cost + h.pik_capitalization_units + h.book_amortization
            - h.book_sold
            - h.matured_book
            - h.principal_paydowns_book
            - h.defaults_book
            + h.recoveries_book
            - h.impairment;
    ctx.check(
        false,
        who,
        ev,
        "book",
        (exp_book, h.closing_book),
        AssetReconciliationExceptionKind::BookCarryingMismatch,
        true,
    );

    let exp_market = h.opening_market + h.purchase_cost
        - h.sale_proceeds
        - h.matured_principal
        - h.principal_paydowns_cash
        - h.defaults_market
        + h.recoveries_book
        - h.market_impairment
        + h.realized_gain_loss
        + h.unrealized_revaluation;
    ctx.check(
        false,
        who,
        AssetEventKind::Revaluation,
        "market",
        (exp_market, h.closing_market),
        AssetReconciliationExceptionKind::MarketValuationMismatch,
        false,
    );

    let exp_accrued = h.accrued_interest_opening + h.coupon_accrued
        - h.coupon_paid
        - h.accrued_interest_sold_or_written_off;
    ctx.check(
        true,
        who,
        AssetEventKind::Coupon,
        "accrued",
        (exp_accrued, h.accrued_interest_closing),
        AssetReconciliationExceptionKind::AccruedInterestMismatch,
        false,
    );
}

#[derive(Default)]
struct BlockHoldingAgg {
    count: usize,
    closing_book: f64,
    closing_market: f64,
    realized_gl: f64,
    coupons_paid: f64,
    sale_proceeds: f64,
    purchase_cost: f64,
    maturities_and_paydowns: f64,
    settlement_delta: f64,
}

/// Reconcile holding-month roll-forwards (`AST-01`), block-month cash bridges and
/// consolidated eliminations (`AST-02`), and block/continuity/portfolio tie-outs (`AST-03`).
pub fn reconcile_assets(
    holdings: &[HoldingMonthAssetObservation],
    block_cash: &[BlockMonthCashObservation],
    portfolio_totals: &[ReportedPortfolioAssetTotal],
    numerical_policy: &NumericalPolicy,
) -> Result<AssetVerificationReport, String> {
    use AssetReconciliationExceptionKind as K;

    let policy_hash = numerical_policy.compute_hash()?;
    let (cash_rule, cash_mat) = get_rule(numerical_policy, ASSET_CASH_FLOW_METRIC_ID)?;
    let (val_rule, _) = get_rule(numerical_policy, ASSET_VALUE_METRIC_ID)?;

    let mut ctx = Ctx {
        cash_rule,
        val_rule,
        exceptions: Vec::new(),
        scopes: BTreeMap::new(),
        bias: Vec::new(),
    };

    let mut seen_holdings: BTreeSet<HoldingKey> = BTreeSet::new();
    let mut by_scope: BTreeMap<ScopeKey, BlockHoldingAgg> = BTreeMap::new();
    let mut holding_seq: BTreeMap<(usize, &str, &str), Vec<&HoldingMonthAssetObservation>> =
        BTreeMap::new();

    let mut ordered_holdings: Vec<&HoldingMonthAssetObservation> = holdings.iter().collect();
    ordered_holdings.sort_by(|a, b| {
        (
            a.scenario_id,
            a.block_id.as_str(),
            a.month,
            a.holding_id.as_str(),
        )
            .cmp(&(
                b.scenario_id,
                b.block_id.as_str(),
                b.month,
                b.holding_id.as_str(),
            ))
    });

    for h in ordered_holdings {
        let hk = (
            h.scenario_id,
            h.block_id.clone(),
            h.month,
            h.holding_id.clone(),
        );
        if !seen_holdings.insert(hk) {
            ctx.flag(
                h.scenario_id,
                &h.block_id,
                h.month,
                &h.holding_id,
                h.primary_event(),
                K::DuplicateHoldingObservation,
                (Some(1.0), Some(2.0)),
                format!("duplicate observation for holding `{}`", h.holding_id),
            );
            continue;
        }
        verify_holding(&mut ctx, h);
        holding_seq
            .entry((h.scenario_id, h.block_id.as_str(), h.holding_id.as_str()))
            .or_default()
            .push(h);
        if h.all_floats_finite() {
            let agg = by_scope
                .entry((h.scenario_id, h.block_id.clone(), h.month))
                .or_default();
            agg.count += 1;
            agg.closing_book += h.closing_book;
            agg.closing_market += h.closing_market;
            agg.realized_gl += h.realized_gain_loss;
            agg.coupons_paid += h.coupon_paid;
            agg.sale_proceeds += h.sale_proceeds;
            agg.purchase_cost += h.purchase_cost;
            agg.maturities_and_paydowns += h.matured_principal + h.principal_paydowns_cash;
            agg.settlement_delta += h.settlement_receivable_payable_delta;
        }
    }

    // Holding opening continuity across consecutive months.
    for ((sid, bid, hid), mut list) in holding_seq {
        list.sort_by_key(|h| h.month);
        for w in list.windows(2) {
            let (p, n) = (w[0], w[1]);
            if n.month.checked_sub(p.month) != Some(1)
                || !p.all_floats_finite()
                || !n.all_floats_finite()
            {
                continue;
            }
            for (tag, a, b) in [
                ("units", p.closing_units, n.opening_units),
                ("book", p.closing_book, n.opening_book),
                ("market", p.closing_market, n.opening_market),
                (
                    "accrued",
                    p.accrued_interest_closing,
                    n.accrued_interest_opening,
                ),
            ] {
                ctx.check(
                    false,
                    (sid, bid, n.month, hid),
                    AssetEventKind::OpeningContinuity,
                    tag,
                    (a, b),
                    K::HoldingOpeningContinuityMismatch,
                    false,
                );
            }
        }
    }

    let mut transfers_by_pm: BTreeMap<PortfolioKey, (f64, f64, &str)> = BTreeMap::new();
    let mut port_sum: BTreeMap<PortfolioKey, (f64, f64, f64, f64)> = BTreeMap::new();
    let mut cash_seq: BTreeMap<(usize, &str), Vec<&BlockMonthCashObservation>> = BTreeMap::new();

    let mut ordered_block_cash: Vec<&BlockMonthCashObservation> = block_cash.iter().collect();
    ordered_block_cash.sort_by(|a, b| {
        (a.scenario_id, a.block_id.as_str(), a.month).cmp(&(
            b.scenario_id,
            b.block_id.as_str(),
            b.month,
        ))
    });

    let mut last_seen: Option<(usize, &str, u32)> = None;
    for b in ordered_block_cash {
        if let Some((ps, pb, pm)) = last_seen
            && ps == b.scenario_id
            && pb == b.block_id.as_str()
        {
            if b.month == pm {
                ctx.flag(
                    b.scenario_id,
                    &b.block_id,
                    b.month,
                    "__block_month__",
                    AssetEventKind::PortfolioTieOut,
                    K::DuplicateBlockCashObservation,
                    (Some(1.0), Some(2.0)),
                    format!(
                        "duplicate block-cash observation for block `{}` at m{}",
                        b.block_id, b.month
                    ),
                );
            } else if b.month.saturating_sub(pm) > 1 {
                let expected_month = pm + 1;
                ctx.flag(
                    b.scenario_id,
                    &b.block_id,
                    b.month,
                    "__block_month__",
                    AssetEventKind::OpeningContinuity,
                    K::MissingInteriorBlockMonth,
                    (Some(expected_month as f64), Some(b.month as f64)),
                    format!(
                        "missing interior block-cash month(s) on `{}` (m{} -> m{}, expected m{})",
                        b.block_id, pm, b.month, expected_month
                    ),
                );
            }
        }
        last_seen = Some((b.scenario_id, b.block_id.as_str(), b.month));
        if !b.all_floats_finite() {
            ctx.flag(
                b.scenario_id,
                &b.block_id,
                b.month,
                "__block__",
                AssetEventKind::PortfolioTieOut,
                K::NonFiniteAssetValue,
                (None, None),
                format!("non-finite block cash/asset fields on `{}`", b.block_id),
            );
            continue;
        }
        cash_seq
            .entry((b.scenario_id, b.block_id.as_str()))
            .or_default()
            .push(b);

        let sk = (b.scenario_id, b.block_id.clone(), b.month);
        let exp_cash = b.expected_closing_cash();
        let cash_diff = ctx.check(
            true,
            (b.scenario_id, &b.block_id, b.month, "__block_cash__"),
            AssetEventKind::LiabilityTransfer,
            "cash_bridge",
            (exp_cash, b.closing_cash),
            K::CashBridgeMismatch,
            true,
        );

        let agg = by_scope.get(&sk);
        if let Some(a) = agg {
            ctx.check(
                true,
                (b.scenario_id, &b.block_id, b.month, "__block_coupons__"),
                AssetEventKind::Coupon,
                "coupon_xcheck",
                (a.coupons_paid, b.coupons_paid + b.mbs_interest),
                K::MissedCashCouponOrPik,
                false,
            );
            ctx.check(
                true,
                (b.scenario_id, &b.block_id, b.month, "__block_settlement__"),
                AssetEventKind::SettlementTiming,
                "settle_xcheck",
                (a.settlement_delta, b.settlement_timing_delta),
                K::SettlementTimingMismatch,
                false,
            );
            ctx.check(
                true,
                (b.scenario_id, &b.block_id, b.month, "__block_proceeds__"),
                AssetEventKind::Sale,
                "proceeds_xcheck",
                (
                    a.sale_proceeds + a.maturities_and_paydowns,
                    b.sale_proceeds + b.bond_maturities + b.mbs_principal,
                ),
                K::CashBridgeMismatch,
                false,
            );
            ctx.check(
                true,
                (b.scenario_id, &b.block_id, b.month, "__block_purchases__"),
                AssetEventKind::Purchase,
                "purchase_xcheck",
                (a.purchase_cost, b.purchase_cost),
                K::CashBridgeMismatch,
                false,
            );
        }

        let sum_book = agg.map_or(0.0, |a| a.closing_book) + b.closing_cash + b.policy_loans;
        let sum_mkt = agg.map_or(0.0, |a| a.closing_market)
            + b.closing_cash
            + b.policy_loans
            + b.swap_mtm
            + b.hedge_open_swap_mtm;
        let sum_gl = agg.map_or(0.0, |a| a.realized_gl);

        let book_diff = ctx.check(
            false,
            (b.scenario_id, &b.block_id, b.month, "__block_book__"),
            AssetEventKind::PortfolioTieOut,
            "block_book",
            (sum_book, b.reported_book_value),
            K::BlockBookTieOutMismatch,
            true,
        );
        let mkt_diff = ctx.check(
            false,
            (b.scenario_id, &b.block_id, b.month, "__block_market__"),
            AssetEventKind::Revaluation,
            "block_mkt",
            (sum_mkt, b.reported_market_value),
            K::BlockMarketTieOutMismatch,
            false,
        );
        let gl_ev = if b.forced_sales_count > 0 {
            AssetEventKind::ForcedSale
        } else {
            AssetEventKind::Sale
        };
        let gl_diff = ctx.check(
            true,
            (b.scenario_id, &b.block_id, b.month, "__block_gl__"),
            gl_ev,
            "block_gl",
            (sum_gl, b.reported_realized_gains),
            K::BlockRealizedGainTieOutMismatch,
            false,
        );

        let sc = ctx.scope_mut(b.scenario_id, &b.block_id, b.month);
        sc.holdings_count = agg.map_or(0, |a| a.count);
        sc.forced_sales_count = b.forced_sales_count;
        sc.reinvestment_purchases_count = b.reinvestment_purchases_count;
        sc.opening_cash = b.opening_cash;
        sc.closing_cash = b.closing_cash;
        sc.cash_bridge_diff = cash_diff;
        sc.book_tie_out_diff = book_diff;
        sc.market_tie_out_diff = mkt_diff;
        sc.realized_gains_diff = gl_diff;

        let tr = transfers_by_pm.entry((b.scenario_id, b.month)).or_insert((
            0.0,
            0.0,
            b.block_id.as_str(),
        ));
        tr.0 += b.internal_transfers_in;
        tr.1 += b.internal_transfers_out;

        let ps = port_sum
            .entry((b.scenario_id, b.month))
            .or_insert((0.0, 0.0, 0.0, 0.0));
        ps.0 += b.closing_cash;
        ps.1 += b.reported_book_value;
        ps.2 += b.reported_market_value;
        ps.3 += b.reported_realized_gains;
    }

    for ((sid, bid), mut list) in cash_seq {
        list.sort_by_key(|b| b.month);
        for w in list.windows(2) {
            let (p, n) = (w[0], w[1]);
            // Non-consecutive months are not comparable for cash continuity;
            // interior block-cash gaps are flagged upstream via MissingInteriorBlockMonth.
            if n.month.checked_sub(p.month) != Some(1) {
                continue;
            }
            ctx.check(
                true,
                (sid, bid, n.month, "__block_cash__"),
                AssetEventKind::OpeningContinuity,
                "cash_cont",
                (p.closing_cash, n.opening_cash),
                K::CashOpeningContinuityMismatch,
                false,
            );
        }
    }

    for ((sid, m), (t_in, t_out, bid)) in transfers_by_pm {
        ctx.check(
            true,
            (sid, bid, m, "__consolidated_transfers__"),
            AssetEventKind::InternalTransfer,
            "transfers",
            (t_out, t_in),
            K::ConsolidatedTransferMismatch,
            false,
        );
    }

    for pt in portfolio_totals {
        if ![
            pt.reported_cash,
            pt.reported_book_value,
            pt.reported_market_value,
            pt.reported_realized_gains,
        ]
        .into_iter()
        .all(f64::is_finite)
        {
            ctx.flag(
                pt.scenario_id,
                "__portfolio__",
                pt.month,
                "__portfolio__",
                AssetEventKind::PortfolioTieOut,
                K::NonFiniteAssetValue,
                (None, None),
                "non-finite portfolio asset total",
            );
            continue;
        }
        let (sc_cash, sc_book, sc_mkt, sc_gl) = port_sum
            .get(&(pt.scenario_id, pt.month))
            .copied()
            .unwrap_or((0.0, 0.0, 0.0, 0.0));
        for (tag, use_cash, exp, act) in [
            ("cash", true, sc_cash, pt.reported_cash),
            ("book", false, sc_book, pt.reported_book_value),
            ("market", false, sc_mkt, pt.reported_market_value),
            ("gl", true, sc_gl, pt.reported_realized_gains),
        ] {
            ctx.check(
                use_cash,
                (pt.scenario_id, "__portfolio__", pt.month, "__portfolio__"),
                AssetEventKind::PortfolioTieOut,
                tag,
                (exp, act),
                K::PortfolioTieOutMismatch,
                false,
            );
        }
    }

    let cohort_bias = evaluate_cohort_bias(ASSET_RECONCILIATION_COHORT_ID, &ctx.bias, cash_mat);
    if cohort_bias.materiality_breached {
        let scenario_id = holdings
            .iter()
            .map(|h| h.scenario_id)
            .chain(block_cash.iter().map(|b| b.scenario_id))
            .min()
            .unwrap_or(0);
        let mut reason = cohort_bias.breach_reasons.join("; ");
        if let Some(worst) = &cohort_bias.worst_record_id {
            if !reason.is_empty() {
                reason.push_str("; ");
            }
            reason.push_str("worst=");
            reason.push_str(worst);
        }
        // Push directly onto exceptions so no phantom block_scopes entry is created.
        ctx.exceptions.push(AssetReconciliationException {
            scenario_id,
            block_id: "__cohort__".into(),
            month: 0,
            holding_id: "__cohort__".into(),
            event_kind: AssetEventKind::PortfolioTieOut,
            kind: K::CohortMaterialityBreached,
            expected: None,
            actual: None,
            abs_diff: None,
            reason,
        });
    }
    ctx.exceptions.sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
    let mut exception_counts_by_kind = BTreeMap::new();
    let (mut f1, mut f2, mut f3) = (false, false, false);
    for exc in &ctx.exceptions {
        *exception_counts_by_kind.entry(exc.kind).or_insert(0) += 1;
        match exc.kind.control_id() {
            "AST-01" => f1 = true,
            "AST-02" => f2 = true,
            _ => f3 = true,
        }
    }

    let first_differing_event = ctx.exceptions.first().cloned();
    let total_exception_count = ctx.exceptions.len();
    let exceptions_truncated = total_exception_count > MAX_STORED_ASSET_EXCEPTIONS;
    ctx.exceptions.truncate(MAX_STORED_ASSET_EXCEPTIONS);

    Ok(AssetVerificationReport {
        numerical_policy_hash: policy_hash,
        holdings_checked: holdings.len(),
        block_months_checked: block_cash.len(),
        portfolio_months_checked: portfolio_totals.len(),
        block_scopes: ctx.scopes.into_values().collect(),
        cohort_bias,
        first_differing_event,
        total_exception_count,
        exceptions_truncated,
        exception_counts_by_kind,
        exceptions: ctx.exceptions,
        ast01_passed: !f1,
        ast02_passed: !f2,
        ast03_passed: !f3,
    })
}

/// Merge per-scenario [`AssetVerificationReport`]s across completed scenarios (`#638` PR 3).
pub fn merge_scenario_asset_reports(
    reports: &[&AssetVerificationReport],
    numerical_policy: &NumericalPolicy,
) -> Result<AssetVerificationReport, String> {
    if reports.is_empty() {
        return reconcile_assets(&[], &[], &[], numerical_policy);
    }
    let expected_hash = numerical_policy.compute_hash()?;
    check_consistent_policy_hashes(
        "asset",
        &expected_hash,
        reports
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.numerical_policy_hash.as_str())),
    )?;
    if reports.len() == 1 {
        return Ok(reports[0].clone());
    }
    let cf_metric = numerical_policy.metric(ASSET_CASH_FLOW_METRIC_ID)?;
    let mut merged = reports[0].clone();
    merged.numerical_policy_hash = expected_hash;
    for r in &reports[1..] {
        merged.holdings_checked += r.holdings_checked;
        merged.block_months_checked += r.block_months_checked;
        merged.portfolio_months_checked += r.portfolio_months_checked;
        merged.block_scopes.extend(r.block_scopes.iter().cloned());
        merged.total_exception_count += r.total_exception_count;
        merged.exceptions_truncated |= r.exceptions_truncated;
        for (&kind, &cnt) in &r.exception_counts_by_kind {
            *merged.exception_counts_by_kind.entry(kind).or_insert(0) += cnt;
        }
        merged.exceptions.extend(r.exceptions.iter().cloned());
        merged.ast01_passed &= r.ast01_passed;
        merged.ast02_passed &= r.ast02_passed;
        merged.ast03_passed &= r.ast03_passed;
    }
    merged.block_scopes.sort_by(|a, b| {
        (a.scenario_id, a.block_id.as_str()).cmp(&(b.scenario_id, b.block_id.as_str()))
    });
    let cbs: Vec<&CohortBiasSummary> = reports.iter().map(|r| &r.cohort_bias).collect();
    merged.cohort_bias = merge_cohort_bias_summaries(
        ASSET_RECONCILIATION_COHORT_ID,
        &cbs,
        cf_metric.materiality.as_ref(),
        None,
    );
    if merged.cohort_bias.materiality_breached
        && !merged
            .exception_counts_by_kind
            .contains_key(&AssetReconciliationExceptionKind::CohortMaterialityBreached)
    {
        let scenario_id = merged
            .block_scopes
            .iter()
            .map(|s| s.scenario_id)
            .min()
            .unwrap_or(0);
        let mut reason = merged.cohort_bias.breach_reasons.join("; ");
        if let Some(worst) = &merged.cohort_bias.worst_record_id {
            if !reason.is_empty() {
                reason.push_str("; ");
            }
            reason.push_str("worst=");
            reason.push_str(worst);
        }
        merged.exceptions.push(AssetReconciliationException {
            scenario_id,
            block_id: "__cohort__".into(),
            month: 0,
            holding_id: "__cohort__".into(),
            event_kind: AssetEventKind::PortfolioTieOut,
            kind: AssetReconciliationExceptionKind::CohortMaterialityBreached,
            expected: None,
            actual: None,
            abs_diff: None,
            reason,
        });
        *merged
            .exception_counts_by_kind
            .entry(AssetReconciliationExceptionKind::CohortMaterialityBreached)
            .or_insert(0) += 1;
        merged.total_exception_count += 1;
        merged.ast03_passed = false;
    }
    merged
        .exceptions
        .sort_by(|a, b| exc_key(a).cmp(&exc_key(b)));
    if merged.exceptions.len() > MAX_STORED_ASSET_EXCEPTIONS {
        merged.exceptions.truncate(MAX_STORED_ASSET_EXCEPTIONS);
        merged.exceptions_truncated = true;
    }
    merged.first_differing_event = merged.exceptions.first().cloned();
    Ok(merged)
}

/// Built-in `ControlDefinition`s for `#638` (`AST-01`, `AST-02`, `AST-03`).
pub fn asset_reconciliation_control_definitions() -> Vec<ControlDefinition> {
    use ControlFrequency::EndOfRun;
    use ControlScope::{Block, Policy, Run};
    [
        (
            "AST-01",
            "valuation_actuary",
            "Reconcile opening positions, purchases, sales, amortization, defaults, and maturities to closing units, book carrying value, market value, and accrued interest by holding",
            Policy,
            EndOfRun,
            "holding_units_book_market_and_accrual_roll_forward",
        ),
        (
            "AST-02",
            "alm_risk",
            "Bridge block-month cash across liabilities, coupons, principal, recoveries, swaps, hedges, purchases, sales, settlement timing, and consolidated transfer eliminations",
            Block,
            EndOfRun,
            "block_cash_bridge_and_transfer_elimination",
        ),
        (
            "AST-03",
            "alm_risk",
            "Reconcile block and scenario book, market, and realized G/L totals to portfolio and next-opening balances with holding/event attribution",
            Run,
            EndOfRun,
            "block_scenario_portfolio_asset_tie_out_and_continuity",
        ),
    ]
    .into_iter()
    .map(|(id, owner, purpose, scope, freq, rule)| ControlDefinition {
        control_id: id.into(),
        owner_role: owner.into(),
        business_purpose: purpose.into(),
        applicable_products: ProductApplicability::All,
        applicable_bases: BasisApplicability::All,
        scope,
        frequency: freq,
        severity: ControlSeverity::Required,
        comparison_rule: rule.into(),
        required_evidence: vec![ASSET_RECONCILIATION_EVIDENCE_KEY.into()],
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{AssetReconciliationExceptionKind as K, *};
    use crate::common::{
        ControlCatalog, ControlCheckInput, ControlOutcome, EvidenceBag, PublicationStatus,
        ResultQuality, derive_publication_status,
    };

    #[test]
    fn bond_purchase_at_98_and_sale_at_101_realizes_3_once_and_rejects_purchase_gain_or_double_gain()
     {
        let np = NumericalPolicy::default_policy();
        let buy = HoldingMonthAssetObservation {
            scenario_id: 0,
            block_id: "BLK_A".into(),
            month: 1,
            holding_id: "BOND_1".into(),
            asset_class: "Corporate".into(),
            events: vec![AssetEventKind::Purchase],
            opening_units: 0.0,
            purchases_units: 100.0,
            closing_units: 100.0,
            opening_book: 0.0,
            purchase_cost: 98.0,
            closing_book: 98.0,
            opening_market: 0.0,
            closing_market: 98.0,
            ..Default::default()
        };
        let cash_m1 = BlockMonthCashObservation {
            scenario_id: 0,
            block_id: "BLK_A".into(),
            month: 1,
            opening_cash: 100.0,
            purchase_cost: 98.0,
            closing_cash: 2.0,
            reported_book_value: 100.0,
            reported_market_value: 100.0,
            ..Default::default()
        };
        let sell = HoldingMonthAssetObservation {
            scenario_id: 0,
            block_id: "BLK_A".into(),
            month: 2,
            holding_id: "BOND_1".into(),
            asset_class: "Corporate".into(),
            events: vec![AssetEventKind::Sale],
            opening_units: 100.0,
            sales_units: 100.0,
            closing_units: 0.0,
            opening_book: 98.0,
            book_sold: 98.0,
            closing_book: 0.0,
            opening_market: 98.0,
            sale_proceeds: 101.0,
            realized_gain_loss: 3.0,
            closing_market: 0.0,
            ..Default::default()
        };
        let cash_m2 = BlockMonthCashObservation {
            scenario_id: 0,
            block_id: "BLK_A".into(),
            month: 2,
            opening_cash: 2.0,
            sale_proceeds: 101.0,
            closing_cash: 103.0,
            reported_book_value: 103.0,
            reported_market_value: 103.0,
            reported_realized_gains: 3.0,
            ..Default::default()
        };
        let port = vec![
            ReportedPortfolioAssetTotal {
                scenario_id: 0,
                month: 1,
                reported_cash: 2.0,
                reported_book_value: 100.0,
                reported_market_value: 100.0,
                reported_realized_gains: 0.0,
            },
            ReportedPortfolioAssetTotal {
                scenario_id: 0,
                month: 2,
                reported_cash: 103.0,
                reported_book_value: 103.0,
                reported_market_value: 103.0,
                reported_realized_gains: 3.0,
            },
        ];

        let ok = reconcile_assets(
            &[buy.clone(), sell.clone()],
            &[cash_m1.clone(), cash_m2.clone()],
            &port,
            &np,
        )
        .unwrap();
        assert!(ok.all_passed(), "expected pass: {ok:#?}");

        // Purchase recording a fake investment gain -> PurchaseGainDisallowed.
        let mut bad_buy = buy;
        bad_buy.realized_gain_loss = 2.0;
        let rep_gain = reconcile_assets(&[bad_buy], &[cash_m1], &[], &np).unwrap();
        assert!(!rep_gain.ast01_passed && !rep_gain.all_passed());
        assert!(
            rep_gain
                .exception_counts_by_kind
                .contains_key(&K::PurchaseGainDisallowed)
        );

        // Sale claiming 6 realized gain instead of 3 -> RealizedGainMismatch + BlockRealizedGainTieOutMismatch.
        let mut bad_sell = sell;
        bad_sell.realized_gain_loss = 6.0;
        bad_sell.closing_market = 3.0;
        let rep_dbl = reconcile_assets(&[bad_sell], &[cash_m2], &[], &np).unwrap();
        assert!(!rep_dbl.ast01_passed && !rep_dbl.ast03_passed);
        assert!(
            rep_dbl
                .exception_counts_by_kind
                .contains_key(&K::RealizedGainMismatch)
        );
    }

    #[test]
    fn maturity_missed_coupon_impairment_pik_and_consolidated_transfers_detect_defects() {
        let np = NumericalPolicy::default_policy();
        let mat_ok = HoldingMonthAssetObservation {
            scenario_id: 0,
            block_id: "BLK".into(),
            month: 1,
            holding_id: "BOND_MAT".into(),
            asset_class: "Corporate".into(),
            events: vec![AssetEventKind::Maturity, AssetEventKind::Coupon],
            opening_units: 100.0,
            maturities_units: 100.0,
            closing_units: 0.0,
            opening_book: 100.0,
            matured_book: 100.0,
            closing_book: 0.0,
            opening_market: 100.0,
            matured_principal: 100.0,
            closing_market: 0.0,
            coupon_accrued: 2.0,
            coupon_paid: 2.0,
            ..Default::default()
        };
        let cash_mat = BlockMonthCashObservation {
            scenario_id: 0,
            block_id: "BLK".into(),
            month: 1,
            opening_cash: 10.0,
            coupons_paid: 2.0,
            bond_maturities: 100.0,
            closing_cash: 112.0,
            reported_book_value: 112.0,
            reported_market_value: 112.0,
            ..Default::default()
        };
        assert!(
            reconcile_assets(
                std::slice::from_ref(&mat_ok),
                std::slice::from_ref(&cash_mat),
                &[],
                &np
            )
            .unwrap()
            .all_passed()
        );

        // Duplicate maturity principal in cash without matching holding -> fails AST-02 & AST-03;
        // duplicate matured_principal on the holding itself -> fails AST-01.
        let mut cash_dup_mat = cash_mat.clone();
        cash_dup_mat.bond_maturities = 200.0;
        cash_dup_mat.closing_cash = 212.0;
        let rep_dup_mat =
            reconcile_assets(std::slice::from_ref(&mat_ok), &[cash_dup_mat], &[], &np).unwrap();
        assert!(!rep_dup_mat.ast02_passed && !rep_dup_mat.ast03_passed);
        let mut hold_dup_mat = mat_ok.clone();
        hold_dup_mat.matured_principal = 200.0;
        assert!(
            !reconcile_assets(&[hold_dup_mat], std::slice::from_ref(&cash_mat), &[], &np)
                .unwrap()
                .ast01_passed
        );

        // Missed cash coupon on holding -> Accrual & Cash cross-check fail.
        let mut missed_cpn = mat_ok.clone();
        missed_cpn.coupon_paid = 0.0;
        let rep_missed_cpn =
            reconcile_assets(&[missed_cpn], std::slice::from_ref(&cash_mat), &[], &np).unwrap();
        assert!(!rep_missed_cpn.ast01_passed && !rep_missed_cpn.ast02_passed);
        assert!(
            rep_missed_cpn
                .exception_counts_by_kind
                .contains_key(&K::MissedCashCouponOrPik)
        );

        // Omitted impairment -> BookCarryingMismatch.
        let bad_imp = HoldingMonthAssetObservation {
            scenario_id: 0,
            block_id: "BLK".into(),
            month: 1,
            holding_id: "BOND_IMP".into(),
            opening_units: 100.0,
            closing_units: 100.0,
            opening_book: 100.0,
            impairment: 15.0,
            closing_book: 100.0,
            opening_market: 100.0,
            market_impairment: 15.0,
            closing_market: 85.0,
            ..Default::default()
        };
        let rep_imp = reconcile_assets(&[bad_imp], &[], &[], &np).unwrap();
        assert!(!rep_imp.ast01_passed);
        assert!(
            rep_imp
                .exception_counts_by_kind
                .contains_key(&K::BookCarryingMismatch)
        );

        // Unilateral internal transfer across blocks -> ConsolidatedTransferMismatch.
        let xfer_bad = BlockMonthCashObservation {
            scenario_id: 0,
            block_id: "BLK_XFER".into(),
            month: 1,
            opening_cash: 0.0,
            internal_transfers_in: 50.0,
            closing_cash: 50.0,
            reported_book_value: 50.0,
            reported_market_value: 50.0,
            ..Default::default()
        };
        let rep_xfer = reconcile_assets(&[], &[xfer_bad], &[], &np).unwrap();
        assert!(!rep_xfer.ast02_passed);
        assert!(
            rep_xfer
                .exception_counts_by_kind
                .contains_key(&K::ConsolidatedTransferMismatch)
        );
    }

    #[test]
    fn continuity_forced_sale_nonfinite_merge_and_controls_contract() {
        let np = NumericalPolicy::default_policy();
        let h1 = HoldingMonthAssetObservation {
            scenario_id: 0,
            block_id: "BLK".into(),
            month: 1,
            holding_id: "H1".into(),
            events: vec![AssetEventKind::ForcedSale],
            opening_units: 100.0,
            sales_units: 50.0,
            closing_units: 50.0,
            opening_book: 100.0,
            book_sold: 50.0,
            closing_book: 50.0,
            opening_market: 100.0,
            sale_proceeds: 48.0,
            realized_gain_loss: -2.0,
            closing_market: 50.0,
            ..Default::default()
        };
        let mut h2_broken_open = h1.clone();
        h2_broken_open.month = 2;
        h2_broken_open.opening_units = 60.0; // != 50.0 closing
        let rep_cont = reconcile_assets(&[h1, h2_broken_open], &[], &[], &np).unwrap();
        assert!(!rep_cont.ast03_passed);
        assert!(
            rep_cont
                .exception_counts_by_kind
                .contains_key(&K::HoldingOpeningContinuityMismatch)
        );

        // Nonfinite hard failure.
        let nan_cash = BlockMonthCashObservation {
            block_id: "BLK_NAN".into(),
            closing_cash: f64::NAN,
            ..Default::default()
        };
        let rep_nan = reconcile_assets(&[], &[nan_cash], &[], &np).unwrap();
        assert!(!rep_nan.ast01_passed && !rep_nan.all_passed());

        // ControlCatalog v2026.12.14 registers META-01..03 (46 controls); missing evidence blocks.
        assert_eq!(ControlCatalog::current().catalog_version, "2026.12.19");
        assert_eq!(ControlCatalog::current().controls.len(), 61);
        let ast_cat = ControlCatalog::try_new(
            "2026.12.11-test",
            asset_reconciliation_control_definitions(),
        )
        .unwrap();
        let inputs: BTreeMap<_, _> = ast_cat
            .controls
            .iter()
            .map(|c| {
                (
                    c.control_id.clone(),
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                )
            })
            .collect();
        let mut ev = EvidenceBag::new();
        ev.insert(ASSET_RECONCILIATION_EVIDENCE_KEY);
        assert_eq!(
            derive_publication_status(
                ResultQuality::Completed,
                &ast_cat.evaluate(&inputs, &ev),
                None
            ),
            PublicationStatus::Eligible
        );
        let miss = ast_cat.evaluate(&inputs, &EvidenceBag::new());
        assert_eq!(miss.summary.not_evaluated_required_count, 3);
        assert_eq!(
            derive_publication_status(ResultQuality::Completed, &miss, None),
            PublicationStatus::Blocked
        );
        let merged = merge_scenario_asset_reports(&[&rep_cont, &rep_nan], &np).unwrap();
        assert!(!merged.all_passed());
    }

    #[test]
    fn shuffled_block_cash_transfer_mismatch_attribution_is_invariant() {
        let np = NumericalPolicy::default_policy();
        let mk_cash = |bid: &str, m: u32, t_in: f64, t_out: f64| BlockMonthCashObservation {
            scenario_id: 0,
            block_id: bid.into(),
            month: m,
            opening_cash: 100.0,
            internal_transfers_in: t_in,
            internal_transfers_out: t_out,
            closing_cash: 100.0 + t_in - t_out,
            reported_book_value: 100.0 + t_in - t_out,
            reported_market_value: 100.0 + t_in - t_out,
            ..Default::default()
        };
        let base_cash = vec![
            mk_cash("B2", 1, 10.0, 0.0),
            mk_cash("B0", 1, 0.0, 5.0),
            mk_cash("B1", 1, 0.0, 0.0),
        ];
        let mut rev_cash = base_cash.clone();
        rev_cash.reverse();
        let rot_cash = vec![
            base_cash[1].clone(),
            base_cash[2].clone(),
            base_cash[0].clone(),
        ];

        let r1 = reconcile_assets(&[], &base_cash, &[], &np).unwrap();
        let r2 = reconcile_assets(&[], &rev_cash, &[], &np).unwrap();
        let r3 = reconcile_assets(&[], &rot_cash, &[], &np).unwrap();
        assert_eq!(r1, r2);
        assert_eq!(r1, r3);
        assert_eq!(
            serde_json::to_vec(&r1).unwrap(),
            serde_json::to_vec(&r2).unwrap()
        );
        assert_eq!(
            r1.cohort_bias.worst_record_id.as_deref(),
            Some("0:B0:1:__block_cash__:cash_bridge")
        );
        assert_eq!(r1.exceptions.len(), 1);
        assert_eq!(
            r1.exceptions[0].kind,
            AssetReconciliationExceptionKind::ConsolidatedTransferMismatch
        );
        assert_eq!(r1.exceptions[0].block_id, "B0");
    }

    #[test]
    fn cohort_materiality_breach_is_counted_and_stored() {
        let mut np = NumericalPolicy::default_policy();
        np.metrics
            .get_mut(ASSET_CASH_FLOW_METRIC_ID)
            .unwrap()
            .materiality = Some(super::super::numerical::MaterialityRule {
            max_signed_aggregate_diff: Some(0.0),
            max_signed_aggregate_rel: None,
            max_mean_signed_bias: None,
            max_directional_fraction: None,
        });
        // Lowercase block ID sorts AFTER "__cohort__" in ASCII; exc_key must still put
        // located failures ahead of CohortMaterialityBreached.
        let mk_h = |sid: usize, hid: &str| HoldingMonthAssetObservation {
            scenario_id: sid,
            block_id: "ul_standard".into(),
            month: 1,
            holding_id: hid.into(),
            opening_units: 10.0,
            closing_units: 10.0,
            opening_book: 100.0,
            closing_book: 100.0,
            opening_market: 100.0,
            closing_market: 101.0,
            ..Default::default()
        };
        let mk_c = |sid: usize, reported_mkt: f64| BlockMonthCashObservation {
            scenario_id: sid,
            block_id: "ul_standard".into(),
            month: 1,
            opening_cash: 10.0,
            closing_cash: 10.0,
            reported_book_value: 100.0,
            reported_market_value: reported_mkt,
            ..Default::default()
        };
        let r0 = reconcile_assets(&[mk_h(0, "H0")], &[mk_c(0, 99.0)], &[], &np).unwrap();
        assert!(!r0.ast03_passed);
        assert!(r0.cohort_bias.materiality_breached);
        assert_eq!(
            r0.block_scopes.len(),
            1,
            "no phantom __cohort__ block scope"
        );
        assert_eq!(r0.block_scopes[0].block_id, "ul_standard");
        assert_eq!(
            r0.exception_counts_by_kind.values().sum::<usize>(),
            r0.total_exception_count
        );
        assert_eq!(
            r0.exception_counts_by_kind
                .get(&AssetReconciliationExceptionKind::CohortMaterialityBreached)
                .copied(),
            Some(1)
        );
        assert_eq!(r0.first_differing_event, r0.exceptions.first().cloned());
        assert_eq!(
            r0.first_differing_event.as_ref().unwrap().block_id,
            "ul_standard"
        );
        let breach = r0
            .exceptions
            .iter()
            .find(|e| e.kind == AssetReconciliationExceptionKind::CohortMaterialityBreached)
            .unwrap();
        assert_eq!(
            (
                breach.scenario_id,
                breach.block_id.as_str(),
                breach.month,
                breach.holding_id.as_str(),
                breach.event_kind,
                breach.expected,
                breach.actual,
                breach.abs_diff,
            ),
            (
                0,
                "__cohort__",
                0,
                "__cohort__",
                AssetEventKind::PortfolioTieOut,
                None,
                None,
                None,
            )
        );
        assert!(breach.reason.contains("worst="));

        // Breach with >256 located failures: counted, truncated, ast03_passed == false.
        let many_h: Vec<_> = (0..260).map(|i| mk_h(0, &format!("H{i:03}"))).collect();
        let big = reconcile_assets(&many_h, &[mk_c(0, 99.0)], &[], &np).unwrap();
        assert!(big.exceptions_truncated);
        assert!(!big.ast03_passed);
        assert_eq!(
            big.exception_counts_by_kind
                .get(&AssetReconciliationExceptionKind::CohortMaterialityBreached)
                .copied(),
            Some(1)
        );
        assert_eq!(
            big.exception_counts_by_kind.values().sum::<usize>(),
            big.total_exception_count
        );
        assert_eq!(big.exceptions.len(), MAX_STORED_ASSET_EXCEPTIONS);

        // Merge two breached reports in reverse scenario order => kind count 2, sum holds.
        let r1 = reconcile_assets(&[mk_h(1, "H0")], &[mk_c(1, 99.0)], &[], &np).unwrap();
        let m_rev = merge_scenario_asset_reports(&[&r1, &r0], &np).unwrap();
        let m_fwd = merge_scenario_asset_reports(&[&r0, &r1], &np).unwrap();
        assert_eq!(
            m_rev
                .exception_counts_by_kind
                .get(&AssetReconciliationExceptionKind::CohortMaterialityBreached)
                .copied(),
            Some(2)
        );
        assert_eq!(
            m_rev.exception_counts_by_kind.values().sum::<usize>(),
            m_rev.total_exception_count
        );
        assert_eq!(m_rev.exceptions, m_fwd.exceptions);
        assert_eq!(
            m_rev.first_differing_event,
            m_rev.exceptions.first().cloned()
        );
        assert_eq!(m_rev.first_differing_event.as_ref().unwrap().scenario_id, 0);

        // Reverse-scenario merge overflow (>256 stored) retains lowest 256 by exc_key.
        let many_1: Vec<_> = (0..200).map(|i| mk_h(1, &format!("H{i:03}"))).collect();
        let many_0: Vec<_> = (0..200).map(|i| mk_h(0, &format!("H{i:03}"))).collect();
        let mr1 = reconcile_assets(&many_1, &[mk_c(1, 99.0)], &[], &np).unwrap();
        let mr0 = reconcile_assets(&many_0, &[mk_c(0, 99.0)], &[], &np).unwrap();
        let mm_rev = merge_scenario_asset_reports(&[&mr1, &mr0], &np).unwrap();
        let mm_fwd = merge_scenario_asset_reports(&[&mr0, &mr1], &np).unwrap();
        assert!(mm_rev.exceptions_truncated);
        assert_eq!(mm_rev.exceptions.len(), MAX_STORED_ASSET_EXCEPTIONS);
        assert_eq!(mm_rev.exceptions, mm_fwd.exceptions);
        assert_eq!(
            mm_rev.first_differing_event,
            mm_rev.exceptions.first().cloned()
        );
        assert_eq!(
            mm_rev.first_differing_event.as_ref().unwrap().scenario_id,
            0
        );
        assert_eq!(
            mm_rev.exception_counts_by_kind.values().sum::<usize>(),
            mm_rev.total_exception_count
        );
    }

    #[test]
    fn block_cash_duplicates_are_flagged_without_relaxing_checks() {
        let np = NumericalPolicy::default_policy();
        let cnt = |r: &AssetVerificationReport, k: K| {
            r.exception_counts_by_kind.get(&k).copied().unwrap_or(0)
        };
        let mk_c = |m: u32, open: f64, close: f64| BlockMonthCashObservation {
            scenario_id: 0,
            block_id: "B0".into(),
            month: m,
            opening_cash: open,
            closing_cash: close,
            reported_book_value: close,
            reported_market_value: close,
            ..Default::default()
        };
        let mk_p = |m: u32, v: f64| ReportedPortfolioAssetTotal {
            scenario_id: 0,
            month: m,
            reported_cash: v,
            reported_book_value: v,
            reported_market_value: v,
            ..Default::default()
        };

        // Duplicate with matching inflated totals -> only DuplicateBlockCashObservation.
        let dup = reconcile_assets(
            &[],
            &[mk_c(1, 10.0, 10.0), mk_c(1, 10.0, 10.0)],
            &[mk_p(1, 20.0)],
            &np,
        )
        .unwrap();
        assert_eq!(
            (
                dup.ast01_passed,
                dup.ast02_passed,
                dup.ast03_passed,
                dup.total_exception_count
            ),
            (true, true, false, 1)
        );
        assert_eq!(cnt(&dup, K::DuplicateBlockCashObservation), 1);

        // Triplicate -> 2 DuplicateBlockCashObservation exceptions.
        let tri = reconcile_assets(
            &[],
            &[
                mk_c(1, 10.0, 10.0),
                mk_c(1, 10.0, 10.0),
                mk_c(1, 10.0, 10.0),
            ],
            &[mk_p(1, 30.0)],
            &np,
        )
        .unwrap();
        assert_eq!(cnt(&tri, K::DuplicateBlockCashObservation), 2);

        // Duplicate with broken cash bridge still fails AST-02.
        let mut bad_bridge = mk_c(1, 10.0, 15.0);
        bad_bridge.reported_book_value = 15.0;
        bad_bridge.reported_market_value = 15.0;
        let br = reconcile_assets(
            &[],
            &[mk_c(1, 10.0, 10.0), bad_bridge],
            &[mk_p(1, 25.0)],
            &np,
        )
        .unwrap();
        assert!(!br.ast02_passed && !br.ast03_passed);
        assert_eq!(
            (
                cnt(&br, K::DuplicateBlockCashObservation),
                cnt(&br, K::CashBridgeMismatch)
            ),
            (1, 1)
        );

        // Valid + NaN in same month (both orders) flags both duplicate and non-finite.
        for rows in [
            [mk_c(1, 10.0, 10.0), mk_c(1, f64::NAN, 10.0)],
            [mk_c(1, f64::NAN, 10.0), mk_c(1, 10.0, 10.0)],
        ] {
            let r = reconcile_assets(&[], &rows, &[mk_p(1, 10.0)], &np).unwrap();
            assert_eq!(
                (
                    cnt(&r, K::DuplicateBlockCashObservation),
                    cnt(&r, K::NonFiniteAssetValue)
                ),
                (1, 1)
            );
        }

        // Duplicated u32::MAX must not panic/overflow.
        let max_r = reconcile_assets(
            &[],
            &[mk_c(u32::MAX, 10.0, 10.0), mk_c(u32::MAX, 10.0, 10.0)],
            &[mk_p(u32::MAX, 20.0)],
            &np,
        )
        .unwrap();
        assert_eq!(cnt(&max_r, K::DuplicateBlockCashObservation), 1);
    }

    #[test]
    fn block_cash_interior_gaps_use_last_seen_month() {
        let np = NumericalPolicy::default_policy();
        let cnt = |r: &AssetVerificationReport, k: K| {
            r.exception_counts_by_kind.get(&k).copied().unwrap_or(0)
        };
        let mk_c = |s: usize, b: &str, m: u32, open: f64, close: f64| BlockMonthCashObservation {
            scenario_id: s,
            block_id: b.into(),
            month: m,
            opening_cash: open,
            closing_cash: close,
            reported_book_value: close,
            reported_market_value: close,
            ..Default::default()
        };

        // m1->m3 and m1->m5 each emit 1 MissingInteriorBlockMonth with expected=2.0.
        for last in [3u32, 5] {
            let r = reconcile_assets(
                &[],
                &[
                    mk_c(0, "B0", 1, 10.0, 10.0),
                    mk_c(0, "B0", last, 10.0, 10.0),
                ],
                &[],
                &np,
            )
            .unwrap();
            assert_eq!((r.ast03_passed, r.total_exception_count), (false, 1));
            let ex = &r.exceptions[0];
            assert_eq!(
                (
                    ex.kind,
                    ex.month,
                    ex.holding_id.as_str(),
                    ex.expected,
                    ex.actual
                ),
                (
                    K::MissingInteriorBlockMonth,
                    last,
                    "__block_month__",
                    Some(2.0),
                    Some(last as f64)
                )
            );
        }

        // m1 valid, m2 NaN, m3 valid -> NonFiniteAssetValue only (no false gap).
        let r_mid = reconcile_assets(
            &[],
            &[
                mk_c(0, "B0", 1, 10.0, 10.0),
                mk_c(0, "B0", 2, f64::NAN, 10.0),
                mk_c(0, "B0", 3, 10.0, 10.0),
            ],
            &[],
            &np,
        )
        .unwrap();
        assert_eq!(
            (
                cnt(&r_mid, K::NonFiniteAssetValue),
                cnt(&r_mid, K::MissingInteriorBlockMonth)
            ),
            (1, 0)
        );

        // m1 valid, m2 NaN, m4 valid -> gap with expected=3.0.
        let r_nan_gap = reconcile_assets(
            &[],
            &[
                mk_c(0, "B0", 1, 10.0, 10.0),
                mk_c(0, "B0", 2, f64::NAN, 10.0),
                mk_c(0, "B0", 4, 10.0, 10.0),
            ],
            &[],
            &np,
        )
        .unwrap();
        let gap = r_nan_gap
            .exceptions
            .iter()
            .find(|e| e.kind == K::MissingInteriorBlockMonth)
            .unwrap();
        assert_eq!((gap.expected, gap.actual), (Some(3.0), Some(4.0)));

        // Series starting at m2 and separate blocks/scenarios do not cross-talk.
        let rows = [
            mk_c(0, "B0", 2, 10.0, 10.0),
            mk_c(0, "B0", 3, 10.0, 10.0),
            mk_c(0, "B1", 1, 10.0, 10.0),
            mk_c(1, "B0", 1, 10.0, 10.0),
        ];
        let base = reconcile_assets(&[], &rows, &[], &np).unwrap();
        let rev: Vec<_> = rows.iter().rev().cloned().collect();
        let shuf = reconcile_assets(&[], &rev, &[], &np).unwrap();
        assert!(base.all_passed());
        assert_eq!(base, shuf);
    }

    #[test]
    fn holding_gap_coverage() {
        let np = NumericalPolicy::default_policy();
        let mk_h = |m: u32, ou: f64, cu: f64, ob: f64, cb: f64, buy: f64, sell: f64| {
            HoldingMonthAssetObservation {
                scenario_id: 0,
                block_id: "B0".into(),
                month: m,
                holding_id: "H1".into(),
                asset_class: "corp_bond".into(),
                opening_units: ou,
                purchases_units: buy,
                sales_units: sell,
                closing_units: cu,
                opening_book: ob,
                purchase_cost: buy,
                book_sold: sell,
                closing_book: cb,
                opening_market: ob,
                sale_proceeds: sell,
                closing_market: cb,
                ..Default::default()
            }
        };
        let mk_c =
            |m: u32, oc: f64, cc: f64, buy: f64, sell: f64, bv: f64| BlockMonthCashObservation {
                scenario_id: 0,
                block_id: "B0".into(),
                month: m,
                opening_cash: oc,
                purchase_cost: buy,
                sale_proceeds: sell,
                closing_cash: cc,
                reported_book_value: bv,
                reported_market_value: bv,
                ..Default::default()
            };
        let h1 = mk_h(1, 100.0, 100.0, 100.0, 100.0, 0.0, 0.0);
        let h3 = mk_h(3, 100.0, 100.0, 100.0, 100.0, 0.0, 0.0);
        let c1 = mk_c(1, 10.0, 10.0, 0.0, 0.0, 110.0);
        let c2 = mk_c(2, 10.0, 10.0, 0.0, 0.0, 110.0);
        let c3 = mk_c(3, 10.0, 10.0, 0.0, 0.0, 110.0);

        // Live holding missing in m2 -> BlockBookTieOutMismatch.
        let r_live = reconcile_assets(
            &[h1.clone(), h3.clone()],
            &[c1.clone(), c2.clone(), c3.clone()],
            &[],
            &np,
        )
        .unwrap();
        assert!(!r_live.ast03_passed);
        assert_eq!(
            r_live
                .exception_counts_by_kind
                .get(&K::BlockBookTieOutMismatch),
            Some(&1)
        );

        // Same with m2 block cash also missing -> MissingInteriorBlockMonth.
        let r_both = reconcile_assets(&[h1, h3], &[c1, c3], &[], &np).unwrap();
        assert!(!r_both.ast03_passed);
        assert_eq!(
            r_both
                .exception_counts_by_kind
                .get(&K::MissingInteriorBlockMonth),
            Some(&1)
        );

        // Zero-balance exit in m1 and re-acquisition in m3 with valid block cash in m2 passes.
        let h_exit = mk_h(1, 100.0, 0.0, 100.0, 0.0, 0.0, 100.0);
        let h_rebuy = mk_h(3, 0.0, 50.0, 0.0, 50.0, 50.0, 0.0);
        let ce1 = mk_c(1, 0.0, 100.0, 0.0, 100.0, 100.0);
        let ce2 = mk_c(2, 100.0, 100.0, 0.0, 0.0, 100.0);
        let ce3 = mk_c(3, 100.0, 50.0, 50.0, 0.0, 100.0);
        let r_reacq = reconcile_assets(&[h_exit, h_rebuy], &[ce1, ce2, ce3], &[], &np).unwrap();
        assert!(r_reacq.all_passed(), "{:?}", r_reacq.exceptions);
    }
}
