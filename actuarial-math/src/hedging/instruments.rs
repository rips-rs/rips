//! No-arbitrage dynamic hedge instrument primitives (`spec/va-dynamic-hedging`
//! REQ-101..REQ-105).

use serde::{Deserialize, Serialize};

use crate::interest::{SpotCurve, bootstrap_par_to_spot};

/// Monthly risk-free financing rate matching `scenario_runner.rs` and `va_inner_loop.rs`.
#[inline]
pub fn monthly_financing_rate(annual_rf: f64) -> f64 {
    crate::common::det_math::compound_monthly_rate(annual_rf.max(-0.99))
}

/// Unfunded equity index futures position (`> 0` long, `< 0` short).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct EquityFuturePosition {
    pub notional: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EquityFutureSettlement {
    pub variation_margin_pnl: f64,
    pub roll_cost: f64,
}

impl EquityFuturePosition {
    #[inline]
    pub const fn new(notional: f64) -> Self {
        Self { notional }
    }

    /// Settle one month (`t - 1 -> t`) of excess-return variation margin and IMM roll cost.
    pub fn settle_month(
        &self,
        month: u32,
        equity_return: f64,
        start_of_month_rf_annual: f64,
        roll_cost_bps: f64,
    ) -> EquityFutureSettlement {
        if self.notional == 0.0 {
            return EquityFutureSettlement::default();
        }
        let rf_m = monthly_financing_rate(start_of_month_rf_annual);
        let variation_margin_pnl = self.notional * (equity_return - rf_m);
        let roll_cost = if month > 0 && month.is_multiple_of(3) && roll_cost_bps > 0.0 {
            self.notional.abs() * roll_cost_bps * 1e-4
        } else {
            0.0
        };
        EquityFutureSettlement {
            variation_margin_pnl,
            roll_cost,
        }
    }

    pub fn rebalance(&mut self, target_notional: f64, tc_bps: f64) -> f64 {
        let turnover = (target_notional - self.notional).abs();
        self.notional = target_notional;
        turnover * tc_bps * 1e-4
    }
}

/// Bootstrap `SpotCurve` from semiannual par nodes, or fall back to flat
/// continuous compounding `DF(m) = exp(-flat_rf_annual * m / 12)`.
pub fn spot_curve_from_par_or_flat(
    par_tenors: Option<&[(u32, f64)]>,
    flat_rf_annual: f64,
) -> (SpotCurve, bool) {
    if let Some(nodes) = par_tenors
        && !nodes.is_empty()
    {
        return (bootstrap_par_to_spot(nodes, 2), false);
    }
    let annual_eff = crate::common::det_math::expm1(flat_rf_annual.clamp(-0.5, 1.0));
    (SpotCurve::new(vec![(12, annual_eff)]), true)
}

/// Monthly swap annuity factor `A(T) = sum_{j=1..=T} (1/12) * DF(j)`.
pub fn swap_annuity(curve: &SpotCurve, remaining_months: u32) -> f64 {
    if remaining_months == 0 {
        return 0.0;
    }
    (1..=remaining_months)
        .map(|j| curve.discount_factor(j))
        .sum::<f64>()
        / 12.0
}

/// Par swap fixed rate `S_par(T) = (1 - DF(T)) / A(T)` (exact 0 Day-0 MTM, `REQ-103`).
pub fn par_swap_rate(curve: &SpotCurve, tenor_months: u32) -> Result<f64, String> {
    if tenor_months == 0 {
        return Err("par_swap_rate requires tenor_months > 0".to_string());
    }
    let annuity = swap_annuity(curve, tenor_months);
    if !annuity.is_finite() || annuity <= 0.0 {
        return Err(format!(
            "invalid swap annuity {annuity} at tenor {tenor_months}m"
        ));
    }
    let rate = (1.0 - curve.discount_factor(tenor_months)) / annuity;
    if !rate.is_finite() {
        return Err(format!("non-finite par swap rate at tenor {tenor_months}m"));
    }
    Ok(rate)
}

/// Mark-to-market value of a swap (`> 0` Receive-Fixed, `< 0` Pay-Fixed, `REQ-103`).
pub fn swap_mtm_rf(
    notional: f64,
    fixed_rate: f64,
    remaining_months: u32,
    curve: &SpotCurve,
) -> f64 {
    if notional == 0.0 || remaining_months == 0 {
        return 0.0;
    }
    notional
        * (fixed_rate * swap_annuity(curve, remaining_months)
            + curve.discount_factor(remaining_months)
            - 1.0)
}

