//! ALM-level reinsurance wiring (`Coinsurance` & `Yrt`, #447).
//!
//! Encapsulates pre-run v1 validation guards (`REQ-203`, `REQ-401..405`),
//! Phase 2 per-policy ceded cash-flow evaluation (`REQ-201`, `REQ-204`), and
//! end-of-run per-block summary rollup (`REQ-406`, `REQ-503`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use actuarial_math::fixed::FixedProductTemplate;
use actuarial_math::policy_month::schedule::LIMITING_AGE;
use actuarial_math::product::{ProjectionItem, add_months_to_date};
use actuarial_math::reinsurance::{
    BlockReinsuranceSummary, CededMonthFlows, MonthlyBlockReinsurance, MonthlyTreatyReinsurance,
    PolicyMonthReinsuranceInput, ReinsuranceConfig, Treaty, apply_policy_month,
};
use chrono::NaiveDate;
use flexible_engine::MonthlyPeriod;

use crate::diagnostics::{
    Component, Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};

use super::asset_model::AssetModel;
use super::block_product::{
    BlockProduct, FixedReserveSchedule, fixed_reserve_for_checked, schedules_have_cohort_keys,
};
use super::types::{
    AlmRunConfig, AssetPortfolio, BlockState, MonthlyBlockResult, PolicyStateEntry,
};

/// Non-fatal reinsurance warning discovered during pre-run validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReinsuranceValidationWarning {
    /// Block identifier when block-scoped (`None` for run-wide warnings).
    pub block_id: Option<String>,
    /// Machine-readable warning code (`unmatched_reinsurance_config`,
    /// `yrt_term_reserve_absent_using_face`).
    pub code: &'static str,
    /// Human-readable diagnostic message.
    pub message: String,
}

/// Summary returned by [`validate_reinsurance_run`] when all v1 guards pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReinsuranceValidationReport {
    /// Non-fatal warnings to emit as `DiagnosticCategory::ReinsuranceWarning`.
    pub warnings: Vec<ReinsuranceValidationWarning>,
    /// Sorted, deduplicated block IDs where a YRT-covered Term product had no
    /// `fixed_reserves` schedule loaded and fell back to `NAAR = DB` (`REQ-203`).
    pub yrt_term_unscheduled_blocks: Vec<String>,
    /// Matched treaties keyed by `product_id` → `treaty_id` for in-force products.
    pub matched_treaties: BTreeMap<String, String>,
}

