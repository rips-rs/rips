//! ALM accounting reconciliation bridge (`spec/accounting-reconciliation/`, `#637` PR 2).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::NaiveDate;
use rayon::prelude::*;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use uuid::Uuid;

use actuarial_math::common::{
    ACCOUNTING_CASH_FLOW_METRIC_ID, AccountPeriodRollForward, AccountingBasis,
    AccountingReconciliationInput, AccountingVerificationReport, DEFAULT_MINOR_UNIT_SCALE,
    DEFAULT_SUSPENSE_ACCOUNT_CODE, EventPostingDisposition, ExpectedActuarialEvent,
    ExternalBridgeState, JournalGroupRecord, JournalLineRecord, NumericalPolicy,
    PresentationRuleSpec, RollupRowRecord, StatementLineRecord,
    aggregate_multi_scenario_accounting_verification, f64_to_minor_units_checked,
    reconcile_accounting,
};
use actuarial_math::integration::transaction_generator::{
    AccountMapping, ExtensibleAccountMappings, GeneratedJournalEntry, f64_to_decimal,
    generate_transactions_from_cash_flows,
};
use actuarial_math::product::{
    CashFlowCategory, CashFlowDirection, CashFlowItem, Counterpart, Emitter, EmitterKind,
    PeriodCashFlows, ProductMappingConfig, ProjectionItem, add_months_to_date,
    mappings::{ItemMapping, UNASSIGNED},
};

use crate::AccountType;
use crate::chart_of_accounts::ChartOfAccounts;

use super::transaction_generator::{
    BOOKED_RESERVE_BASIS, NON_STATUTORY_RESERVE_BASES, PAR_WL_MEMO_KEYS,
    apply_reinsurance_sub_accounts, block_level_period_cash_flows, period_cash_flows_for,
    product_period_cash_flows, reinsurance_period_cash_flows, reserve_entries,
};
use super::types::{AlmRunResult, MonthlyBlockResult};

const AMOUNT_EPSILON: f64 = 1e-10;
const RESERVE_UNMAPPED_REASON: &str = "reserve_movement_unmapped_for_product";
const RESERVE_BASIS_KEYS: [(&str, &str); 5] = [
    ("statutory", "ReserveChange"),
    ("gaap", "gaap_reserve"),
    ("tax", "tax_reserve"),
    ("ag43_cte70", "ag43_cte70_reserve"),
    ("ag43_cte95", "ag43_cte95_reserve"),
];
type Ctx<'a> = (usize, &'a str, u32, NaiveDate);

/// Configuration and optional external store evidence for [`reconcile_alm_accounting`].
#[derive(Debug, Clone)]
pub struct AlmAccountingReconciliationOptions {
    pub scenario_id: usize,
    pub projection_start_date: NaiveDate,
    pub product_codes_by_product: HashMap<String, String>,
    pub working_store_state: ExternalBridgeState,
    pub working_store_reason: Option<String>,
    pub working_store_rows: Vec<RollupRowRecord>,
    pub require_working_store: bool,
    pub permanent_rollup_state: ExternalBridgeState,
    pub permanent_rollup_reason: Option<String>,
    pub permanent_rollup_rows: Vec<RollupRowRecord>,
    pub require_permanent_rollup: bool,
}

impl AlmAccountingReconciliationOptions {
    /// Offline/`--dry-run` defaults marking external ClickHouse and PostgreSQL bridges
    /// explicitly [`ExternalBridgeState::Unavailable`] instead of zero balances.
    pub fn offline(projection_start_date: NaiveDate) -> Self {
        Self {
            scenario_id: 0,
            projection_start_date,
            product_codes_by_product: HashMap::new(),
            working_store_state: ExternalBridgeState::Unavailable,
            working_store_reason: Some("offline dry-run without ClickHouse store".into()),
            working_store_rows: Vec::new(),
            require_working_store: false,
            permanent_rollup_state: ExternalBridgeState::Unavailable,
            permanent_rollup_reason: Some("offline dry-run without PostgreSQL rollup".into()),
            permanent_rollup_rows: Vec::new(),
            require_permanent_rollup: false,
        }
    }
}

fn category_from_key(name: &str) -> CashFlowCategory {
    match ProjectionItem::from_field_name(name) {
        Some(item) => item.category(),
        None => CashFlowCategory::from_str_flexible(name),
    }
}

const SIBLING_KEYS: [&str; 13] = [
    "cash",
    "reserve_expense",
    "suspense",
    "policy_liability",
    "policy_loan",
    "dividends_applied",
    "memo_offset",
    "memo_account_value",
    "memo_lives_in_force",
    "memo_policy_loan_balance",
    "memo_face_amount",
    "memo_surrender_value",
    "memo_guaranteed_cash_value",
];

fn is_sibling_key(k: &str) -> bool {
    SIBLING_KEYS.contains(&k)
        || PAR_WL_MEMO_KEYS.contains(&k)
        || NON_STATUTORY_RESERVE_BASES
            .iter()
            .any(|&(_, lk, ek)| k == lk || k == ek)
}

fn resolve_account_id(chart: &ChartOfAccounts, code: &str, ctx: &str) -> Result<Uuid, String> {
    let err = || format!("{ctx} maps to account '{code}', which is absent from chart");
    chart.get_by_code(code).map(|a| a.id).ok_or_else(err)
}

struct AccSink<'a> {
    block_uuid: Uuid,
    chart: &'a ChartOfAccounts,
    expected: Vec<ExpectedActuarialEvent>,
    journals: Vec<JournalGroupRecord>,
    seq: usize,
}

impl<'a> AccSink<'a> {
    fn new(block_uuid: Uuid, chart: &'a ChartOfAccounts) -> Self {
        Self {
            block_uuid,
            chart,
            expected: Vec::new(),
            journals: Vec::new(),
            seq: 0,
        }
    }

    fn code_of(&self, id: Uuid) -> Option<String> {
        self.chart.get_by_id(&id).map(|a| a.account_code.clone())
    }

    fn push_ev(
        &mut self,
        ctx: Ctx<'_>,
        event_id: String,
        meta: (&str, &str, EventPostingDisposition),
        dr_cr: (Option<String>, Option<String>),
        sub: Option<String>,
        amt: (i128, f64),
    ) -> &mut ExpectedActuarialEvent {
        self.expected.push(ExpectedActuarialEvent {
            scenario_id: ctx.0,
            block_id: ctx.1.to_string(),
            month: ctx.2,
            posting_date: ctx.3,
            event_id,
            category: meta.0.to_string(),
            product_code: None,
            counterpart: meta.1.to_string(),
            currency: "USD".into(),
            disposition: meta.2,
            split_group: None,
            non_posting_reason: None,
            expected_debit_account: dr_cr.0,
            expected_credit_account: dr_cr.1,
            expected_sub_account: sub,
            expected_amount_minor: amt.0,
            rounding_residual_minor: amt.1,
        });
        self.expected.last_mut().expect("just pushed")
    }

