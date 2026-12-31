//! Asset model trait and MVP implementation.
//!
//! The asset model handles portfolio mechanics: earned rates, cash flow
//! processing (reinvestment/liquidation), and month-end valuation.
//! Credited rate logic is fully decoupled into [`CreditedRateStrategy`].

use crate::alm::types::{AssetPortfolio, MonthlyEconomicData};

/// Trait for asset portfolio models.
///
/// Implementations handle how cash flows are reinvested, how assets are
/// liquidated to cover shortfalls, and how portfolio value is marked to market.
pub trait AssetModel: Send + Sync {
    /// Actual earned rate for this month (annualized) from the investment portfolio.
    ///
    /// This feeds into the next month's `CreditedRateContext` as the
    /// `prior_month_earned_rate`. Policy loan income is excluded — loan
    /// interest is handled separately by the two-pool crediting mechanism.
    fn earned_rate(&self, portfolio: &AssetPortfolio, economic_data: &MonthlyEconomicData) -> f64;

    /// Process net cash flows: reinvest surplus, liquidate for shortfall.
    fn process_cash_flows(
        &self,
        portfolio: &mut AssetPortfolio,
        net_cash_flow: f64,
        economic_data: &MonthlyEconomicData,
    );

    /// Month-end mark-to-market valuation.
    fn month_end_valuation(
        &self,
        portfolio: &mut AssetPortfolio,
        economic_data: &MonthlyEconomicData,
    );

    /// Process net cash flows and return optional Phase-3 holding/cash telemetry
    /// for asset reconciliation (`#638`). Defaults to delegating to
    /// [`Self::process_cash_flows`] and returning `None`.
    fn process_cash_flows_with_telemetry(
        &self,
        portfolio: &mut AssetPortfolio,
        net_cash_flow: f64,
        economic_data: &MonthlyEconomicData,
    ) -> Option<super::asset_reconciliation::Phase3AssetTelemetry> {
        self.process_cash_flows(portfolio, net_cash_flow, economic_data);
        None
    }

    /// Month-end mark-to-market valuation returning optional Phase-4 holding
    /// market values and swap MTM for asset reconciliation (`#638`).
    fn month_end_valuation_with_telemetry(
        &self,
        portfolio: &mut AssetPortfolio,
        economic_data: &MonthlyEconomicData,
    ) -> Option<super::asset_reconciliation::Phase4ValuationTelemetry> {
        self.month_end_valuation(portfolio, economic_data);
        None
    }

    /// The portfolio's duration measures, for the gap diagnostic
    /// (`asset-effective-duration` REQ-608a).
    ///
    /// A **default** method returning `None`, so a model with no notion of
    /// duration — `SimpleAssetModel` is cash-only — needs no change and the
    /// trait stays implementable without it. That default is the whole reason
    /// this reporting seam could be added at all: threading a diagnostic
    /// collector through `effective_allocation` would have changed the trait
    /// for every implementor, which is why REQ-608 was reduced when the
    /// duration work first wanted it.
    fn duration_report(
        &self,
        _portfolio: &AssetPortfolio,
        _curve: &crate::alm::yield_curve::YieldCurve,
        _month: u32,
        _dy: f64,
    ) -> Option<AssetDurationReport> {
        None
    }

    /// Whether this asset model uses gross-liability duration targeting or
    /// multi-tenor KRD immunization (`spec/reinsurance-engine-wiring` REQ-402).
    /// Returns the conflicting config path when active, `None` otherwise.
    fn gross_liability_immunization_mode(&self) -> Option<&'static str> {
        None
    }
}

/// What an asset model can say about its own rate sensitivity
/// (`asset-effective-duration` REQ-608a).
#[derive(Debug, Clone, PartialEq)]
pub struct AssetDurationReport {
    /// Market-value-weighted Macaulay duration, in years — the measure R6
    /// compares by default.
    pub macaulay: f64,
    /// Par-shift effective duration, in years, at the same shift the liability
    /// side used.
    pub effective: f64,
    /// Per-tenor sensitivities, `(tenor_months, years)`. Empty when the model
    /// does not decompose.
    pub key_rate: Vec<(u32, f64)>,
}