/// Exact analytical parallel rate sensitivity `d(MTM_RF(1)) / dr` under continuous
/// parallel zero-rate shift `DF(j) -> DF(j) * exp(-dr * j / 12)` (`REQ-104`,
/// matching `va_greeks.rs:2002`).
pub fn swap_unit_rho_continuous(fixed_rate: f64, remaining_months: u32, curve: &SpotCurve) -> f64 {
    if remaining_months == 0 {
        return 0.0;
    }
    let weighted: f64 = (1..=remaining_months)
        .map(|j| (j as f64 / 12.0) * curve.discount_factor(j))
        .sum();
    let t_mat = remaining_months as f64 / 12.0;
    -(fixed_rate * (weighted / 12.0) + t_mat * curve.discount_factor(remaining_months))
}

/// Rolling constant-maturity par interest-rate swap hedge (`> 0` Receive-Fixed).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RateSwapHedgePosition {
    pub notional: f64,
    pub fixed_rate: f64,
    pub remaining_months: u32,
    pub benchmark_tenor_months: u32,
    pub last_mtm: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SwapMonthSettlement {
    pub carry_pnl: f64,
    pub mtm_change: f64,
    pub eom_mtm: f64,
    pub matured: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SwapRebalanceResult {
    pub unwound_mtm_cash: f64,
    pub transaction_cost: f64,
    pub roll_cost: f64,
    pub new_fixed_rate: f64,
}

impl RateSwapHedgePosition {
    pub fn open_at_par(
        notional: f64,
        benchmark_tenor_months: u32,
        curve: &SpotCurve,
    ) -> Result<Self, String> {
        let fixed_rate = par_swap_rate(curve, benchmark_tenor_months)?;
        Ok(Self {
            notional,
            fixed_rate,
            remaining_months: benchmark_tenor_months,
            benchmark_tenor_months,
            last_mtm: 0.0,
        })
    }

    pub fn step_month(
        &mut self,
        start_of_month_float_rate: f64,
        eom_curve: &SpotCurve,
    ) -> SwapMonthSettlement {
        if self.notional == 0.0 || self.remaining_months == 0 {
            let prev = self.last_mtm;
            self.last_mtm = 0.0;
            return SwapMonthSettlement {
                carry_pnl: 0.0,
                mtm_change: -prev,
                eom_mtm: 0.0,
                matured: self.remaining_months == 0,
            };
        }
        let carry_pnl = self.notional * (self.fixed_rate - start_of_month_float_rate) / 12.0;
        self.remaining_months = self.remaining_months.saturating_sub(1);
        let eom_mtm = if self.remaining_months == 0 {
            0.0
        } else {
            swap_mtm_rf(
                self.notional,
                self.fixed_rate,
                self.remaining_months,
                eom_curve,
            )
        };
        let mtm_change = eom_mtm - self.last_mtm;
        self.last_mtm = eom_mtm;
        SwapMonthSettlement {
            carry_pnl,
            mtm_change,
            eom_mtm,
            matured: self.remaining_months == 0,
        }
    }

    pub fn unwind_and_restrike(
        &mut self,
        target_notional: f64,
        eom_curve: &SpotCurve,
        tc_bps: f64,
        roll_cost_bps: f64,
    ) -> Result<SwapRebalanceResult, String> {
        let old = self.notional;
        let unwound_mtm_cash = self.last_mtm;
        let transaction_cost = (target_notional - old).abs() * tc_bps * 1e-4;
        let rolled = if old * target_notional > 0.0 {
            old.abs().min(target_notional.abs())
        } else {
            0.0
        };
        let roll_cost = rolled * roll_cost_bps * 1e-4;
        let new_fixed_rate = par_swap_rate(eom_curve, self.benchmark_tenor_months)?;
        self.notional = target_notional;
        self.fixed_rate = new_fixed_rate;
        self.remaining_months = self.benchmark_tenor_months;
        self.last_mtm = 0.0;
        Ok(SwapRebalanceResult {
            unwound_mtm_cash,
            transaction_cost,
            roll_cost,
            new_fixed_rate,
        })
    }
}
