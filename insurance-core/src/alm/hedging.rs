//! ALM integration glue for outer-loop dynamic VA hedging
//! (`spec/va-dynamic-hedging` REQ-302..REQ-304, REQ-403, REQ-503).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use actuarial_math::gpu::VaSensitivity;
use actuarial_math::hedging::{
    BlockHedgeSummary, DynamicHedgeConfig, HedgeBookState, HedgeDeltaSource, HedgeFinishOutcome,
    HedgeGreekSignal, HedgeGreekTarget, HedgeMonthMarket, HedgeStepOutcome,
    MonthlyHedgeAttribution, ScenarioHedgeOutcome,
};
use actuarial_math::product::ProjectionItem;
use actuarial_math::scenario::AssetClass;

use crate::diagnostics::{
    Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, Severity,
};

use super::block_product::BlockProduct;
use super::types::{
    BlockCashFlows, BlockState, MonthlyBlockResult, MonthlyEconomicData, VaBlockGreeks,
};

/// Whether a block contains at least one Variable Annuity (`DeferredAnnuity::Variable`)
/// product (`REQ-304`).
pub(super) fn block_has_va_policies(
    block: &BlockState,
    products: &HashMap<String, Arc<BlockProduct>>,
) -> bool {
    block.policies.iter().any(|e| {
        products
            .get(&e.product_key)
            .and_then(|p| p.as_deferred_annuity())
            .is_some_and(|da| da.template.as_variable().is_some())
    })
}

/// Build [`HedgeMonthMarket`] from [`MonthlyEconomicData`].
pub(super) fn build_hedge_market<'a>(
    month: u32,
    econ: &'a MonthlyEconomicData,
) -> HedgeMonthMarket<'a> {
    let (par_curve, float_rate_3m_annual) = match econ.yield_curve.as_ref() {
        Some(yc) if !yc.tenors().is_empty() => (Some(yc.tenors()), yc.rate_at(3)),
        _ => (None, econ.risk_free_rate),
    };
    HedgeMonthMarket {
        month,
        equity_return: econ.equity_return,
        rf_annual: econ.risk_free_rate,
        float_rate_3m_annual,
        par_curve,
    }
}

/// Net VA guarantee cash outflow (`guarantee_claims - rider_fees`) for one
/// block-month across GMDB, GLWB, GMAB, GMMB, and GMIB (`REQ-303`).
pub(super) fn net_guarantee_claims_paid(flows: &BlockCashFlows) -> f64 {
    let of = |item: ProjectionItem| match flows.items.get(&item) {
        Some(&v) => v,
        None => 0.0,
    };
    let gmdb_excess =
        (of(ProjectionItem::DeathClaims) - of(ProjectionItem::AvReleasedAtDeath)).max(0.0);
    let gmmb_excess =
        (of(ProjectionItem::MaturityBenefit) - of(ProjectionItem::AvReleasedAtMaturity)).max(0.0);
    let claims = gmdb_excess
        + gmmb_excess
        + of(ProjectionItem::GlwbPayment)
        + of(ProjectionItem::GmabTopup)
        + of(ProjectionItem::GmibPayment);
    let fees = of(ProjectionItem::GmdbFee)
        + of(ProjectionItem::GlwbFee)
        + of(ProjectionItem::GmabFee)
        + of(ProjectionItem::GmmbFee)
        + of(ProjectionItem::GmibFee);
    claims - fees
}

/// General-account excess guarantee reserve (`total_ag43_reserve - av_total`)
/// matching the quantity differentiated by `VaBlockGreeks` (`GPVAD`, net of
/// unit-linked separate account value).
fn guarantee_reserve(
    total_reserves: &HashMap<String, f64>,
    target_basis: &str,
    total_account_value: f64,
    fallback: f64,
) -> f64 {
    match total_reserves.get(target_basis) {
        Some(&total_ag43) => total_ag43 - total_account_value,
        None => fallback,
    }
}