/// Validate all v1 reinsurance preconditions against the blocks, products,
/// asset models, reserve schedules, and projection horizon (`REQ-203`,
/// `REQ-401..405`).
pub fn validate_reinsurance_run(
    reinsurance: &ReinsuranceConfig,
    blocks: &[BlockState],
    config: &AlmRunConfig,
    asset_models: &HashMap<String, Box<dyn AssetModel>>,
    products: &HashMap<String, Arc<BlockProduct>>,
    fixed_reserves: &HashMap<String, Arc<FixedReserveSchedule>>,
    dynamic_hedging_enabled: bool,
) -> Result<ReinsuranceValidationReport, Vec<String>> {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<ReinsuranceValidationWarning> = Vec::new();

    if let Err(err) = reinsurance.validate() {
        errors.push(format!("invalid reinsurance configuration: {err}"));
        return Err(errors);
    }

    // REQ-402: Refuse combining reinsurance with #450 dynamic hedging or #449
    // liability-immunizing reinvestment (which read gross liabilities against
    // net post-reinsurance assets).
    if let Err(msg) =
        super::AlmFeatures::check_reinsurance_dynamic_hedging_exclusion(dynamic_hedging_enabled)
    {
        errors.push(msg);
    }

    let mut model_ids: Vec<&str> = asset_models.keys().map(String::as_str).collect();
    model_ids.sort_unstable();
    for block_id in model_ids {
        if let Some(model) = asset_models.get(block_id)
            && let Some(mode) = model.gross_liability_immunization_mode()
        {
            errors.push(format!(
                "reinsurance cannot be combined with {mode} on block '{block_id}' in v1 \
                 (see spec/reinsurance-engine-wiring REQ-402)"
            ));
        }
    }

    let projection_start = config.projection_start_date;
    let projection_end = add_months_to_date(projection_start, config.projection_months);
    let has_fixed_cohorts = schedules_have_cohort_keys(fixed_reserves);

    let mut matched_treaties: BTreeMap<String, String> = BTreeMap::new();
    let mut checked_coinsurance_ids: BTreeSet<String> = BTreeSet::new();
    let mut refused_product_kinds: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut missing_wl_schedules: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut yrt_term_unscheduled: BTreeSet<String> = BTreeSet::new();

    for block in blocks {
        for entry in &block.policies {
            if !entry.state.is_inforce() {
                continue;
            }
            let Some(treaty) = reinsurance.find_treaty_for(&entry.product_id) else {
                continue;
            };
            matched_treaties
                .entry(entry.product_id.clone())
                .or_insert_with(|| treaty.id().to_string());

            let Some(product) = products.get(&entry.product_key) else {
                // MissingProduct is already caught by `validate_alm_run`.
                continue;
            };

            // REQ-403: v1 product-kind gate (UL and Fixed Term/Whole Life only).
            let unsupported_kind: Option<&'static str> = match &**product {
                BlockProduct::UniversalLife(_) | BlockProduct::Fixed(_) => None,
                BlockProduct::DeferredAnnuity(_) => Some("DeferredAnnuity (VA/RILA/Fixed Annuity)"),
                BlockProduct::Iswl(_) => Some("ISWL"),
                BlockProduct::ParWl(_) => Some("Par Whole Life"),
            };
            if let Some(kind_label) = unsupported_kind {
                let key = (
                    block.block_id.clone(),
                    entry.product_id.clone(),
                    treaty.id().to_string(),
                );
                if refused_product_kinds.insert(key) {
                    errors.push(format!(
                        "reinsurance treaty '{}' on block '{}' product '{}' ({kind_label}) is \
                         unsupported in v1: only Universal Life, Term, and Whole Life are \
                         permitted (REQ-403)",
                        treaty.id(),
                        block.block_id,
                        entry.product_id
                    ));
                }
                continue;
            }

            match treaty {
                Treaty::Coinsurance(c) => {
                    // REQ-401: Refuse mid-run coinsurance start or expiry in v1.
                    if checked_coinsurance_ids.insert(c.treaty_id.clone()) {
                        if c.effective_date > projection_start {
                            errors.push(format!(
                                "coinsurance treaty '{}': effective_date ({}) is after \
                                 projection_start_date ({}); mid-run coinsurance inception is \
                                 unsupported in v1 (REQ-401)",
                                c.treaty_id, c.effective_date, projection_start
                            ));
                        }
                        if let Some(exp) = c.expiry_date
                            && exp < projection_end
                        {
                            errors.push(format!(
                                "coinsurance treaty '{}': expiry_date ({}) is before \
                                 projection_end_date ({}); mid-run coinsurance recapture/expiry \
                                 is unsupported in v1 (REQ-401)",
                                c.treaty_id, exp, projection_end
                            ));
                        }
                    }
                }
                Treaty::Yrt(y) => {
                    // REQ-203: YRT NAAR reserve schedule checks for Fixed products.
                    if let BlockProduct::Fixed(fixed) = &**product
                        && fixed_reserve_for_checked(fixed_reserves, entry, has_fixed_cohorts)
                            .is_none()
                    {
                        match fixed.template {
                            FixedProductTemplate::WholeLife { .. } => {
                                let key = (
                                    block.block_id.clone(),
                                    entry.product_key.clone(),
                                    y.treaty_id.clone(),
                                );
                                if missing_wl_schedules.insert(key) {
                                    errors.push(format!(
                                        "YRT treaty '{}' on Whole Life product '{}' (key '{}') in \
                                         block '{}' requires a statutory fixed_reserves schedule \
                                         for NAAR calculation (REQ-203)",
                                        y.treaty_id,
                                        entry.product_id,
                                        entry.product_key,
                                        block.block_id
                                    ));
                                }
                            }
                            FixedProductTemplate::Term { .. } => {
                                if yrt_term_unscheduled.insert(block.block_id.clone()) {
                                    warnings.push(ReinsuranceValidationWarning {
                                        block_id: Some(block.block_id.clone()),
                                        code: "yrt_term_reserve_absent_using_face",
                                        message: format!(
                                            "yrt_term_reserve_absent_using_face: block '{}' \
                                             product '{}' under YRT treaty '{}' has no \
                                             fixed_reserves schedule; using 0.0 reserve (NAAR = \
                                             death benefit) for v1 YRT calculation",
                                            block.block_id, entry.product_id, y.treaty_id
                                        ),
                                    });
                                }
                            }
                        }
                    }

                    // REQ-404: Pre-check YRT attained age coverage across active
                    // in-coverage months 1..=projection_months.
                    let (max_policy_month, max_age_months) = match &**product {
                        BlockProduct::Fixed(fixed) => match fixed.template {
                            FixedProductTemplate::Term { term_years, .. } => {
                                (Some(term_years.saturating_mul(12)), None)
                            }
                            FixedProductTemplate::WholeLife { .. } => {
                                (None, Some(LIMITING_AGE.saturating_mul(12)))
                            }
                        },
                        BlockProduct::UniversalLife(ul) => {
                            (None, Some(ul.maturity_age.saturating_mul(12)))
                        }
                        BlockProduct::DeferredAnnuity(_)
                        | BlockProduct::Iswl(_)
                        | BlockProduct::ParWl(_) => (None, None),
                    };

                    for m in 1..=config.projection_months {
                        let proj_date = add_months_to_date(projection_start, m);
                        if !y.is_active_on(proj_date) {
                            continue;
                        }
                        let bom_policy_month = entry.state.policy_month.saturating_add(m - 1);
                        let bom_age_months = entry.state.attained_age_months.saturating_add(m - 1);
                        if max_policy_month.is_some_and(|max_m| bom_policy_month > max_m) {
                            break;
                        }
                        if max_age_months.is_some_and(|max_a| bom_age_months >= max_a) {
                            break;
                        }
                        let attained_age = bom_age_months / 12;
                        if y.rate_at_age(attained_age).is_none() {
                            let max_age = y
                                .min_age
                                .saturating_add(y.yrt_rates.len().saturating_sub(1) as u32);
                            errors.push(format!(
                                "YRT treaty '{}' on block '{}' policy '{}' (product '{}') reaches \
                                 attained age {attained_age} at projection month {m} ({proj_date}), \
                                 outside YRT rate table range [{}..={max_age}] (REQ-404)",
                                y.treaty_id,
                                block.block_id,
                                entry.policy_id,
                                entry.product_id,
                                y.min_age
                            ));
                            break;
                        }
                    }
                }
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    // REQ-405: Emit warning when reinsurance config is attached but matches zero
    // in-force policies in the run.
    if matched_treaties.is_empty() && !blocks.is_empty() {
        warnings.push(ReinsuranceValidationWarning {
            block_id: None,
            code: "unmatched_reinsurance_config",
            message: "unmatched_reinsurance_config: reinsurance_config is configured, but zero \
                      treaties matched any in-force product in this run"
                .to_string(),
        });
    }

    Ok(ReinsuranceValidationReport {
        warnings,
        yrt_term_unscheduled_blocks: yrt_term_unscheduled.into_iter().collect(),
        matched_treaties,
    })
}

/// Pre-resolved per-block treaty lookup table built once per block-month
/// before stepping policies (`REQ-204`).
pub(crate) struct BlockReinsuranceStepContext<'a> {
    pub projection_date: NaiveDate,
    /// Distinct treaties matched by at least one product in this block,
    /// sorted by `treaty_id` for deterministic `BTreeMap` assembly.
    pub matched_treaties: Vec<&'a Treaty>,
    /// Indexed by `product_idx` (into `products_here`) → index into `matched_treaties`.
    pub treaty_for_product_idx: Vec<Option<usize>>,
    pub has_fixed_cohorts: bool,
}

impl<'a> BlockReinsuranceStepContext<'a> {
    /// Build a step context for `products_here`, returning `None` when no
    /// product in the block matches any treaty in `reinsurance` (zero overhead
    /// on unceded blocks).
    pub(crate) fn for_block(
        reinsurance: &'a ReinsuranceConfig,
        products_here: &[String],
        projection_date: NaiveDate,
        has_fixed_cohorts: bool,
    ) -> Option<Self> {
        let mut by_id: BTreeMap<&'a str, &'a Treaty> = BTreeMap::new();
        let mut raw_matches: Vec<Option<&'a str>> = Vec::with_capacity(products_here.len());
        for product_id in products_here {
            if let Some(treaty) = reinsurance.find_treaty_for(product_id) {
                by_id.insert(treaty.id(), treaty);
                raw_matches.push(Some(treaty.id()));
            } else {
                raw_matches.push(None);
            }
        }
        if by_id.is_empty() {
            return None;
        }
        let matched_treaties: Vec<&'a Treaty> = by_id.values().copied().collect();
        let id_to_idx: HashMap<&'a str, usize> = matched_treaties
            .iter()
            .enumerate()
            .map(|(i, t)| (t.id(), i))
            .collect();
        let treaty_for_product_idx: Vec<Option<usize>> = raw_matches
            .into_iter()
            .map(|opt| opt.map(|id| id_to_idx[id]))
            .collect();
        Some(Self {
            projection_date,
            matched_treaties,
            treaty_for_product_idx,
            has_fixed_cohorts,
        })
    }
}

/// Evaluate ceded cash flows for a single stepped policy-month (`REQ-201`,
/// `REQ-203`, `REQ-204`).
///
/// `bom_av` is the unweighted per-policy beginning-of-month account value
/// (`entry.state.account_value` before stepping — NOT `period.bom_account_value`,
/// which is pool-level `av * bom_inforce`).
#[expect(clippy::too_many_arguments)]
pub(crate) fn evaluate_policy_month(
    scenario_id: usize,
    treaty_order: u32,
    treaty: &Treaty,
    entry: &PolicyStateEntry,
    product: &BlockProduct,
    fixed_reserves: &HashMap<String, Arc<FixedReserveSchedule>>,
    has_fixed_cohorts: bool,
    bom_av: f64,
    bom_policy_month: u32,
    bom_attained_age_months: u32,
    projection_date: NaiveDate,
    period: &MonthlyPeriod,
    block_id: &str,
    alm_month: u32,
    collector: &DiagnosticCollector,
) -> (
    CededMonthFlows,
    actuarial_math::common::PolicyMonthReinsuranceObservation,
) {
    let record_err = |message: String| {
        collector.record(Diagnostic {
            severity: Severity::Error,
            category: DiagnosticCategory::ReinsuranceWarning,
            context: DiagnosticContext::alm_policy(block_id, &entry.policy_id, alm_month),
            message,
        });
    };
    let mk_input = |reserve_or_av_unit| PolicyMonthReinsuranceInput {
        projection_date,
        attained_age: bom_attained_age_months / 12,
        bom_inforce: period.bom_inforce,
        death_benefit_unit: period.death_benefit,
        reserve_or_av_unit,
        first_year_premium: period.item_amount(ProjectionItem::FirstYearPremium),
        renewal_premium: period.item_amount(ProjectionItem::RenewalPremium),
        death_claims: period.death_claims,
        surrender_benefits: period.surrender_benefits,
        maturity_benefit: period.maturity_benefit,
        monthly: true,
    };

    let reserve_or_av_unit = match product {
        BlockProduct::UniversalLife(_) => bom_av,
        BlockProduct::Fixed(fixed) => {
            match fixed_reserve_for_checked(fixed_reserves, entry, has_fixed_cohorts) {
                Some(schedule) => {
                    schedule.per_unit_at(bom_policy_month.saturating_sub(1))
                        * entry.overrides.face_amount
                }
                None => match fixed.template {
                    FixedProductTemplate::Term { .. } => 0.0,
                    FixedProductTemplate::WholeLife { .. } => {
                        if matches!(treaty, Treaty::Yrt(_)) {
                            record_err(format!(
                                "YRT treaty '{}' on Whole Life product '{}' has no \
                                 fixed_reserves schedule; skipping policy-month",
                                treaty.id(),
                                entry.product_id
                            ));
                            let inp = mk_input(0.0);
                            let obs = super::reinsurance_reconciliation::observe_policy_month(
                                scenario_id,
                                block_id,
                                alm_month,
                                treaty_order,
                                treaty,
                                entry,
                                &inp,
                                0.0,
                                Err(()),
                            );
                            return (CededMonthFlows::default(), obs);
                        }
                        0.0
                    }
                },
            }
        }
        BlockProduct::DeferredAnnuity(_) | BlockProduct::Iswl(_) | BlockProduct::ParWl(_) => {
            record_err(format!(
                "reinsurance treaty '{}' reached unsupported product kind for '{}' at \
                 month {alm_month}",
                treaty.id(),
                entry.product_id
            ));
            let inp = mk_input(0.0);
            let obs = super::reinsurance_reconciliation::observe_policy_month(
                scenario_id,
                block_id,
                alm_month,
                treaty_order,
                treaty,
                entry,
                &inp,
                0.0,
                Err(()),
            );
            return (CededMonthFlows::default(), obs);
        }
    };

    let input = mk_input(reserve_or_av_unit);
    let mk_obs = |flows_res| {
        super::reinsurance_reconciliation::observe_policy_month(
            scenario_id,
            block_id,
            alm_month,
            treaty_order,
            treaty,
            entry,
            &input,
            reserve_or_av_unit,
            flows_res,
        )
    };
    match apply_policy_month(treaty, &input) {
        Ok(flows) => (flows, mk_obs(Ok(flows))),
        Err(err) => {
            record_err(format!(
                "reinsurance treaty '{}' failed for policy '{}' at month {alm_month}: {err}",
                treaty.id(),
                entry.policy_id
            ));
            (CededMonthFlows::default(), mk_obs(Err(())))
        }
    }
}

/// Assemble a block-month's [`MonthlyBlockReinsurance`] from accumulated
/// per-treaty ceded flows (in deterministic `treaty_id` order).
pub(crate) fn finalize_block_month_reinsurance(
    ctx: &BlockReinsuranceStepContext<'_>,
    per_treaty_flows: Vec<CededMonthFlows>,
) -> Box<MonthlyBlockReinsurance> {
    let mut by_treaty = BTreeMap::new();
    let mut net_ceded_cash_flow = 0.0;
    for (treaty, flows) in ctx.matched_treaties.iter().zip(per_treaty_flows) {
        let tr = MonthlyTreatyReinsurance {
            treaty_id: treaty.id().to_string(),
            treaty_kind: treaty.kind_str().to_string(),
            flows,
            initial_consideration: 0.0,
            initial_commission: 0.0,
        };
        net_ceded_cash_flow += tr.net_cash_flow();
        by_treaty.insert(tr.treaty_id.clone(), tr);
    }
    Box::new(MonthlyBlockReinsurance {
        by_treaty,
        reserve_credit: HashMap::new(),
        net_ceded_cash_flow,
    })
}

/// Record pre-run validation warnings into the [`DiagnosticCollector`].
pub(crate) fn emit_validation_warnings(
    report: &ReinsuranceValidationReport,
    collector: &DiagnosticCollector,
) {
    for w in &report.warnings {
        let context = match &w.block_id {
            Some(bid) => DiagnosticContext::alm(bid, 0),
            None => DiagnosticContext {
                component: Some(Component::AlmOrchestrator),
                ..Default::default()
            },
        };
        collector.record(Diagnostic {
            severity: Severity::Warning,
            category: DiagnosticCategory::ReinsuranceWarning,
            context,
            message: w.message.clone(),
        });
    }
}

/// Return `(treaty_id, ceded_percentage)` when `reinsurance` assigns an active
/// `CoinsuranceTreaty` with `ceded_percentage > 0.0` to `product_id` on
/// `valuation_date`. Returns `None` for YRT or unceded products (`REQ-301`).
pub(crate) fn active_coinsurance_for<'a>(
    reinsurance: &'a ReinsuranceConfig,
    product_id: &str,
    valuation_date: NaiveDate,
) -> Option<(&'a str, f64)> {
    match reinsurance.find_treaty_for(product_id) {
        Some(Treaty::Coinsurance(c))
            if c.ceded_percentage > 0.0 && c.is_active_on(valuation_date) =>
        {
            Some((c.treaty_id.as_str(), c.ceded_percentage))
        }
        _ => None,
    }
}

