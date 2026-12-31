//! Interest rate swap modeling for ALM.
//!
//! Provides `IrsHolding` representing a vanilla interest rate swap with
//! fixed and floating legs. Monthly net settlements flow through the
//! asset portfolio, and mark-to-market valuation uses the scenario's
//! yield curve.
//!
//! # Conventions
//!
//! - **Pay-fixed / receive-floating**: insurer pays a fixed rate, receives
//!   a floating rate indexed to the yield curve. Positive net settlement
//!   when floating > fixed (rates have risen). Used to hedge duration.
//! - **Receive-fixed / pay-floating**: opposite direction. Positive net
//!   settlement when fixed > floating (rates have fallen). Used to
//!   synthetically extend asset duration.
//!
//! The floating rate resets at the configured tenor (e.g., 3-month or
//! 6-month) from the scenario yield curve. Between resets, the last
//! observed rate is used.

use serde::{Deserialize, Serialize};

use super::yield_curve::YieldCurve;

// ── Swap Types ──────────────────────────────────────────────────

/// Direction of the swap from the insurer's perspective.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SwapDirection {
    /// Insurer pays fixed, receives floating.
    /// Profits when rates rise above the fixed rate.
    PayFixed,
    /// Insurer receives fixed, pays floating.
    /// Profits when rates fall below the fixed rate.
    ReceiveFixed,
}

/// Floating rate index configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FloatingRateIndex {
    /// Tenor of the floating rate in months (e.g., 3 for 3M SOFR, 6 for 6M).
    pub tenor_months: u32,
    /// Spread over the index rate (e.g., 0.001 = 10bps over SOFR).
    pub spread: f64,
    /// Reset frequency in months (e.g., 3 for quarterly, 6 for semiannual).
    pub reset_frequency_months: u32,
}

impl Default for FloatingRateIndex {
    /// Default: 3-month tenor, no spread, quarterly reset.
    fn default() -> Self {
        Self {
            tenor_months: 3,
            spread: 0.0,
            reset_frequency_months: 3,
        }
    }
}

/// An interest rate swap holding.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrsHolding {
    /// Stable identifier for this swap. Matches the source CSV's
    /// `cusip`/trade id (or user-assigned id). Required when the
    /// swap is flagged for the calculation trace.
    #[serde(default)]
    pub holding_id: String,
    /// Notional amount (does not exchange, drives payment calculation).
    pub notional: f64,
    /// Fixed rate (annualized).
    pub fixed_rate: f64,
    /// Swap direction from the insurer's perspective.
    pub direction: SwapDirection,
    /// Floating rate index configuration.
    pub floating_index: FloatingRateIndex,
    /// Remaining months to maturity.
    pub remaining_months: u32,
    /// Age of the swap in months.
    pub age_months: u32,
    /// Current floating rate (from last reset).
    pub current_floating_rate: f64,
    /// Month of last floating rate reset (0-based projection month).
    pub last_reset_month: u32,
    /// Description / counterparty for identification.
    pub description: String,
}

/// Monthly settlement output from a swap.
#[derive(Debug, Clone)]
pub struct SwapMonthlySettlement {
    /// Fixed leg payment for this month (annualized rate / 12 × notional).
    pub fixed_payment: f64,
    /// Floating leg payment for this month.
    pub floating_payment: f64,
    /// Net settlement: positive = cash inflow to insurer.
    pub net_settlement: f64,
    /// Whether the floating rate reset this month.
    pub rate_reset: bool,
    /// Current floating rate after any reset.
    pub floating_rate: f64,
    /// Remaining months after this settlement.
    pub remaining_months: u32,
}

impl IrsHolding {
    /// Create a new swap.
    pub fn new(
        notional: f64,
        fixed_rate: f64,
        direction: SwapDirection,
        remaining_months: u32,
        description: &str,
    ) -> Self {
        Self {
            holding_id: String::new(),
            notional,
            fixed_rate,
            direction,
            floating_index: FloatingRateIndex::default(),
            remaining_months,
            age_months: 0,
            current_floating_rate: 0.0,
            last_reset_month: 0,
            description: description.to_string(),
        }
    }

    /// Set the stable holding identifier (builder-style).
    pub fn with_holding_id(mut self, id: impl Into<String>) -> Self {
        self.holding_id = id.into();
        self
    }

    /// Set custom floating rate index.
    pub fn with_floating_index(mut self, index: FloatingRateIndex) -> Self {
        self.floating_index = index;
        self
    }

    /// Set initial floating rate (from last reset before projection start).
    pub fn with_initial_floating_rate(mut self, rate: f64) -> Self {
        self.current_floating_rate = rate;
        self
    }

