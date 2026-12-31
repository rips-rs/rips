//! Pure dynamic hedge book state machine: inception establishment, monthly
//! settlement, rebalancing, fallback accounting, and attribution
//! (`spec/va-dynamic-hedging` REQ-106, REQ-302, REQ-303).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::gpu::RateRhoMode;

use super::instruments::{
    EquityFuturePosition, EquityFutureSettlement, RateSwapHedgePosition, SwapMonthSettlement,
    par_swap_rate, spot_curve_from_par_or_flat, swap_unit_rho_continuous,
};
use super::{BlockHedgeSummary, DynamicHedgeConfig, HedgeGreekTarget, MonthlyHedgeAttribution};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HedgeGreekSignal {
    pub dollar_delta: f64,
    pub rho: f64,
    pub rate_rho_mode: RateRhoMode,
    pub target_reserve: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct HedgeMonthMarket<'a> {
    pub month: u32,
    pub equity_return: Option<f64>,
    pub rf_annual: f64,
    pub float_rate_3m_annual: f64,
    pub par_curve: Option<&'a [(u32, f64)]>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HedgeStepOutcome {
    pub futures_pnl: f64,
    pub futures_roll_cost: f64,
    pub swap_carry_pnl: f64,
    pub swap_mtm_change: f64,
    pub eom_open_swap_mtm: f64,
    pub phase3_cash_delta: f64,
    pub used_flat_curve_fallback: bool,
    pub missing_equity_return: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HedgeFinishOutcome {
    pub attribution: MonthlyHedgeAttribution,
    pub rebalance_cash_delta: f64,
    pub fallback_reason: Option<&'static str>,
    pub used_flat_curve_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgeBookState {
    pub futures: EquityFuturePosition,
    pub swap: Option<RateSwapHedgePosition>,
    pub greek_target: HedgeGreekTarget,
    pub last_rate_rho_mode: RateRhoMode,
    pub prev_rf_annual: f64,
    pub prev_float_rate_annual: f64,
    pub prev_reserve: f64,
    pub greeks_age_months: u32,
    pub rebalanced_months: u32,
    pub skipped_rebalance_months: u32,
    pub max_greeks_age_months: u32,
    pub total_hedge_net_pnl: f64,
    pub total_transaction_costs: f64,
    pub total_roll_costs: f64,
    pub total_basis_risk_residual: f64,
    pub total_abs_basis_risk_residual: f64,
    pub attribution_months: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fallback_reasons: BTreeMap<String, u32>,
}

fn compute_target_notionals(
    cfg: &DynamicHedgeConfig,
    signal: HedgeGreekSignal,
    curve: &crate::interest::SpotCurve,
) -> Result<(f64, f64), &'static str> {
    if !signal.dollar_delta.is_finite() || !signal.rho.is_finite() {
        return Err("non_finite_greeks");
    }
    let target_fut = if cfg.target_delta_ratio == 0.0 {
        0.0
    } else {
        cfg.target_delta_ratio * signal.dollar_delta
    };
    let target_swap = if cfg.target_rho_ratio == 0.0 {
        0.0
    } else {
        let par_rate =
            par_swap_rate(curve, cfg.swap_tenor_months).map_err(|_| "invalid_swap_rho")?;
        let unit_rho = swap_unit_rho_continuous(par_rate, cfg.swap_tenor_months, curve);
        if !unit_rho.is_finite() || unit_rho.abs() < 1e-12 {
            return Err("invalid_swap_rho");
        }
        (cfg.target_rho_ratio * signal.rho) / unit_rho
    };
    if !target_fut.is_finite() || !target_swap.is_finite() {
        return Err("non_finite_greeks");
    }
    Ok((target_fut, target_swap))
}

impl HedgeBookState {
    pub fn empty_at_inception(
        greek_target: HedgeGreekTarget,
        market: HedgeMonthMarket<'_>,
        initial_reserve: f64,
    ) -> Self {
        Self {
            futures: EquityFuturePosition::new(0.0),
            swap: None,
            greek_target,
            last_rate_rho_mode: RateRhoMode::DiscountOnly,
            prev_rf_annual: market.rf_annual,
            prev_float_rate_annual: market.float_rate_3m_annual,
            prev_reserve: initial_reserve,
            greeks_age_months: 0,
            rebalanced_months: 0,
            skipped_rebalance_months: 0,
            max_greeks_age_months: 0,
            total_hedge_net_pnl: 0.0,
            total_transaction_costs: 0.0,
            total_roll_costs: 0.0,
            total_basis_risk_residual: 0.0,
            total_abs_basis_risk_residual: 0.0,
            attribution_months: 0,
            fallback_reasons: BTreeMap::new(),
        }
    }

    fn record_fallback(&mut self, reason: &'static str) {
        self.skipped_rebalance_months += 1;
        *self.fallback_reasons.entry(reason.to_string()).or_insert(0) += 1;
    }

    /// Execute target rebalance against `curve`, returning `(tc_fut, tc_swap, rc_swap, unwound_mtm)`.
    fn apply_rebalance(
        &mut self,
        cfg: &DynamicHedgeConfig,
        curve: &crate::interest::SpotCurve,
        target_fut: f64,
        target_swap: f64,
        charge_tc: bool,
    ) -> (f64, f64, f64, f64) {
        let fut_bps = if charge_tc {
            cfg.futures_transaction_cost_bps
        } else {
            0.0
        };
        let swap_bps = if charge_tc {
            cfg.swap_transaction_cost_bps
        } else {
            0.0
        };
        let tc_fut = self.futures.rebalance(target_fut, fut_bps);
        let (mut tc_swap, mut rc_swap, mut unwound_mtm) = (0.0, 0.0, 0.0);
        if let Some(ref mut swap) = self.swap {
            if target_swap == 0.0 {
                unwound_mtm = swap.last_mtm;
                tc_swap = swap.notional.abs() * swap_bps * 1e-4;
                self.swap = None;
            } else {
                let reb = swap
                    .unwind_and_restrike(target_swap, curve, swap_bps, cfg.swap_roll_cost_bps)
                    .expect("validated par_swap_rate");
                unwound_mtm = reb.unwound_mtm_cash;
                tc_swap = reb.transaction_cost;
                rc_swap = reb.roll_cost;
            }
        } else if target_swap != 0.0 {
            let swap =
                RateSwapHedgePosition::open_at_par(target_swap, cfg.swap_tenor_months, curve)
                    .expect("validated par_swap_rate");
            tc_swap = target_swap.abs() * swap_bps * 1e-4;
            self.swap = Some(swap);
        }
        (tc_fut, tc_swap, rc_swap, unwound_mtm)
    }

    /// Establish initial dynamic hedge positions at month 0 (`REQ-302`).
    pub fn establish_inception(
        cfg: &DynamicHedgeConfig,
        greek_target: HedgeGreekTarget,
        market: HedgeMonthMarket<'_>,
        signal: Option<HedgeGreekSignal>,
        initial_reserve: f64,
    ) -> (Self, HedgeFinishOutcome) {
        let mut book = Self::empty_at_inception(greek_target, market, initial_reserve);
        let outcome = book.finish_inner(
            cfg,
            market,
            HedgeStepOutcome::default(),
            signal,
            initial_reserve,
            0.0,
            true,
            cfg.include_inception_cost,
            false,
        );
        (book, outcome)
    }

    #[inline]
    pub fn open_swap_mtm(&self) -> f64 {
        self.swap.map_or(0.0, |s| s.last_mtm)
    }

    /// Phase 3/4 settlement (`t - 1 -> t`) against realized market moves (`REQ-302`).
    pub fn settle_month(
        &mut self,
        cfg: &DynamicHedgeConfig,
        market: HedgeMonthMarket<'_>,
    ) -> HedgeStepOutcome {
        let mut missing_equity_return = false;
        let fut = if self.futures.notional != 0.0 {
            if let Some(r_eq) = market.equity_return {
                self.futures.settle_month(
                    market.month,
                    r_eq,
                    self.prev_rf_annual,
                    cfg.futures_roll_cost_bps,
                )
            } else {
                missing_equity_return = true;
                *self
                    .fallback_reasons
                    .entry("missing_equity_return".to_string())
                    .or_insert(0) += 1;
                EquityFutureSettlement::default()
            }
        } else {
            EquityFutureSettlement::default()
        };

        let (curve, flat_fb) = spot_curve_from_par_or_flat(market.par_curve, market.rf_annual);
        let used_flat = flat_fb && (self.swap.is_some() || cfg.target_rho_ratio > 0.0);

        let swap = if let Some(ref mut s) = self.swap {
            let res = s.step_month(self.prev_float_rate_annual, &curve);
            if res.matured {
                self.swap = None;
            }
            res
        } else {
            SwapMonthSettlement::default()
        };

        HedgeStepOutcome {
            futures_pnl: fut.variation_margin_pnl,
            futures_roll_cost: fut.roll_cost,
            swap_carry_pnl: swap.carry_pnl,
            swap_mtm_change: swap.mtm_change,
            eom_open_swap_mtm: self.open_swap_mtm(),
            phase3_cash_delta: fut.variation_margin_pnl + swap.carry_pnl - fut.roll_cost,
            used_flat_curve_fallback: used_flat,
            missing_equity_return,
        }
    }

    /// Post-Phase-5 rebalance and monthly attribution assembly (`REQ-302`, `REQ-303`).
    pub fn finish_month_and_rebalance(
        &mut self,
        cfg: &DynamicHedgeConfig,
        market: HedgeMonthMarket<'_>,
        settlement: HedgeStepOutcome,
        signal: Option<HedgeGreekSignal>,
        current_reserve: f64,
        net_guarantee_claims_paid: f64,
    ) -> HedgeFinishOutcome {
        self.finish_inner(
            cfg,
            market,
            settlement,
            signal,
            current_reserve,
            net_guarantee_claims_paid,
            cfg.rebalance_frequency.should_rebalance(market.month),
            true,
            true,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn finish_inner(
        &mut self,
        cfg: &DynamicHedgeConfig,
        market: HedgeMonthMarket<'_>,
        settlement: HedgeStepOutcome,
        signal: Option<HedgeGreekSignal>,
        current_reserve: f64,
        net_guarantee_claims_paid: f64,
        should_rebalance: bool,
        charge_tc: bool,
        count_attribution_month: bool,
    ) -> HedgeFinishOutcome {
        let (curve, flat_fb) = spot_curve_from_par_or_flat(market.par_curve, market.rf_annual);
        let used_flat =
            settlement.used_flat_curve_fallback || (flat_fb && cfg.target_rho_ratio > 0.0);

        let (mut rebalanced, mut fallback_reason) = (false, None);
        let (mut tc_fut, mut tc_swap, mut rc_swap, mut unwound_mtm) = (0.0, 0.0, 0.0, 0.0);
        let (mut observed_delta, mut observed_rho) = (0.0, 0.0);

        if should_rebalance {
            match signal {
                None => {
                    self.record_fallback("missing_greeks");
                    if count_attribution_month {
                        self.greeks_age_months += 1;
                    }
                    fallback_reason = Some("missing_greeks");
                }
                Some(sig) => {
                    self.last_rate_rho_mode = sig.rate_rho_mode;
                    observed_delta = sig.dollar_delta;
                    observed_rho = sig.rho;
                    match compute_target_notionals(cfg, sig, &curve) {
                        Err(reason) => {
                            self.record_fallback(reason);
                            if count_attribution_month {
                                self.greeks_age_months += 1;
                            }
                            fallback_reason = Some(reason);
                        }
                        Ok((tf, ts)) => {
                            (tc_fut, tc_swap, rc_swap, unwound_mtm) =
                                self.apply_rebalance(cfg, &curve, tf, ts, charge_tc);
                            rebalanced = true;
                            self.rebalanced_months += 1;
                            self.greeks_age_months = 0;
                        }
                    }
                }
            }
        } else if count_attribution_month {
            self.greeks_age_months += 1;
        }
        self.max_greeks_age_months = self.max_greeks_age_months.max(self.greeks_age_months);

        let transaction_costs = tc_fut + tc_swap;
        let roll_costs = settlement.futures_roll_cost + rc_swap;
        let hedge_gross_pnl =
            settlement.futures_pnl + settlement.swap_carry_pnl + settlement.swap_mtm_change;
        let hedge_net_pnl = hedge_gross_pnl - transaction_costs - roll_costs;
        let hedge_realized_cash_pnl =
            settlement.futures_pnl + settlement.swap_carry_pnl + unwound_mtm;
        let rebalance_cash_delta = unwound_mtm - transaction_costs - rc_swap;

        let reserve_change = current_reserve - self.prev_reserve;
        let economic_liability_change = reserve_change + net_guarantee_claims_paid;
        let basis_risk_residual = hedge_net_pnl - economic_liability_change;

        self.prev_reserve = current_reserve;
        self.prev_rf_annual = market.rf_annual;
        self.prev_float_rate_annual = market.float_rate_3m_annual;
        self.total_hedge_net_pnl += hedge_net_pnl;
        self.total_transaction_costs += transaction_costs;
        self.total_roll_costs += roll_costs;
        if count_attribution_month {
            self.total_basis_risk_residual += basis_risk_residual;
            self.total_abs_basis_risk_residual += basis_risk_residual.abs();
            self.attribution_months += 1;
        }

        let (swap_notional, swap_fixed_rate, swap_remaining_months, swap_mtm) =
            self.swap.map_or((0.0, 0.0, 0, 0.0), |s| {
                (s.notional, s.fixed_rate, s.remaining_months, s.last_mtm)
            });

        let attribution = MonthlyHedgeAttribution {
            month: market.month,
            rebalanced,
            greeks_age_months: self.greeks_age_months,
            greek_target: self.greek_target,
            rate_rho_mode: self.last_rate_rho_mode,
            equity_futures_notional: self.futures.notional,
            swap_notional,
            swap_fixed_rate,
            swap_remaining_months,
            swap_mtm,
            liability_dollar_delta: observed_delta,
            liability_rho: observed_rho,
            equity_futures_pnl: settlement.futures_pnl,
            swap_carry_pnl: settlement.swap_carry_pnl,
            swap_mtm_change: settlement.swap_mtm_change,
            hedge_gross_pnl,
            transaction_costs,
            roll_costs,
            hedge_net_pnl,
            hedge_realized_cash_pnl,
            reserve_change,
            net_guarantee_claims_paid,
            economic_liability_change,
            basis_risk_residual,
        };
        HedgeFinishOutcome {
            attribution,
            rebalance_cash_delta,
            fallback_reason,
            used_flat_curve_fallback: used_flat,
        }
    }

    pub fn summary(&self) -> BlockHedgeSummary {
        let mean_abs = if self.attribution_months > 0 {
            self.total_abs_basis_risk_residual / f64::from(self.attribution_months)
        } else {
            0.0
        };
        BlockHedgeSummary {
            rebalanced_months: self.rebalanced_months,
            skipped_rebalance_months: self.skipped_rebalance_months,
            max_greeks_age_months: self.max_greeks_age_months,
            total_hedge_net_pnl: self.total_hedge_net_pnl,
            total_transaction_costs: self.total_transaction_costs,
            total_roll_costs: self.total_roll_costs,
            total_basis_risk_residual: self.total_basis_risk_residual,
            mean_abs_basis_risk_residual: mean_abs,
            attribution_months: self.attribution_months,
            fallback_reasons: self.fallback_reasons.clone(),
        }
    }
}