/// Add a single policy's coinsurance reserve credit contribution into
/// `credits_by_treaty[treaty_id][basis]` (`REQ-301`).
#[inline]
pub(crate) fn record_treaty_reserve_credit(
    credits_by_treaty: &mut BTreeMap<String, HashMap<String, f64>>,
    treaty_id: &str,
    basis: &str,
    credit: f64,
) {
    if credit == 0.0 {
        return;
    }
    let basis_map = if let Some(m) = credits_by_treaty.get_mut(treaty_id) {
        m
    } else {
        credits_by_treaty.entry(treaty_id.to_string()).or_default()
    };
    if let Some(slot) = basis_map.get_mut(basis) {
        *slot += credit;
    } else {
        basis_map.insert(basis.to_string(), credit);
    }
}

/// Merge one `BTreeMap<treaty_id, HashMap<basis, credit>>` into another in
/// deterministic treaty order.
pub(crate) fn merge_treaty_reserve_credits(
    dst: &mut BTreeMap<String, HashMap<String, f64>>,
    src: BTreeMap<String, HashMap<String, f64>>,
) {
    for (tid, basis_map) in src {
        let target = dst.entry(tid).or_default();
        for (basis, val) in basis_map {
            if let Some(slot) = target.get_mut(basis.as_str()) {
                *slot += val;
            } else {
                target.insert(basis, val);
            }
        }
    }
}