// ============================================================================
// SimpleAssetModel (MVP)
// ============================================================================

/// Cash-only asset model for MVP.
///
/// - Earned rate = risk-free rate + credit spread
/// - `process_cash_flows` adds/subtracts from cash and book value
/// - `month_end_valuation` sets market value = book value (cash is always at par)
pub struct SimpleAssetModel;

impl AssetModel for SimpleAssetModel {
    fn earned_rate(&self, _portfolio: &AssetPortfolio, economic_data: &MonthlyEconomicData) -> f64 {
        economic_data.risk_free_rate + economic_data.credit_spread
    }

    fn process_cash_flows(
        &self,
        portfolio: &mut AssetPortfolio,
        net_cash_flow: f64,
        _economic_data: &MonthlyEconomicData,
    ) {
        portfolio.cash += net_cash_flow;
        portfolio.book_value += net_cash_flow;
    }

    fn month_end_valuation(
        &self,
        portfolio: &mut AssetPortfolio,
        _economic_data: &MonthlyEconomicData,
    ) {
        // Cash-only: book value = cash + policy loans; market value = cash + policy loans +
        // open dynamic hedge swap MTM (0.0 when hedging is inactive -> 0-ULP bit-identical).
        portfolio.book_value = portfolio.cash + portfolio.policy_loans;
        portfolio.market_value =
            portfolio.cash + portfolio.policy_loans + portfolio.hedge_open_swap_mtm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_econ() -> MonthlyEconomicData {
        MonthlyEconomicData {
            month: 0,
            risk_free_rate: 0.04,
            credit_spread: 0.01,
            yield_curve: None,
            factor_values: None,
            derived: Vec::new(),
            equity_return: None,
        }
    }

    #[test]
    fn simple_earned_rate() {
        let model = SimpleAssetModel;
        let portfolio = AssetPortfolio::new(1_000_000.0);
        let econ = make_econ();
        assert!((model.earned_rate(&portfolio, &econ) - 0.05).abs() < 1e-12);
    }

    #[test]
    fn simple_process_positive_cash_flow() {
        let model = SimpleAssetModel;
        let mut portfolio = AssetPortfolio::new(1_000_000.0);
        let econ = make_econ();
        model.process_cash_flows(&mut portfolio, 50_000.0, &econ);
        assert!((portfolio.cash - 1_050_000.0).abs() < 1e-6);
        assert!((portfolio.book_value - 1_050_000.0).abs() < 1e-6);
    }

    #[test]
    fn simple_process_negative_cash_flow() {
        let model = SimpleAssetModel;
        let mut portfolio = AssetPortfolio::new(1_000_000.0);
        let econ = make_econ();
        model.process_cash_flows(&mut portfolio, -200_000.0, &econ);
        assert!((portfolio.cash - 800_000.0).abs() < 1e-6);
        assert!((portfolio.book_value - 800_000.0).abs() < 1e-6);
    }

    #[test]
    fn simple_month_end_valuation() {
        let model = SimpleAssetModel;
        let mut portfolio = AssetPortfolio::new(1_000_000.0);
        // Simulate a cash flow that increased cash
        model.process_cash_flows(&mut portfolio, 100_000.0, &make_econ());
        model.month_end_valuation(&mut portfolio, &make_econ());
        // MV = cash (1.1M) + policy_loans (0)
        assert!((portfolio.market_value - 1_100_000.0).abs() < 1e-6);
    }

    #[test]
    fn simple_month_end_valuation_with_loans() {
        let model = SimpleAssetModel;
        let mut portfolio = AssetPortfolio::new(1_000_000.0);
        portfolio.policy_loans = 200_000.0;
        model.month_end_valuation(&mut portfolio, &make_econ());
        // BV & MV = cash (1M) + policy_loans (200K)
        assert!((portfolio.book_value - 1_200_000.0).abs() < 1e-6);
        assert!((portfolio.market_value - 1_200_000.0).abs() < 1e-6);
    }
}