    /// Process one month: reset floating rate if due, compute net settlement.
    ///
    /// `curve` provides the floating rate via yield curve lookup. Pass `None`
    /// to use the last observed floating rate without resetting.
    pub fn step_month(
        &mut self,
        projection_month: u32,
        curve: Option<&YieldCurve>,
    ) -> SwapMonthlySettlement {
        if self.remaining_months == 0 {
            return SwapMonthlySettlement {
                fixed_payment: 0.0,
                floating_payment: 0.0,
                net_settlement: 0.0,
                rate_reset: false,
                floating_rate: self.current_floating_rate,
                remaining_months: 0,
            };
        }

        // Check for floating rate reset
        let rate_reset = self.should_reset(projection_month);
        if rate_reset {
            if let Some(c) = curve {
                self.current_floating_rate =
                    c.rate_at(self.floating_index.tenor_months) + self.floating_index.spread;
            }
            self.last_reset_month = projection_month;
        } else if self.age_months == 0 && self.current_floating_rate == 0.0 {
            // First month with no initial rate — use curve if available
            if let Some(c) = curve {
                self.current_floating_rate =
                    c.rate_at(self.floating_index.tenor_months) + self.floating_index.spread;
                self.last_reset_month = projection_month;
            }
        }

        // Monthly payments = annual rate / 12 × notional
        let fixed_payment = self.notional * self.fixed_rate / 12.0;
        let floating_payment = self.notional * self.current_floating_rate / 12.0;

        // Net settlement depends on direction
        let net_settlement = match self.direction {
            SwapDirection::PayFixed => floating_payment - fixed_payment,
            SwapDirection::ReceiveFixed => fixed_payment - floating_payment,
        };

        // Advance state
        self.remaining_months = self.remaining_months.saturating_sub(1);
        self.age_months += 1;

        SwapMonthlySettlement {
            fixed_payment,
            floating_payment,
            net_settlement,
            rate_reset,
            floating_rate: self.current_floating_rate,
            remaining_months: self.remaining_months,
        }
    }

    /// Whether the floating rate should reset this month.
    fn should_reset(&self, projection_month: u32) -> bool {
        let freq = self.floating_index.reset_frequency_months;
        if freq == 0 {
            return false;
        }
        // Reset at the start, then every `freq` months
        if self.age_months == 0 {
            return true;
        }
        let months_since_reset = projection_month.saturating_sub(self.last_reset_month);
        months_since_reset >= freq
    }

    /// Mark-to-market value of the swap.
    ///
    /// PV of remaining net settlements discounted at the current yield curve.
    /// Positive = asset (swap is in-the-money), negative = liability.
    pub fn mark_to_market(&self, curve: &YieldCurve) -> f64 {
        if self.remaining_months == 0 {
            return 0.0;
        }

        // Avoid cloning `IrsHolding` (two `String`s) and hoist the static
        // floating-index reset rate once outside the month loop.
        let reset_rate =
            curve.rate_at(self.floating_index.tenor_months) + self.floating_index.spread;
        let freq = self.floating_index.reset_frequency_months;
        let fixed_payment = self.notional * self.fixed_rate / 12.0;

        let mut current_floating_rate = self.current_floating_rate;
        let mut last_reset_month = self.last_reset_month;
        let mut pv = 0.0;

        for month_offset in 1..=self.remaining_months {
            let age_months = self.age_months + month_offset - 1;
            let should_reset = freq != 0
                && (age_months == 0 || month_offset.saturating_sub(last_reset_month) >= freq);
            if should_reset || (age_months == 0 && current_floating_rate == 0.0) {
                current_floating_rate = reset_rate;
                last_reset_month = month_offset;
            }
            let floating_payment = self.notional * current_floating_rate / 12.0;
            let net_settlement = match self.direction {
                SwapDirection::PayFixed => floating_payment - fixed_payment,
                SwapDirection::ReceiveFixed => fixed_payment - floating_payment,
            };
            let discount_rate = curve.rate_at(month_offset);
            let monthly_df = actuarial_math::common::det_math::pow(
                1.0 + discount_rate,
                -(month_offset as f64) / 12.0,
            );
            pv += net_settlement * monthly_df;
        }

        pv
    }

    /// Monthly interest income/expense (net settlement) at current rates.
    /// Used for earned rate calculation.
    pub fn monthly_net_income(&self) -> f64 {
        let fixed = self.notional * self.fixed_rate / 12.0;
        let floating = self.notional * self.current_floating_rate / 12.0;
        match self.direction {
            SwapDirection::PayFixed => floating - fixed,
            SwapDirection::ReceiveFixed => fixed - floating,
        }
    }