/// Extract the block's [`HedgeGreekSignal`] for `cfg` from month `va_greeks`.
pub(super) fn extract_va_hedge_signal(
    cfg: &DynamicHedgeConfig,
    greek_target: HedgeGreekTarget,
    va_greeks: Option<&HashMap<String, VaBlockGreeks>>,
    total_reserves: &HashMap<String, f64>,
    total_account_value: f64,
) -> Option<HedgeGreekSignal> {
    let bg = va_greeks?.get(&cfg.target_basis)?;
    let dollar_delta = match cfg.delta_source {
        HedgeDeltaSource::PrimaryEquityOnly => {
            let d = match greek_target {
                HedgeGreekTarget::Mean => bg.delta_mean,
                HedgeGreekTarget::Cte70 => bg.delta_cte70,
                HedgeGreekTarget::Cte95 => bg.delta_cte95,
            };
            d * bg.delta_basis
        }
        HedgeDeltaSource::AssetClassEquity => {
            let triple = bg
                .extra_sensitivities
                .get(&VaSensitivity::AssetClassDelta(AssetClass::Equity))?;
            let d = match greek_target {
                HedgeGreekTarget::Mean => triple.mean,
                HedgeGreekTarget::Cte70 => triple.cte70,
                HedgeGreekTarget::Cte95 => triple.cte95,
            };
            d * triple.basis
        }
    };
    let rho = match greek_target {
        HedgeGreekTarget::Mean => bg.rho_mean,
        HedgeGreekTarget::Cte70 => bg.rho_cte70,
        HedgeGreekTarget::Cte95 => bg.rho_cte95,
    };
    let primal = match greek_target {
        HedgeGreekTarget::Mean => bg.primal_mean,
        HedgeGreekTarget::Cte70 => bg.primal_cte70,
        HedgeGreekTarget::Cte95 => bg.primal_cte95,
    };
    let target_reserve = guarantee_reserve(
        total_reserves,
        &cfg.target_basis,
        total_account_value,
        primal,
    );
    Some(HedgeGreekSignal {
        dollar_delta,
        rho,
        rate_rho_mode: bg.rate_rho_mode,
        target_reserve,
    })
}

fn record_hedge_fallback(
    collector: &DiagnosticCollector,
    block_id: &str,
    month: u32,
    reason: &str,
    detail: &str,
) {
    collector.record(Diagnostic {
        severity: Severity::Warning,
        category: DiagnosticCategory::HedgeFallback,
        context: DiagnosticContext::alm(block_id, month),
        message: format!("dynamic hedge fallback ({reason}): {detail}"),
    });
}

fn record_hedge_rebalanced(
    collector: &DiagnosticCollector,
    block_id: &str,
    attr: &MonthlyHedgeAttribution,
) {
    collector.record(Diagnostic {
        severity: Severity::Info,
        category: DiagnosticCategory::HedgeRebalanced,
        context: DiagnosticContext::alm(block_id, attr.month),
        message: format!(
            "dynamic hedge rebalanced: target={:?} fut_notional={:.2} swap_notional={:.2} \
             swap_rate={:.4}% net_pnl={:.2} tc={:.2} roll={:.2} basis_residual={:.2}",
            attr.greek_target,
            attr.equity_futures_notional,
            attr.swap_notional,
            attr.swap_fixed_rate * 100.0,
            attr.hedge_net_pnl,
            attr.transaction_costs,
            attr.roll_costs,
            attr.basis_risk_residual,
        ),
    });
}

/// Month-0 inception hedge establishment (`REQ-302`, `REQ-304`).
#[expect(clippy::too_many_arguments)]
pub(super) fn run_hedge_inception(
    cfg: &DynamicHedgeConfig,
    block: &mut BlockState,
    products: &HashMap<String, Arc<BlockProduct>>,
    econ: &MonthlyEconomicData,
    va_greeks: Option<&HashMap<String, VaBlockGreeks>>,
    total_reserves: &HashMap<String, f64>,
    total_account_value: f64,
    collector: &DiagnosticCollector,
) -> Option<Box<MonthlyHedgeAttribution>> {
    let params = match cfg.validate() {
        Ok(p) => p,
        Err(err) => {
            record_hedge_fallback(collector, &block.block_id, 0, "invalid_config", &err);
            return None;
        }
    };
    if !block_has_va_policies(block, products) {
        record_hedge_fallback(
            collector,
            &block.block_id,
            0,
            "non_va_block_skipped",
            "block contains no Variable Annuity policies; skipping dynamic hedging",
        );
        return None;
    }

    let market = build_hedge_market(0, econ);
    let signal = extract_va_hedge_signal(
        cfg,
        params.greek_target,
        va_greeks,
        total_reserves,
        total_account_value,
    );
    let initial_reserve = guarantee_reserve(
        total_reserves,
        &cfg.target_basis,
        total_account_value,
        match signal {
            Some(s) => s.target_reserve,
            None => 0.0,
        },
    );
    let (book, outcome) = HedgeBookState::establish_inception(
        cfg,
        params.greek_target,
        market,
        signal,
        initial_reserve,
    );
    block.asset_portfolio.cash += outcome.rebalance_cash_delta;
    block.asset_portfolio.book_value += outcome.rebalance_cash_delta;
    block.asset_portfolio.market_value += outcome.rebalance_cash_delta;
    block.asset_portfolio.hedge_book = Some(Box::new(book));

    if outcome.used_flat_curve_fallback {
        record_hedge_fallback(
            collector,
            &block.block_id,
            0,
            "flat_curve_fallback",
            "no yield curve on economic data; pricing hedge swap on flat risk_free_rate curve",
        );
    }
    if let Some(reason) = outcome.fallback_reason {
        record_hedge_fallback(
            collector,
            &block.block_id,
            0,
            reason,
            "halted inception hedge establishment due to unavailable or invalid VA Greeks",
        );
    } else if outcome.attribution.rebalanced {
        record_hedge_rebalanced(collector, &block.block_id, &outcome.attribution);
    }

    Some(Box::new(outcome.attribution))
}