    fn push_rsv(
        &mut self,
        ctx: Ctx<'_>,
        meta: (&str, &str, EventPostingDisposition),
        dr_cr: (Option<String>, Option<String>),
        basis: &str,
        amt: (i128, f64),
    ) -> &mut ExpectedActuarialEvent {
        let id = format!("rsv:{}:m{}:{}", ctx.1, ctx.2, meta.0);
        self.push_ev(
            ctx,
            id,
            (meta.1, "reserve_expense", meta.2),
            dr_cr,
            Some(basis.into()),
            amt,
        )
    }

    fn push_jg(
        &mut self,
        ctx: Ctx<'_>,
        event_id: String,
        counterpart: &str,
        pair: &[GeneratedJournalEntry],
    ) -> Result<(), String> {
        let mut lines = Vec::with_capacity(pair.len());
        for entry in pair {
            let acct = self
                .chart
                .get_by_id(&entry.account_id)
                .ok_or_else(|| format!("missing chart account {}", entry.account_id))?;
            lines.push(JournalLineRecord {
                account_code: acct.account_code.clone(),
                sub_account: entry.sub_account.clone(),
                debit_minor: decimal_to_minor(entry.debit)?,
                credit_minor: decimal_to_minor(entry.credit)?,
                currency: "USD".into(),
                source_currency: None,
                source_amount_minor: None,
                fx_rate: None,
                rounding_adjustment_minor: 0,
            });
        }
        self.seq += 1;
        self.journals.push(JournalGroupRecord {
            journal_group_id: format!("jg:{}:{}:{}", ctx.1, ctx.2, self.seq),
            scenario_id: ctx.0,
            block_id: ctx.1.to_string(),
            month: ctx.2,
            posting_date: ctx.3,
            event_id: Some(event_id),
            category: None,
            counterpart: counterpart.into(),
            currency: "USD".into(),
            is_elimination_or_adjustment: false,
            adjustment_reason: None,
            lines,
        });
        Ok(())
    }
}

fn quantize_minor(value: f64) -> Result<(i128, f64), String> {
    let _ = f64_to_minor_units_checked(value, DEFAULT_MINOR_UNIT_SCALE)?;
    let dec =
        f64_to_decimal(value).ok_or_else(|| format!("Decimal conversion failed for '{value}'"))?;
    let minor = decimal_to_minor(dec)?;
    Ok((minor, value * 100.0 - (minor as f64)))
}

fn decimal_to_minor(dec: Decimal) -> Result<i128, String> {
    dec.checked_mul(Decimal::from(100))
        .and_then(|s| s.to_i128())
        .ok_or_else(|| format!("minor-unit conversion overflow for Decimal '{dec}'"))
}