    /// DV01: approximate dollar value of a 1bp parallel shift in rates.
    /// Computed as the difference in MTM between current curve and +1bp curve.
    pub fn dv01(&self, curve: &YieldCurve) -> f64 {
        let mtm_base = self.mark_to_market(curve);
        // Shift the curve up 1bp
        let shifted_tenors: Vec<(u32, f64)> = (1..=360)
            .step_by(12)
            .map(|t| (t, curve.rate_at(t) + 0.0001))
            .collect();
        let shifted_curve = YieldCurve::new(shifted_tenors);
        let mtm_shifted = self.mark_to_market(&shifted_curve);
        mtm_shifted - mtm_base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_curve(rate: f64) -> YieldCurve {
        YieldCurve::new(vec![
            (3, rate),
            (12, rate),
            (60, rate),
            (120, rate),
            (360, rate),
        ])
    }

    #[test]
    fn test_pay_fixed_profits_when_rates_rise() {
        let mut swap = IrsHolding::new(
            100_000_000.0,
            0.03, // pay 3% fixed
            SwapDirection::PayFixed,
            60,
            "Pay-fixed 5yr",
        );

        // Floating at 4% → insurer receives 4%, pays 3% → positive settlement
        let curve = flat_curve(0.04);
        let s = swap.step_month(0, Some(&curve));

        let expected_net = 100_000_000.0 * (0.04 - 0.03) / 12.0;
        assert!(
            (s.net_settlement - expected_net).abs() < 1.0,
            "Net should be ~{expected_net:.0}, got {:.0}",
            s.net_settlement
        );
        assert!(s.net_settlement > 0.0, "Pay-fixed profits when rates rise");
    }

    #[test]
    fn test_pay_fixed_loses_when_rates_fall() {
        let mut swap = IrsHolding::new(
            100_000_000.0,
            0.03,
            SwapDirection::PayFixed,
            60,
            "Pay-fixed 5yr",
        );

        let curve = flat_curve(0.02); // floating 2% < fixed 3%
        let s = swap.step_month(0, Some(&curve));

        assert!(
            s.net_settlement < 0.0,
            "Pay-fixed loses when rates fall: {}",
            s.net_settlement
        );
    }

    #[test]
    fn test_receive_fixed_profits_when_rates_fall() {
        let mut swap = IrsHolding::new(
            100_000_000.0,
            0.04,
            SwapDirection::ReceiveFixed,
            60,
            "Receive-fixed 5yr",
        );

        let curve = flat_curve(0.02); // floating 2% < fixed 4%
        let s = swap.step_month(0, Some(&curve));

        let expected_net = 100_000_000.0 * (0.04 - 0.02) / 12.0;
        assert!(
            (s.net_settlement - expected_net).abs() < 1.0,
            "Net: expected {expected_net:.0}, got {:.0}",
            s.net_settlement
        );
        assert!(s.net_settlement > 0.0);
    }

    #[test]
    fn test_zero_net_when_rates_match() {
        let mut swap = IrsHolding::new(
            100_000_000.0,
            0.04,
            SwapDirection::PayFixed,
            60,
            "At-market swap",
        );

        let curve = flat_curve(0.04);
        let s = swap.step_month(0, Some(&curve));

        assert!(
            s.net_settlement.abs() < 1.0,
            "Net should be ~0 when rates match: {}",
            s.net_settlement
        );
    }

    #[test]
    fn test_floating_rate_reset() {
        let mut swap = IrsHolding::new(
            100_000_000.0,
            0.03,
            SwapDirection::PayFixed,
            60,
            "Quarterly reset",
        )
        .with_floating_index(FloatingRateIndex {
            tenor_months: 3,
            spread: 0.0,
            reset_frequency_months: 3,
        });

        // Month 0: initial reset
        let curve1 = flat_curve(0.04);
        let s0 = swap.step_month(0, Some(&curve1));
        assert!(s0.rate_reset, "Should reset on first month");
        assert!((s0.floating_rate - 0.04).abs() < 1e-10);

        // Month 1-2: no reset, rate stays
        let curve2 = flat_curve(0.05);
        let s1 = swap.step_month(1, Some(&curve2));
        assert!(!s1.rate_reset, "No reset at month 1");
        assert!(
            (s1.floating_rate - 0.04).abs() < 1e-10,
            "Rate should still be 4% until reset: {}",
            s1.floating_rate
        );

        let s2 = swap.step_month(2, Some(&curve2));
        assert!(!s2.rate_reset, "No reset at month 2");

        // Month 3: reset to new rate
        let s3 = swap.step_month(3, Some(&curve2));
        assert!(s3.rate_reset, "Should reset at month 3");
        assert!(
            (s3.floating_rate - 0.05).abs() < 1e-10,
            "Rate should update to 5%: {}",
            s3.floating_rate
        );
    }

    #[test]
    fn test_floating_spread() {
        let mut swap = IrsHolding::new(
            100_000_000.0,
            0.03,
            SwapDirection::PayFixed,
            60,
            "With spread",
        )
        .with_floating_index(FloatingRateIndex {
            tenor_months: 3,
            spread: 0.005, // 50bps over index
            reset_frequency_months: 3,
        });

        let curve = flat_curve(0.03);
        let s = swap.step_month(0, Some(&curve));

        // Floating = 3% + 50bps = 3.5%
        assert!(
            (s.floating_rate - 0.035).abs() < 1e-10,
            "Floating should include spread: {}",
            s.floating_rate
        );
    }

    #[test]
    fn test_swap_maturity() {
        let mut swap = IrsHolding::new(
            100_000_000.0,
            0.03,
            SwapDirection::PayFixed,
            2,
            "2-month swap",
        );

        let curve = flat_curve(0.04);
        let s1 = swap.step_month(0, Some(&curve));
        assert_eq!(s1.remaining_months, 1);

        let s2 = swap.step_month(1, Some(&curve));
        assert_eq!(s2.remaining_months, 0);
        assert!(
            s2.net_settlement.abs() > 0.0,
            "Should still settle on last month"
        );

        // After maturity
        let s3 = swap.step_month(2, Some(&curve));
        assert_eq!(s3.remaining_months, 0);
        assert!(
            s3.net_settlement.abs() < 1e-10,
            "No settlement after maturity"
        );
    }

    #[test]
    fn test_mark_to_market_pay_fixed() {
        let swap = IrsHolding::new(
            100_000_000.0,
            0.03,
            SwapDirection::PayFixed,
            60,
            "Pay-fixed 5yr",
        )
        .with_initial_floating_rate(0.04);

        // When rates are above fixed, pay-fixed swap is an asset
        let high_curve = flat_curve(0.05);
        let mtm_high = swap.mark_to_market(&high_curve);
        assert!(
            mtm_high > 0.0,
            "Pay-fixed should be in-the-money when rates high: {mtm_high:.0}"
        );

        // When rates are below fixed, pay-fixed swap is a liability
        let low_curve = flat_curve(0.02);
        let mtm_low = swap.mark_to_market(&low_curve);
        assert!(
            mtm_low < 0.0,
            "Pay-fixed should be out-of-the-money when rates low: {mtm_low:.0}"
        );
    }

    #[test]
    fn test_mark_to_market_at_market_near_zero() {
        let swap = IrsHolding::new(
            100_000_000.0,
            0.04,
            SwapDirection::PayFixed,
            60,
            "At-market",
        )
        .with_initial_floating_rate(0.04);

        let curve = flat_curve(0.04);
        let mtm = swap.mark_to_market(&curve);

        // At-market swap MTM should be near zero
        assert!(
            mtm.abs() < 500_000.0,
            "At-market MTM should be near zero: {mtm:.0}"
        );
    }

    #[test]
    fn test_dv01() {
        let swap = IrsHolding::new(
            100_000_000.0,
            0.04,
            SwapDirection::PayFixed,
            120, // 10-year
            "DV01 test",
        )
        .with_initial_floating_rate(0.04);

        let curve = flat_curve(0.04);
        let dv01 = swap.dv01(&curve);

        // Pay-fixed swap: rates up → receive more floating → positive DV01
        assert!(dv01 > 0.0, "Pay-fixed should have positive DV01: {dv01:.0}");

        // For $100M 10yr, DV01 should be in the $50K-$100K range
        assert!(
            dv01 > 10_000.0 && dv01 < 200_000.0,
            "DV01 magnitude should be reasonable for $100M 10yr: {dv01:.0}"
        );
    }

    #[test]
    fn test_monthly_net_income() {
        let swap = IrsHolding::new(
            100_000_000.0,
            0.03,
            SwapDirection::PayFixed,
            60,
            "Income test",
        )
        .with_initial_floating_rate(0.045);

        // Net = (4.5% - 3%) / 12 × $100M = $125,000/month
        let income = swap.monthly_net_income();
        let expected = 100_000_000.0 * (0.045 - 0.03) / 12.0;
        assert!(
            (income - expected).abs() < 1.0,
            "Monthly income: expected {expected:.0}, got {income:.0}"
        );
    }
}