/// Phase 3/4 settlement (`t - 1 -> t`) prior to `AssetModel::month_end_valuation`.
pub(super) fn run_hedge_settle(
    cfg: &DynamicHedgeConfig,
    block: &mut BlockState,
    month: u32,
    econ: &MonthlyEconomicData,
    collector: &DiagnosticCollector,
) -> Option<HedgeStepOutcome> {
    let book = block.asset_portfolio.hedge_book.as_deref_mut()?;
    let market = build_hedge_market(month, econ);
    let settlement = book.settle_month(cfg, market);
    block.asset_portfolio.cash += settlement.phase3_cash_delta;
    block.asset_portfolio.book_value += settlement.phase3_cash_delta;
    if settlement.missing_equity_return {
        record_hedge_fallback(
            collector,
            &block.block_id,
            month,
            "missing_equity_return",
            "outer MonthlyEconomicData.equity_return is None with open equity futures; \
             variation margin settlement skipped",
        );
    }
    Some(settlement)
}

/// Post-Phase-5 rebalance & attribution finalization (before Phase 6 snapshot).
#[expect(clippy::too_many_arguments)]
pub(super) fn run_hedge_rebalance(
    cfg: &DynamicHedgeConfig,
    block: &mut BlockState,
    month: u32,
    econ: &MonthlyEconomicData,
    settlement: Option<HedgeStepOutcome>,
    va_greeks: Option<&HashMap<String, VaBlockGreeks>>,
    total_reserves: &HashMap<String, f64>,
    total_account_value: f64,
    cash_flows: &BlockCashFlows,
    collector: &DiagnosticCollector,
) -> Option<Box<MonthlyHedgeAttribution>> {
    let book = block.asset_portfolio.hedge_book.as_deref_mut()?;
    let step = settlement?;
    let market = build_hedge_market(month, econ);
    let signal = extract_va_hedge_signal(
        cfg,
        book.greek_target,
        va_greeks,
        total_reserves,
        total_account_value,
    );
    let current_reserve = guarantee_reserve(
        total_reserves,
        &cfg.target_basis,
        total_account_value,
        match signal {
            Some(s) => s.target_reserve,
            None => book.prev_reserve,
        },
    );
    let net_claims = net_guarantee_claims_paid(cash_flows);
    let had_flat = book.fallback_reasons.contains_key("flat_curve_fallback");

    let finish: HedgeFinishOutcome =
        book.finish_month_and_rebalance(cfg, market, step, signal, current_reserve, net_claims);

    // Phase 4 valuation included `open_swap_mtm` before unwind. Settling `unwound_mtm`
    // into cash is MV-neutral, so `market_value` changes by `-(tc + rc_swap)` while
    // `cash` and `book_value` change by `unwound_mtm - (tc + rc_swap)`.
    let post_phase5_costs = finish.attribution.transaction_costs
        + (finish.attribution.roll_costs - step.futures_roll_cost);
    block.asset_portfolio.cash += finish.rebalance_cash_delta;
    block.asset_portfolio.book_value += finish.rebalance_cash_delta;
    block.asset_portfolio.market_value -= post_phase5_costs;

    if finish.used_flat_curve_fallback && !had_flat {
        *book
            .fallback_reasons
            .entry("flat_curve_fallback".to_string())
            .or_insert(0) += 1;
        record_hedge_fallback(
            collector,
            &block.block_id,
            month,
            "flat_curve_fallback",
            "no yield curve on economic data; pricing hedge swap on flat risk_free_rate curve",
        );
    }
    if let Some(reason) = finish.fallback_reason {
        record_hedge_fallback(
            collector,
            &block.block_id,
            month,
            reason,
            "halted scheduled rebalance due to unavailable or invalid VA Greeks; holding prior positions",
        );
    } else if finish.attribution.rebalanced {
        record_hedge_rebalanced(collector, &block.block_id, &finish.attribution);
    }

    Some(Box::new(finish.attribution))
}