/// Accumulate coinsurance reserve credits for fixed products (Term / Whole Life)
/// from `fixed_reserves` per policy (`REQ-301`), isolating coinsured shares on
/// multi-product blocks.
pub(crate) fn accumulate_fixed_reinsurance_credits(
    fixed_reserves: &HashMap<String, Arc<FixedReserveSchedule>>,
    policies: &[PolicyStateEntry],
    reinsurance: &ReinsuranceConfig,
    valuation_date: NaiveDate,
    credits_by_treaty: &mut BTreeMap<String, HashMap<String, f64>>,
) {
    if fixed_reserves.is_empty() {
        return;
    }
    let has_cohort_keys = schedules_have_cohort_keys(fixed_reserves);
    for entry in policies {
        let Some((tid, pct)) =
            active_coinsurance_for(reinsurance, &entry.product_id, valuation_date)
        else {
            continue;
        };
        let Some(schedule) = fixed_reserve_for_checked(fixed_reserves, entry, has_cohort_keys)
        else {
            continue;
        };
        let credit = pct * schedule.policy_reserve(entry.overrides.face_amount, &entry.state);
        record_treaty_reserve_credit(credits_by_treaty, tid, &schedule.basis, credit);
    }
}

/// Sum per-treaty reserve credits into a single block-level `basis -> credit`
/// map in deterministic treaty order (`REQ-301`).
pub(crate) fn sum_reserve_credits(
    credits_by_treaty: &BTreeMap<String, HashMap<String, f64>>,
) -> HashMap<String, f64> {
    let mut total: HashMap<String, f64> = HashMap::new();
    for basis_map in credits_by_treaty.values() {
        for (basis, &val) in basis_map {
            if val != 0.0 {
                if let Some(slot) = total.get_mut(basis.as_str()) {
                    *slot += val;
                } else {
                    total.insert(basis.clone(), val);
                }
            }
        }
    }
    total
}