/// Build [`ExtensibleAccountMappings`] for `[alm.accounts]` or an overlaid product section
/// following the same precedence as the engine CLI (`[alm.accounts]` -> `[[items]]` -> `[products.<CODE>.accounts]`).
pub fn build_mappings_from_product_config(
    config: &ProductMappingConfig,
    chart: &ChartOfAccounts,
    product_code: Option<&str>,
) -> Result<ExtensibleAccountMappings, String> {
    let mut merged = config.alm.accounts.clone();
    if let Some(code) = product_code {
        let sec = config
            .products
            .get(code)
            .ok_or_else(|| format!("unknown product mapping section '{code}'"))?;
        if sec.accounts.contains_key("expense_charge")
            && !sec.accounts.contains_key("expense_charges")
        {
            return Err(format!(
                "product '{code}' declares `expense_charge` without `expense_charges`"
            ));
        }
        for (k, v) in &sec.accounts {
            if k != "expense_charge" {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    let cash_code = merged
        .get("cash")
        .ok_or("ALM mappings declare no `cash` account")?;
    let mut mappings =
        ExtensibleAccountMappings::new(resolve_account_id(chart, cash_code, "cash")?);
    let rsv_cp = match merged.get("reserve_expense") {
        Some(c) => Some(resolve_account_id(chart, c, "reserve_expense")?),
        None => None,
    };
    if let Some(c) = merged.get("suspense") {
        mappings = mappings.with_suspense(resolve_account_id(chart, c, "suspense")?);
    }
    for (key, cp) in [
        ("policy_liability", Counterpart::PolicyLiability),
        ("policy_loan", Counterpart::PolicyLoan),
        ("dividends_applied", Counterpart::DividendsApplied),
    ] {
        if let Some(c) = merged.get(key) {
            mappings = mappings.with_counterpart(cp, resolve_account_id(chart, c, key)?);
        }
    }
    for &(basis, lk, ek) in NON_STATUTORY_RESERVE_BASES {
        match (merged.get(lk), merged.get(ek)) {
            (Some(lc), Some(ec)) => {
                let lid = resolve_account_id(chart, lc, lk)?;
                let eid = resolve_account_id(chart, ec, ek)?;
                mappings = mappings.with_reserve_basis_accounts(basis, lid, eid);
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(format!("basis '{basis}' requires both '{lk}' and '{ek}'"));
            }
            (None, None) => {}
        }
    }
    apply_account_dict(&mut mappings, &config.alm.accounts, chart, rsv_cp, false)?;
    apply_item_defaults(&mut mappings, &config.items, chart)?;
    if let Some(code) = product_code {
        let mut prod_only = config.products[code].accounts.clone();
        prod_only.remove("expense_charge");
        apply_account_dict(&mut mappings, &prod_only, chart, rsv_cp, true)?;
    }
    for item in &config.items {
        if let (Some(tag), Some(pi)) = (
            &item.sub_account,
            ProjectionItem::from_field_name(&item.name),
        ) {
            mappings = mappings.with_sub_account(pi.category(), tag.clone());
        }
    }
    apply_reinsurance_sub_accounts(&mut mappings);
    Ok(mappings)
}

fn apply_account_dict(
    mappings: &mut ExtensibleAccountMappings,
    accounts: &HashMap<String, String>,
    chart: &ChartOfAccounts,
    reserve_cp: Option<Uuid>,
    inherit_cp: bool,
) -> Result<(), String> {
    let mut keys: Vec<&String> = accounts.keys().filter(|k| !is_sibling_key(k)).collect();
    keys.sort();
    for key in keys {
        let code = &accounts[key];
        let cat = category_from_key(key);
        let legacy =
            !inherit_cp && key == "expense_charge" && !accounts.contains_key("block_overhead");
        let ov_cat = CashFlowCategory::Custom("block_overhead".to_string());
        if code == UNASSIGNED {
            mappings.unassigned.insert(cat);
            if legacy {
                mappings.unassigned.insert(ov_cat);
            }
            continue;
        }
        let cp = if cat.is_reserve_movement() {
            reserve_cp
        } else if inherit_cp {
            mappings
                .category_accounts
                .get(&cat)
                .and_then(|m| m.counterpart)
        } else {
            None
        };
        let entry = AccountMapping {
            account: resolve_account_id(chart, code, key)?,
            counterpart: cp,
        };
        mappings.category_accounts.insert(cat, entry);
        if legacy {
            mappings.category_accounts.insert(ov_cat, entry);
        }
    }
    Ok(())
}

fn apply_item_defaults(
    mappings: &mut ExtensibleAccountMappings,
    items: &[ItemMapping],
    chart: &ChartOfAccounts,
) -> Result<(), String> {
    for entry in items {
        let Some(pi) = ProjectionItem::from_field_name(&entry.name) else {
            continue;
        };
        if entry.account == UNASSIGNED {
            mappings.unassigned.insert(pi.category());
            continue;
        }
        let acct = resolve_account_id(chart, &entry.account, &entry.name)?;
        mappings.category_accounts.insert(
            pi.category(),
            AccountMapping {
                account: acct,
                counterpart: None,
            },
        );
    }
    Ok(())
}

fn item_is_income(item: &CashFlowItem) -> bool {
    match &item.direction {
        Some(d) => matches!(d, CashFlowDirection::Income),
        None => match ProjectionItem::from_category(&item.category) {
            Some(p) => matches!(p.posting_direction(), CashFlowDirection::Income),
            None => item.category.is_income(),
        },
    }
}

fn counterpart_label(cp: Counterpart) -> &'static str {
    match cp {
        Counterpart::Cash => "cash",
        Counterpart::PolicyLiability => "policy_liability",
        Counterpart::PolicyLoan => "policy_loan",
        Counterpart::DividendsApplied => "dividends_applied",
    }
}

fn push_expected_cash_event(
    sink: &mut AccSink<'_>,
    ctx: Ctx<'_>,
    scope: &str,
    product_code: Option<&str>,
    item: &CashFlowItem,
    mappings: &ExtensibleAccountMappings,
) -> Result<(), String> {
    let cat = &item.category;
    if !item.amount.is_finite() {
        return Err(format!(
            "nonfinite flow {} for {}",
            item.amount,
            cat.as_str()
        ));
    }
    if item.amount.abs() < AMOUNT_EPSILON {
        return Ok(());
    }
    let (amt_minor, residual) = quantize_minor(item.amount.abs())?;
    let ev_id = format!("cf:{}:m{}:{scope}:{}", ctx.1, ctx.2, cat.as_str());
    let mapping = mappings.mapping_for(cat);
    let (cp_id, cp_name) = match mapping.and_then(|m| m.counterpart) {
        Some(id) => (Some(id), "custom_counterpart"),
        None => match ProjectionItem::from_category(cat) {
            Some(pi) => (
                mappings.counterpart_account(pi.default_counterpart()),
                counterpart_label(pi.default_counterpart()),
            ),
            None => (Some(mappings.cash_account), "cash"),
        },
    };
    let cat_code = mapping.and_then(|m| sink.code_of(m.account));
    let cp_code = cp_id.and_then(|id| sink.code_of(id));
    let has_home = cat_code.is_some() || mappings.suspense_account.is_some();
    let (disp, dr_cr) = if !has_home {
        (EventPostingDisposition::NonPosting, (None, None))
    } else if item_is_income(item) {
        (EventPostingDisposition::Postable, (cp_code, cat_code))
    } else {
        (EventPostingDisposition::Postable, (cat_code, cp_code))
    };
    let sub = mappings.sub_account_for(cat).map(str::to_string);
    let m = (cat.as_str(), cp_name, disp);
    let ev = sink.push_ev(ctx, ev_id, m, dr_cr, sub, (amt_minor, residual));
    ev.product_code = product_code.map(str::to_string);
    if !has_home {
        ev.non_posting_reason = Some("unassigned_without_suspense".into());
    }
    Ok(())
}

fn append_reins_expected(
    sink: &mut AccSink<'_>,
    ctx: Ctx<'_>,
    r: &MonthlyBlockResult,
    mappings: &ExtensibleAccountMappings,
) -> Result<(), String> {
    let Some(reins) = r.reinsurance.as_deref() else {
        return Ok(());
    };
    let mut treaties: Vec<_> = reins.by_treaty.iter().collect();
    treaties.sort_by(|a, b| a.0.cmp(b.0));
    let cash_code = sink.code_of(mappings.cash_account);
    for (tid, tr) in treaties {
        let sg = format!("reins:{}:m{}:{tid}", ctx.1, ctx.2);
        let legs = [
            (
                "ceded_premium",
                tr.flows.ceded_premium + tr.initial_consideration,
                false,
            ),
            ("yrt_premium", tr.flows.yrt_premium, false),
            (
                "ceding_commission",
                tr.flows.ceding_commission + tr.initial_commission,
                true,
            ),
            ("ceded_death_claim", tr.flows.ceded_death_claim, true),
            ("ceded_surrender", tr.flows.ceded_surrender, true),
            (
                "ceded_maturity_benefit",
                tr.flows.ceded_maturity_benefit,
                true,
            ),
        ];
        for (cat_name, amount, is_inc) in legs {
            if !amount.is_finite() {
                return Err(format!("nonfinite reinsurance leg {cat_name}={amount}"));
            }
            if amount.abs() <= AMOUNT_EPSILON {
                continue;
            }
            let cat = CashFlowCategory::Custom(cat_name.to_string());
            let amt = quantize_minor(amount)?;
            let cc = mappings
                .mapping_for(&cat)
                .and_then(|m| sink.code_of(m.account));
            let dr_cr = if is_inc {
                (cash_code.clone(), cc)
            } else {
                (cc, cash_code.clone())
            };
            let sub = mappings.sub_account_for(&cat).map(str::to_string);
            let m = (cat_name, "cash", EventPostingDisposition::Split);
            let ev = sink.push_ev(ctx, format!("{sg}:{cat_name}"), m, dr_cr, sub, amt);
            ev.split_group = Some(sg.clone());
        }
    }
    Ok(())
}

fn append_reserve_expected(
    sink: &mut AccSink<'_>,
    ctx: Ctx<'_>,
    r: &MonthlyBlockResult,
    prev: Option<&MonthlyBlockResult>,
    mappings: &ExtensibleAccountMappings,
) -> Result<(), String> {
    let mut bases: BTreeSet<&str> = r.total_reserves.keys().map(String::as_str).collect();
    if let Some(p) = prev {
        bases.extend(p.total_reserves.keys().map(String::as_str));
    }
    for &(basis, _) in &RESERVE_BASIS_KEYS {
        if mappings.reserve_basis_accounts.contains_key(basis) {
            bases.insert(basis);
        }
    }
    let cat_rsv = CashFlowCategory::ReserveChange.as_str();
    for basis in bases {
        let curr = match r.total_reserves.get(basis) {
            Some(&v) => v,
            None => 0.0,
        };
        let prev_v = match prev {
            Some(p) => match p.total_reserves.get(basis) {
                Some(&v) => v,
                None => 0.0,
            },
            None => 0.0,
        };
        if !curr.is_finite() || !prev_v.is_finite() {
            return Err(format!("nonfinite reserve '{basis}' month {}", r.month));
        }
        let change = curr - prev_v;
        if change.abs() < AMOUNT_EPSILON {
            continue;
        }
        let m_opt = if basis == BOOKED_RESERVE_BASIS {
            mappings
                .reserve_basis_accounts
                .get(BOOKED_RESERVE_BASIS)
                .or_else(|| {
                    mappings
                        .category_accounts
                        .get(&CashFlowCategory::ReserveChange)
                })
        } else {
            mappings.reserve_basis_accounts.get(basis)
        };
        let Some((liab_id, exp_id)) = m_opt.and_then(|m| m.counterpart.map(|e| (m.account, e)))
        else {
            let amt = quantize_minor(change.abs())?;
            let m = (basis, cat_rsv, EventPostingDisposition::NonPosting);
            let ev = sink.push_rsv(ctx, m, (None, None), basis, amt);
            ev.non_posting_reason = Some(RESERVE_UNMAPPED_REASON.into());
            continue;
        };
        let (lc, ec) = (sink.code_of(liab_id), sink.code_of(exp_id));
        let total = f64_to_decimal(change).ok_or_else(|| format!("overflow on {change}"))?;
        let legs = match r.reserve_movements.get(basis) {
            Some(mv) => {
                let rel = f64_to_decimal(mv.release).ok_or("release overflow")?;
                let tu = f64_to_decimal(mv.true_up).ok_or("true_up overflow")?;
                let acc = total
                    .checked_sub(rel)
                    .and_then(|d| d.checked_sub(tu))
                    .ok_or("accrual overflow")?;
                vec![("release", rel), ("accrual", acc), ("true-up", tu)]
            }
            None => vec![("change", total)],
        };
        for (kind, signed) in legs {
            if signed.is_zero() {
                continue;
            }
            let dr_cr = if signed.is_sign_positive() {
                (ec.clone(), lc.clone())
            } else {
                (lc.clone(), ec.clone())
            };
            let sfx = format!("{basis}:{kind}");
            let m = (sfx.as_str(), cat_rsv, EventPostingDisposition::Postable);
            sink.push_rsv(ctx, m, dr_cr, basis, (decimal_to_minor(signed.abs())?, 0.0));
        }
    }

    let ceded_cat = CashFlowCategory::Custom(CashFlowCategory::CEDED_RESERVE_CHANGE.into());
    if let Some(m) = mappings.category_accounts.get(&ceded_cat)
        && let Some(exp_id) = m.counterpart
    {
        let lvl = |res: &MonthlyBlockResult| match res
            .reinsurance
            .as_deref()
            .and_then(|re| re.reserve_credit.get(BOOKED_RESERVE_BASIS))
        {
            Some(&v) => v,
            None => 0.0,
        };
        let prev_lvl = match prev {
            Some(p) => lvl(p),
            None => 0.0,
        };
        let change = lvl(r) - prev_lvl;
        if change.abs() >= AMOUNT_EPSILON {
            let signed = f64_to_decimal(change).ok_or("ceded reserve overflow")?;
            if !signed.is_zero() {
                let (cc, ec) = (sink.code_of(m.account), sink.code_of(exp_id));
                let dr_cr = if signed.is_sign_positive() {
                    (cc, ec)
                } else {
                    (ec, cc)
                };
                let m = (
                    "ceded_reserve_credit",
                    CashFlowCategory::CEDED_RESERVE_CHANGE,
                    EventPostingDisposition::Postable,
                );
                let amt = (decimal_to_minor(signed.abs())?, 0.0);
                sink.push_rsv(ctx, m, dr_cr, BOOKED_RESERVE_BASIS, amt);
            }
        }
    }
    Ok(())
}

fn counterpart_for_item(item: &CashFlowItem, is_reins: bool) -> &'static str {
    if is_reins {
        return "cash";
    }
    match ProjectionItem::from_category(&item.category) {
        Some(pi) => counterpart_label(pi.default_counterpart()),
        None => "cash",
    }
}

fn emit_cash_period(
    sink: &mut AccSink<'_>,
    ctx: Ctx<'_>,
    scope_fn: &dyn Fn(&CashFlowItem) -> String,
    product_code: Option<&str>,
    period: PeriodCashFlows,
    mappings: &ExtensibleAccountMappings,
    is_reins: bool,
) -> Result<(), String> {
    if !is_reins {
        for item in &period.items {
            let scope = scope_fn(item);
            push_expected_cash_event(sink, ctx, &scope, product_code, item, mappings)?;
        }
    }
    let active: Vec<_> = period
        .items
        .iter()
        .filter(|it| {
            it.amount.abs() >= AMOUNT_EPSILON
                && (mappings.mapping_for(&it.category).is_some()
                    || mappings.suspense_account.is_some())
        })
        .cloned()
        .collect();
    if active.is_empty() {
        return Ok(());
    }
    let txns = generate_transactions_from_cash_flows(
        sink.block_uuid,
        None,
        &[period],
        mappings,
        &format!("rips-alm:{}", ctx.1),
        None,
    )
    .map_err(|e| e.to_string())?;
    if txns.len() != 1 || txns[0].entries.len() != active.len() * 2 {
        return Err(format!("unexpected journal count for {}:{}", ctx.1, ctx.2));
    }
    for (item, pair) in active.iter().zip(txns[0].entries.as_chunks::<2>().0) {
        let ev_id = if is_reins {
            let tid = item
                .emitter
                .as_ref()
                .map(|e| e.id.as_str())
                .ok_or("missing reinsurance treaty emitter")?;
            format!(
                "reins:{}:m{}:{tid}:{}",
                ctx.1,
                ctx.2,
                item.category.as_str()
            )
        } else {
            format!(
                "cf:{}:m{}:{}:{}",
                ctx.1,
                ctx.2,
                scope_fn(item),
                item.category.as_str()
            )
        };
        let cp = counterpart_for_item(item, is_reins);
        sink.push_jg(ctx, ev_id, cp, pair)?;
    }
    Ok(())
}

fn reserve_event_id(block_id: &str, month: u32, desc: Option<&str>) -> String {
    let Some(d) = desc else {
        return format!("rsv:{block_id}:m{month}:{BOOKED_RESERVE_BASIS}:change");
    };
    if d.starts_with("ceded statutory reserve") {
        return format!("rsv:{block_id}:m{month}:ceded_reserve_credit");
    }
    let mut p = d.split_whitespace();
    let (b, k) = match (p.next(), p.last()) {
        (Some(b), Some(k)) => (b, k),
        (Some(b), None) => (b, "change"),
        _ => (BOOKED_RESERVE_BASIS, "change"),
    };
    format!("rsv:{block_id}:m{month}:{b}:{k}")
}

/// Build an independent [`AccountingReconciliationInput`] from an [`AlmRunResult`],
/// [`ProductMappingConfig`], and [`ChartOfAccounts`].
pub fn build_alm_accounting_input(
    run_result: &AlmRunResult,
    config: &ProductMappingConfig,
    chart: &ChartOfAccounts,
    options: &AlmAccountingReconciliationOptions,
) -> Result<AccountingReconciliationInput, String> {
    let alm_mappings = build_mappings_from_product_config(config, chart, None)?;
    let mut prod_mappings = BTreeMap::new();
    let mut codes: Vec<&String> = options.product_codes_by_product.values().collect();
    codes.sort();
    codes.dedup();
    for code in codes {
        if config.products.contains_key(code) {
            prod_mappings.insert(
                code.clone(),
                build_mappings_from_product_config(config, chart, Some(code))?,
            );
        }
    }

    let mut sink = AccSink::new(Uuid::nil(), chart);
    let mut block_ids: Vec<&String> = run_result.block_results.keys().collect();
    block_ids.sort();

    for block_id in block_ids {
        let monthly = &run_result.block_results[block_id];
        sink.block_uuid = Uuid::new_v4();
        let block_products: BTreeSet<&str> = monthly
            .iter()
            .flat_map(|r| r.by_product.keys())
            .map(String::as_str)
            .collect();
        let block_map = if block_products.len() == 1 {
            let pid = *block_products.iter().next().expect("nonempty");
            match options
                .product_codes_by_product
                .get(pid)
                .and_then(|c| prod_mappings.get(c))
            {
                Some(m) => m,
                None => &alm_mappings,
            }
        } else {
            &alm_mappings
        };

        for (idx, r) in monthly.iter().enumerate() {
            let prev = idx.checked_sub(1).and_then(|i| monthly.get(i));
            let post_date = add_months_to_date(options.projection_start_date, r.month);
            let ctx = (options.scenario_id, block_id.as_str(), r.month, post_date);
            let mut per_product = product_period_cash_flows(r, post_date, block_id);
            let has_prod = !per_product.is_empty();
            if has_prod {
                per_product.sort_by(|a, b| a.0.cmp(&b.0));
                for (pid, period) in per_product {
                    let pcode = options
                        .product_codes_by_product
                        .get(&pid)
                        .map(String::as_str);
                    let pmap = match pcode.and_then(|c| prod_mappings.get(c)) {
                        Some(m) => m,
                        None => &alm_mappings,
                    };
                    let sc = format!("prod:{pid}");
                    emit_cash_period(&mut sink, ctx, &|_| sc.clone(), pcode, period, pmap, false)?;
                }
            }
            let blk = block_level_period_cash_flows(r, post_date, block_id);
            if let Some(p) = &blk {
                let b_extra = |_: &CashFlowItem| "block_extra".to_string();
                emit_cash_period(&mut sink, ctx, &b_extra, None, p.clone(), block_map, false)?;
            }
            if !has_prod
                && blk.is_none()
                && let Some(whole) = period_cash_flows_for(r, post_date, block_id)
            {
                let sc = |it: &CashFlowItem| match it
                    .emitter
                    .as_ref()
                    .is_some_and(|e| e.kind == EmitterKind::AlmBlock)
                {
                    true => "whole".into(),
                    false => "block_extra".into(),
                };
                emit_cash_period(&mut sink, ctx, &sc, None, whole, block_map, false)?;
            }
            if let Some(reins_period) = reinsurance_period_cash_flows(r, post_date) {
                append_reins_expected(&mut sink, ctx, r, block_map)?;
                emit_cash_period(
                    &mut sink,
                    ctx,
                    &|_| String::new(),
                    None,
                    reins_period,
                    block_map,
                    true,
                )?;
            }

            append_reserve_expected(&mut sink, ctx, r, prev, block_map)?;
            let rsv_em = Emitter::new(EmitterKind::AlmBlock, block_id.as_str());
            for pair in reserve_entries(r, prev, block_map, &rsv_em)
                .map_err(|e| e.to_string())?
                .as_chunks::<2>()
                .0
            {
                let ev_id = reserve_event_id(ctx.1, ctx.2, pair[0].description.as_deref());
                sink.push_jg(ctx, ev_id, "reserve_expense", pair)?;
            }
        }
    }

    let roll_forwards = build_roll_forwards(&sink.journals);
    let presentation_rules = build_presentation_rules(config, chart);
    let statement_lines = build_statement_lines(&sink.journals, &presentation_rules, chart);
    let suspense_code = match config.alm.accounts.get("suspense") {
        Some(c) => c.clone(),
        None => DEFAULT_SUSPENSE_ACCOUNT_CODE.into(),
    };

    Ok(AccountingReconciliationInput {
        minor_unit_scale: DEFAULT_MINOR_UNIT_SCALE,
        suspense_account_codes: vec![suspense_code],
        expected_events: sink.expected,
        journal_groups: sink.journals,
        roll_forwards,
        presentation_rules,
        working_store_state: options.working_store_state,
        working_store_reason: options.working_store_reason.clone(),
        working_store_rows: options.working_store_rows.clone(),
        permanent_rollup_state: options.permanent_rollup_state,
        permanent_rollup_reason: options.permanent_rollup_reason.clone(),
        permanent_rollup_rows: options.permanent_rollup_rows.clone(),
        require_working_store: options.require_working_store,
        require_permanent_rollup: options.require_permanent_rollup,
        statement_lines,
    })
}

fn build_roll_forwards(groups: &[JournalGroupRecord]) -> Vec<AccountPeriodRollForward> {
    let mut bkt: BTreeMap<_, (i128, i128)> = BTreeMap::new();
    for jg in groups {
        for l in &jg.lines {
            let k = (
                jg.scenario_id,
                jg.block_id.as_str(),
                l.account_code.as_str(),
                l.sub_account.as_deref(),
                jg.month,
            );
            let e = bkt.entry(k).or_insert((0, 0));
            e.0 += l.debit_minor;
            e.1 += l.credit_minor;
        }
    }
    let mut run: BTreeMap<(usize, &str, &str, Option<&str>), i128> = BTreeMap::new();
    bkt.into_iter()
        .map(|((sc, bk, ac, sub, mo), (dr, cr))| {
            let ak = (sc, bk, ac, sub);
            let op = match run.get(&ak) {
                Some(&v) => v,
                None => 0,
            };
            let cl = op + dr - cr;
            run.insert(ak, cl);
            AccountPeriodRollForward {
                scenario_id: sc,
                block_id: bk.into(),
                month: mo,
                account_code: ac.into(),
                sub_account: sub.map(str::to_string),
                opening_minor: op,
                period_debits_minor: dr,
                period_credits_minor: cr,
                reported_closing_minor: cl,
            }
        })
        .collect()
}

fn acct_type_label(t: AccountType) -> &'static str {
    match t {
        AccountType::Asset => "Asset",
        AccountType::Liability => "Liability",
        AccountType::Equity => "Equity",
        AccountType::Revenue => "Revenue",
        AccountType::Expense => "Expense",
    }
}