/// Emit end-of-run `HedgeSummary` diagnostics and collect `BlockHedgeSummary` map.
pub(super) fn collect_hedge_summaries(
    blocks: &[BlockState],
    projection_months: u32,
    collector: &DiagnosticCollector,
) -> BTreeMap<String, BlockHedgeSummary> {
    let mut out = BTreeMap::new();
    for block in blocks {
        if let Some(ref book) = block.asset_portfolio.hedge_book {
            let summary = book.summary();
            let sev =
                if summary.skipped_rebalance_months > 0 || !summary.fallback_reasons.is_empty() {
                    Severity::Warning
                } else {
                    Severity::Info
                };
            collector.record(Diagnostic {
                severity: sev,
                category: DiagnosticCategory::HedgeSummary,
                context: DiagnosticContext::alm(&block.block_id, projection_months),
                message: format!(
                    "dynamic hedge summary: rebalanced={} skipped={} max_age={} \
                     total_net_pnl={:.2} tc={:.2} roll={:.2} total_basis_residual={:.2} \
                     mean_abs_basis={:.2} fallbacks={:?}",
                    summary.rebalanced_months,
                    summary.skipped_rebalance_months,
                    summary.max_greeks_age_months,
                    summary.total_hedge_net_pnl,
                    summary.total_transaction_costs,
                    summary.total_roll_costs,
                    summary.total_basis_risk_residual,
                    summary.mean_abs_basis_risk_residual,
                    summary.fallback_reasons,
                ),
            });
            out.insert(block.block_id.clone(), summary);
        }
    }
    out
}

/// Compute the outer-scenario single-pass hedged vs. unhedged [`ScenarioHedgeOutcome`]
/// across all blocks in an `AlmRunResult` (`spec/va-dynamic-hedging` §4, REQ-503).
///
/// Returns `None` when no block carried `hedge_attribution`.
pub(super) fn compute_scenario_hedge_outcome(
    block_results: &HashMap<String, Vec<MonthlyBlockResult>>,
    target_basis: &str,
    outer_rf_rates: &[f64],
) -> Option<ScenarioHedgeOutcome> {
    let any_hedged = block_results
        .values()
        .any(|ms| ms.iter().any(|m| m.hedge_attribution.is_some()));
    if !any_hedged {
        return None;
    }

    // Build outer risk-free discount factors DF(t) = prod_{k=0..t} exp(-r_f[k] / 12)
    // matching va_inner_loop.rs:374.
    let mut dfs = Vec::with_capacity(outer_rf_rates.len() + 1);
    let mut cum_df = 1.0_f64;
    dfs.push(cum_df);
    for &rf in outer_rf_rates {
        cum_df *= actuarial_math::common::det_math::exp(-rf.clamp(-0.5, 1.0) / 12.0);
        dfs.push(cum_df);
    }
    let df_at = |month: u32| -> f64 {
        let idx = month as usize;
        if idx < dfs.len() {
            dfs[idx]
        } else {
            *dfs.last().unwrap_or(&1.0) // allow-silent-default: dfs always has DF(0)=1.0
        }
    };

    let mut out = ScenarioHedgeOutcome::default();
    for months in block_results.values() {
        if months.is_empty() {
            continue;
        }
        let first = months.first().expect("checked non-empty");
        let l0 = guarantee_reserve(
            &first.total_reserves,
            target_basis,
            first.total_account_value,
            0.0,
        );
        let last = months.last().expect("checked non-empty");
        let l_t = guarantee_reserve(
            &last.total_reserves,
            target_basis,
            last.total_account_value,
            0.0,
        );
        let df_t = df_at(last.month);
        let terminal_swap_mtm = match last.hedge_attribution.as_deref() {
            Some(a) => a.swap_mtm,
            None => 0.0,
        };

        let mut pv_guar_cf = 0.0;
        let mut sum_guar_cf = 0.0;
        let mut pv_hedge_cf = 0.0;
        let mut sum_hedge_cf = 0.0;
        for m in months {
            let df_m = df_at(m.month);
            if m.month > 0 {
                let cf_g = net_guarantee_claims_paid(&m.cash_flows);
                pv_guar_cf += df_m * cf_g;
                sum_guar_cf += cf_g;
            }
            if let Some(a) = m.hedge_attribution.as_deref() {
                let cf_h = a.hedge_realized_cash_pnl - a.transaction_costs - a.roll_costs;
                pv_hedge_cf += df_m * cf_h;
                sum_hedge_cf += cf_h;
                out.total_transaction_costs += a.transaction_costs;
                out.total_roll_costs += a.roll_costs;
                if m.month > 0 {
                    out.abs_basis_risk_residual += a.basis_risk_residual.abs();
                }
            }
        }

        let unhedged_cost = pv_guar_cf + df_t * l_t;
        let hedged_cost = unhedged_cost - pv_hedge_cf - df_t * terminal_swap_mtm;
        let unhedged_surplus = -sum_guar_cf - (l_t - l0);
        let hedged_surplus = unhedged_surplus + sum_hedge_cf + terminal_swap_mtm;

        out.unhedged_guarantee_cost_pv += unhedged_cost;
        out.hedged_guarantee_cost_pv += hedged_cost;
        out.unhedged_terminal_surplus_change += unhedged_surplus;
        out.hedged_terminal_surplus_change += hedged_surplus;
    }

    Some(out)
}