/// Apply Month-0 coinsurance opening transfer on a seasoned in-force block
/// (`REQ-202`, `REQ-603`):
/// - Opening statutory reserve credit $C_0 = p \cdot R_0$
/// - `initial_consideration = C_0` (`Outgo` on `00519000` vs. Cash)
/// - `initial_commission = match commission_rate { Some(r) => C_0 * r, None => 0.0 }` (`00419042`)
/// - Adjusts `AssetPortfolio.{cash, book_value, market_value}` by `initial_commission - initial_consideration`
///
/// Returns `None` on at-issue blocks with zero opening credits (0-ULP unchanged).
pub(crate) fn apply_month0_opening_transfer(
    reinsurance: &ReinsuranceConfig,
    credits_by_treaty: &BTreeMap<String, HashMap<String, f64>>,
    portfolio: &mut AssetPortfolio,
) -> Option<Box<MonthlyBlockReinsurance>> {
    let reserve_credit = sum_reserve_credits(credits_by_treaty);
    if reserve_credit.is_empty() {
        return None;
    }

    let mut by_treaty = BTreeMap::new();
    let mut total_net_transfer = 0.0;
    for (tid, basis_map) in credits_by_treaty {
        let Some(Treaty::Coinsurance(c)) = reinsurance.treaty_by_id(tid) else {
            continue;
        };
        let stat_credit = match basis_map.get(super::transaction_generator::BOOKED_RESERVE_BASIS) {
            Some(&v) => v,
            None => continue,
        };
        let initial_consideration = if stat_credit > 0.0 { stat_credit } else { 0.0 };
        let initial_commission = match c.commission_rate {
            Some(rate) => initial_consideration * rate,
            None => 0.0,
        };
        let tr = MonthlyTreatyReinsurance {
            treaty_id: tid.clone(),
            treaty_kind: c.treaty_kind_str(),
            flows: CededMonthFlows::default(),
            initial_consideration,
            initial_commission,
        };
        total_net_transfer += tr.net_cash_flow();
        by_treaty.insert(tid.clone(), tr);
    }

    if total_net_transfer != 0.0 {
        portfolio.cash += total_net_transfer;
        portfolio.book_value += total_net_transfer;
        portfolio.market_value += total_net_transfer;
    }

    Some(Box::new(MonthlyBlockReinsurance {
        by_treaty,
        reserve_credit,
        net_ceded_cash_flow: total_net_transfer,
    }))
}