fn build_presentation_rules(
    cfg: &ProductMappingConfig,
    chart: &ChartOfAccounts,
) -> Vec<PresentationRuleSpec> {
    cfg.presentation
        .iter()
        .map(|entry| {
            let dc = match chart.get_by_code(&entry.account) {
                Some(a) => acct_type_label(a.account_type),
                None => "Asset",
            };
            PresentationRuleSpec::from_presentation_entry(entry, dc)
        })
        .collect()
}

fn build_statement_lines(
    groups: &[JournalGroupRecord],
    rules: &[PresentationRuleSpec],
    chart: &ChartOfAccounts,
) -> Vec<StatementLineRecord> {
    let rmap: BTreeMap<&str, &PresentationRuleSpec> =
        rules.iter().map(|r| (r.account.as_str(), r)).collect();
    let mut stats: BTreeMap<_, (i128, u64)> = BTreeMap::new();
    for jg in groups {
        let mut seen = BTreeSet::new();
        for l in &jg.lines {
            let k = (
                jg.scenario_id,
                jg.block_id.as_str(),
                jg.month,
                l.account_code.as_str(),
                l.sub_account.as_deref(),
            );
            let e = stats.entry(k).or_insert((0, 0));
            e.0 += l.debit_minor - l.credit_minor;
            if seen.insert((&l.account_code, &l.sub_account)) {
                e.1 += 1;
            }
        }
    }
    let bases = [
        AccountingBasis::Statutory,
        AccountingBasis::Gaap,
        AccountingBasis::Tax,
    ];
    let mut out = Vec::new();
    for ((sc, blk, mo, ac, sub), (amt, cnt)) in stats {
        let rule = rmap.get(ac).copied();
        let dc = match chart.get_by_code(ac) {
            Some(a) => acct_type_label(a.account_type),
            None => "Asset",
        };
        for basis in bases {
            let res = match rule {
                Some(r) => r.resolve(basis),
                None => Some(("", dc)),
            };
            let Some((line, cls)) = res else {
                continue;
            };
            out.push(StatementLineRecord {
                scenario_id: sc,
                block_id: blk.into(),
                month: mo,
                basis,
                account_code: ac.into(),
                sub_account: sub.map(str::to_string),
                statement_line: line.into(),
                statement_class: cls.into(),
                amount_minor: amt,
                journal_event_count: cnt,
            });
        }
    }
    out
}