trait CoinsuranceKindLabel {
    fn treaty_kind_str(&self) -> String;
}

impl CoinsuranceKindLabel for actuarial_math::reinsurance::CoinsuranceTreaty {
    fn treaty_kind_str(&self) -> String {
        "coinsurance".to_string()
    }
}

/// Fold per-month [`MonthlyBlockReinsurance`] into end-of-run per-block
/// [`BlockReinsuranceSummary`] records and emit one `ReinsuranceApplied`
/// info diagnostic per covered block (`REQ-406`).
pub(crate) fn collect_reinsurance_summaries(
    block_results: &HashMap<String, Vec<MonthlyBlockResult>>,
    projection_months: u32,
    collector: &DiagnosticCollector,
) -> BTreeMap<String, BlockReinsuranceSummary> {
    let mut block_ids: Vec<&String> = block_results.keys().collect();
    block_ids.sort();

    let mut summaries = BTreeMap::new();
    for block_id in block_ids {
        let months = &block_results[block_id];
        let mut summary = BlockReinsuranceSummary::default();
        let mut any = false;
        for m in months {
            if let Some(ref reins) = m.reinsurance {
                any = true;
                summary.record_month(reins);
            }
        }
        if any {
            collector.record(Diagnostic {
                severity: Severity::Info,
                category: DiagnosticCategory::ReinsuranceApplied,
                context: DiagnosticContext::alm(block_id, projection_months),
                message: format!(
                    "reinsurance summary: treaties=[{}] active_months={} \
                     ceded_premium={:.2} yrt_premium={:.2} commission={:.2} \
                     ceded_death={:.2} ceded_surrender={:.2} ceded_maturity={:.2} \
                     net_ceded_cf={:.2}",
                    summary.active_treaties.join(","),
                    summary.active_months,
                    summary.total_ceded_premium,
                    summary.total_yrt_premium,
                    summary.total_ceding_commission,
                    summary.total_ceded_death_claims,
                    summary.total_ceded_surrenders,
                    summary.total_ceded_maturity_benefits,
                    summary.total_net_ceded_cash_flow,
                ),
            });
            summaries.insert(block_id.clone(), summary);
        }
    }
    summaries
}