/// Reconcile a single-scenario [`AlmRunResult`] against `config` and `chart`,
/// returning both the verification report and direct container retained-evidence
/// counts (`journal_lines` summed across group line lengths and
/// `account_period_roll_forwards`) (`#763`).
pub fn reconcile_alm_accounting_with_evidence(
    run_result: &AlmRunResult,
    config: &ProductMappingConfig,
    chart: &ChartOfAccounts,
    options: &AlmAccountingReconciliationOptions,
    numerical_policy: &NumericalPolicy,
) -> Result<
    (
        AccountingVerificationReport,
        Vec<super::assurance_timing::RetainedEvidence>,
    ),
    String,
> {
    let _ = numerical_policy.metric(ACCOUNTING_CASH_FLOW_METRIC_ID);
    let input = build_alm_accounting_input(run_result, config, chart, options)?;
    let journal_lines: u64 = input
        .journal_groups
        .iter()
        .map(|g| g.lines.len() as u64)
        .sum();
    let roll_forwards = input.roll_forwards.len() as u64;
    let retained = vec![
        super::assurance_timing::RetainedEvidence::new("journal_lines", journal_lines),
        super::assurance_timing::RetainedEvidence::new(
            "account_period_roll_forwards",
            roll_forwards,
        ),
    ];
    Ok((reconcile_accounting(&input, numerical_policy), retained))
}

/// Reconcile a single-scenario [`AlmRunResult`] against `config` and `chart`.
pub fn reconcile_alm_accounting(
    run_result: &AlmRunResult,
    config: &ProductMappingConfig,
    chart: &ChartOfAccounts,
    options: &AlmAccountingReconciliationOptions,
    numerical_policy: &NumericalPolicy,
) -> Result<AccountingVerificationReport, String> {
    reconcile_alm_accounting_with_evidence(run_result, config, chart, options, numerical_policy)
        .map(|(report, _)| report)
}

/// Reconcile and aggregate multiple scenario [`AlmRunResult`] runs deterministically.
pub fn reconcile_multi_scenario_alm_accounting(
    scenarios: &[(&AlmRunResult, &AlmAccountingReconciliationOptions)],
    config: &ProductMappingConfig,
    chart: &ChartOfAccounts,
    numerical_policy: &NumericalPolicy,
    parallel: bool,
) -> Result<AccountingVerificationReport, String> {
    let eval = |(res, opts): &(&AlmRunResult, &AlmAccountingReconciliationOptions)| {
        reconcile_alm_accounting(res, config, chart, opts, numerical_policy)
    };
    let reports = if parallel {
        scenarios
            .par_iter()
            .map(eval)
            .collect::<Result<Vec<_>, _>>()?
    } else {
        scenarios.iter().map(eval).collect::<Result<Vec<_>, _>>()?
    };
    let refs: Vec<&AccountingVerificationReport> = reports.iter().collect();
    Ok(aggregate_multi_scenario_accounting_verification(&refs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::types::{AssetPortfolio, BlockCashFlows};
    use actuarial_math::common::{AccountingExceptionKind as K, reconcile_accounting};
    use actuarial_math::product::ProjectionItem;
    use actuarial_math::reinsurance::{
        CededMonthFlows, MonthlyBlockReinsurance, MonthlyTreatyReinsurance,
    };
    use std::time::Duration;

    fn load_prod_cfg() -> (ProductMappingConfig, ChartOfAccounts) {
        let mut raw = include_str!("../../../starter/config/product_mappings.toml").to_string();
        raw.push_str(
            r#"
[products.WL_20PAY]
kind = "whole_life"
inforce_types = ["WholeLife"]
[products.WL_20PAY.params]
premium_years = 20
cash_value_factors = [0.0, 0.03, 0.06, 0.09, 0.12]
[products.WL_20PAY.accounts]
cash = "00110100"
suspense = "00110190"
PremiumReceived = "00411000"
first_year_premium = "20411001"
renewal_premium = "20411002"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
MaturityBenefit = "00516532"
ReserveChange = "00214000"
reserve_expense = "00514050"
"#,
        );
        let cfg = ProductMappingConfig::parse(&raw).expect("parse starter + WL_20PAY mappings");
        (cfg, ChartOfAccounts::from_standard_accounts())
    }

    fn empty_month(month: u32) -> MonthlyBlockResult {
        MonthlyBlockResult {
            month,
            credited_rate: 0.04,
            earned_rate: 0.045,
            cash_flows: BlockCashFlows::default(),
            ending_asset_portfolio: AssetPortfolio::new(100_000.0),
            total_account_value: 0.0,
            total_reserves: HashMap::new(),
            reserve_movements: HashMap::new(),
            total_policy_loans: 0.0,
            policy_count: 10,
            total_eom_inforce: 10.0,
            total_face_amount: 100_000.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
            by_product: BTreeMap::new(),
        }
    }

    fn make_run(blocks: Vec<(&str, Vec<MonthlyBlockResult>)>) -> AlmRunResult {
        AlmRunResult {
            block_results: blocks.into_iter().map(|(k, v)| (k.into(), v)).collect(),
            elapsed: Duration::ZERO,
            reconcile_elapsed: Duration::ZERO,
            reserve_elapsed: Duration::ZERO,
            reserve_timing_split: Default::default(),
            block_month_elapsed: Duration::ZERO,
            liability_step_elapsed: Duration::ZERO,
            assurance_capture_elapsed: Duration::ZERO,
            reconciliation_elapsed: Duration::ZERO,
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
    }

    fn flow_map(items: &[(ProjectionItem, f64)]) -> BlockCashFlows {
        let mut cf = BlockCashFlows::default();
        for &(k, v) in items {
            cf.items.insert(k, v);
        }
        cf
    }

    fn has_ex(rep: &AccountingVerificationReport, kinds: &[K]) {
        for k in kinds {
            let ok = rep.exception_counts_by_kind.contains_key(k);
            assert!(ok, "missing {k:?} in {:?}", rep.exceptions);
        }
    }

    fn off_opts(prods: &[&str]) -> AlmAccountingReconciliationOptions {
        let d = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut o = AlmAccountingReconciliationOptions::offline(d);
        for &p in prods {
            o.product_codes_by_product.insert(p.into(), p.into());
        }
        o
    }

    fn mw(mo: u32, prods: &[(&str, &[(ProjectionItem, f64)])], rsv: f64) -> MonthlyBlockResult {
        let mut m = empty_month(mo);
        for &(p, items) in prods {
            m.by_product.insert(p.into(), flow_map(items));
        }
        if rsv > 0.0 {
            m.total_reserves.insert("statutory".into(), rsv);
        }
        m
    }

    #[test]
    fn ul_post_once_presentation_and_offline_bridge_pass() {
        let (cfg, chart) = load_prod_cfg();
        let cf = [
            (ProjectionItem::FirstYearPremium, 1250.253),
            (ProjectionItem::CoiCharge, 42.10),
        ];
        let run = make_run(vec![("BLK_UL", vec![mw(0, &[("UL_BASIC", &cf)], 900.0)])]);
        let opts = off_opts(&["UL_BASIC"]);
        let inp = build_alm_accounting_input(&run, &cfg, &chart, &opts).unwrap();
        let rep = reconcile_accounting(&inp, &NumericalPolicy::default_policy());
        assert!(rep.all_passed(), "{:?}", rep.exceptions);
        assert_eq!(rep.expected_non_posting_events, 1);
        assert_eq!(rep.working_store_state, ExternalBridgeState::Unavailable);
        assert_eq!(rep.permanent_rollup_state, ExternalBridgeState::Unavailable);
        for (b, ln, cl) in [
            (AccountingBasis::Statutory, "Premium Income", "Revenue"),
            (AccountingBasis::Gaap, "Policyholder Deposits", "Liability"),
        ] {
            let s = inp
                .statement_lines
                .iter()
                .find(|s| s.basis == b && s.account_code == "30411001")
                .unwrap();
            assert_eq!(
                (
                    s.statement_line.as_str(),
                    s.statement_class.as_str(),
                    s.journal_event_count
                ),
                (ln, cl, 1)
            );
        }
    }

    #[test]
    fn multi_product_reserves_reinsurance_failures_and_eqv_parity() {
        let (cfg, chart) = load_prod_cfg();
        let p1 = [(ProjectionItem::FirstYearPremium, 2000.0)];
        let p2 = [(ProjectionItem::FirstYearPremium, 1500.0)];
        let mut m0 = mw(0, &[("TERM_20", &p1), ("WL_20PAY", &p2)], 1200.0);
        m0.cash_flows.expenses_paid = 75.0;
        m0.realized_gains = 25.0;
        let tr = |id: &str, k: &str, f: CededMonthFlows| MonthlyTreatyReinsurance {
            treaty_id: id.into(),
            treaty_kind: k.into(),
            flows: f,
            initial_consideration: 0.0,
            initial_commission: 0.0,
        };
        let c1 = CededMonthFlows {
            ceded_premium: 400.0,
            ceding_commission: 100.0,
            ceded_death_claim: 50.0,
            ..Default::default()
        };
        let c2 = CededMonthFlows {
            yrt_premium: 80.0,
            ..Default::default()
        };
        m0.reinsurance = Some(Box::new(MonthlyBlockReinsurance {
            by_treaty: BTreeMap::from([
                ("T_COINS".into(), tr("T_COINS", "coinsurance", c1)),
                ("T_YRT".into(), tr("T_YRT", "yrt", c2)),
            ]),
            reserve_credit: HashMap::new(),
            net_ceded_cash_flow: -330.0,
        }));
        let p3 = [(ProjectionItem::FirstYearPremium, 800.0)];
        let (t0, t1) = (mw(0, &[("TERM_20", &p3)], 1200.0), mw(1, &[], 1350.0));
        let run = make_run(vec![
            ("BLK_MIX", vec![m0, empty_month(1)]),
            ("BLK_TERM", vec![t0, t1]),
        ]);
        let opts = off_opts(&["TERM_20", "WL_20PAY"]);
        let pol = NumericalPolicy::default_policy();
        let cin = build_alm_accounting_input(&run, &cfg, &chart, &opts).unwrap();
        let crep = reconcile_accounting(&cin, &pol);
        assert!(crep.all_passed(), "{:?}", crep.exceptions);
        let rsv_b: BTreeSet<_> = cin
            .statement_lines
            .iter()
            .filter(|s| s.account_code == "00214000")
            .map(|s| s.basis)
            .collect();
        assert_eq!(rsv_b, BTreeSet::from([AccountingBasis::Statutory]));
        let ov = cin
            .expected_events
            .iter()
            .filter(|e| e.category == "block_overhead")
            .count();
        assert_eq!(ov, 1);

        let pos = |i: &AccountingReconciliationInput, n: &str| {
            i.journal_groups
                .iter()
                .position(|j| j.event_id.as_deref().is_some_and(|s| s.contains(n)))
                .unwrap()
        };
        let mut om = cin.clone();
        om.journal_groups.remove(pos(&om, "TERM_20"));
        om.roll_forwards.clear();
        let r_om = reconcile_accounting(&om, &pol);
        assert!(!r_om.acc01_passed && r_om.acc02_passed);
        has_ex(&r_om, &[K::MissingJournalGroup]);

        let mut sp = cin.clone();
        sp.journal_groups[0].lines[1].account_code = "00110190".into();
        sp.roll_forwards.clear();
        let r_sp = reconcile_accounting(&sp, &pol);
        assert!(!r_sp.acc01_passed);
        has_ex(&r_sp, &[K::SuspenseRouting, K::WrongAccountMapping]);

        let mut br = cin.clone();
        br.journal_groups.remove(pos(&br, "T_COINS:ceded_premium"));
        br.roll_forwards.clear();
        br.working_store_state = ExternalBridgeState::Verified;
        let drow: RollupRowRecord = serde_json::from_str(
            r#"{"source":"working_store","scenario_id":0,"block_id":"BLK_MIX","month":0,"account_code":"00110100","debit_minor":0,"credit_minor":0,"entry_count":1}"#,
        ).unwrap();
        br.working_store_rows = vec![drow.clone(), drow];
        let r_br = reconcile_accounting(&br, &pol);
        assert!(!r_br.acc01_passed && !r_br.acc03_passed);
        has_ex(&r_br, &[K::IncompleteEventSplit, K::DuplicateRollupImport]);

        let mut ropts = opts.clone();
        ropts.require_working_store = true;
        let r_un = reconcile_alm_accounting(&run, &cfg, &chart, &ropts, &pol).unwrap();
        has_ex(&r_un, &[K::StoreUnavailable]);

        let mut opts1 = opts.clone();
        opts1.scenario_id = 1;
        let sc = [(&run, &opts), (&run, &opts1)];
        let seq = reconcile_multi_scenario_alm_accounting(&sc, &cfg, &chart, &pol, false).unwrap();
        let par = reconcile_multi_scenario_alm_accounting(&sc, &cfg, &chart, &pol, true).unwrap();
        assert!(seq.all_passed());
        assert_eq!(seq, par);
        assert_eq!(
            serde_json::to_string(&seq).unwrap(),
            serde_json::to_string(&par).unwrap()
        );
        let (rep_ev, ev) =
            reconcile_alm_accounting_with_evidence(&run, &cfg, &chart, &opts, &pol).unwrap();
        let rep_plain = reconcile_alm_accounting(&run, &cfg, &chart, &opts, &pol).unwrap();
        assert_eq!(rep_ev, rep_plain);
        let expected_lines: u64 = cin
            .journal_groups
            .iter()
            .map(|g| g.lines.len() as u64)
            .sum();
        assert_eq!(
            ev,
            vec![
                super::super::assurance_timing::RetainedEvidence::new(
                    "journal_lines",
                    expected_lines,
                ),
                super::super::assurance_timing::RetainedEvidence::new(
                    "account_period_roll_forwards",
                    cin.roll_forwards.len() as u64,
                ),
            ]
        );
        assert!(expected_lines > 0 && !cin.roll_forwards.is_empty());
    }

    #[test]
    fn roll_forward_carry_across_inactive_month_passes() {
        let (cfg, chart) = load_prod_cfg();
        let p = [(ProjectionItem::FirstYearPremium, 800.0)];
        let run = make_run(vec![(
            "BLK_RF",
            vec![
                mw(0, &[("TERM_20", &p)], 1200.0),
                mw(1, &[], 1200.0),
                mw(2, &[], 1350.0),
            ],
        )]);
        let opts = off_opts(&["TERM_20"]);
        let inp = build_alm_accounting_input(&run, &cfg, &chart, &opts).unwrap();
        let rows: Vec<_> = inp
            .roll_forwards
            .iter()
            .filter(|r| r.account_code == "00214000")
            .collect();
        let months: Vec<u32> = rows.iter().map(|r| r.month).collect();
        assert_eq!(months, vec![0, 2]);
        assert_eq!(rows[1].opening_minor, rows[0].reported_closing_minor);
        let rep = reconcile_accounting(&inp, &NumericalPolicy::default_policy());
        assert!(rep.all_passed(), "{:?}", rep.exceptions);
    }
}
