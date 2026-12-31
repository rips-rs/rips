//! Dynamic Variable Annuity hedging primitives (`spec/va-dynamic-hedging`, #450).
//!
//! Pure instrument valuation, rebalancing, attribution, and outer-loop economic
//! hedge-effectiveness aggregation (`HedgeEffectivenessReport`).

pub mod engine;
pub mod instruments;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::gpu::{DeltaSeedMode, RateRhoMode, VaGreeksConfig, VaSensitivity};
use crate::scenario::AssetClass;

pub use engine::{
    HedgeBookState, HedgeFinishOutcome, HedgeGreekSignal, HedgeMonthMarket, HedgeStepOutcome,
};
pub use instruments::{
    EquityFuturePosition, EquityFutureSettlement, RateSwapHedgePosition, SwapMonthSettlement,
    SwapRebalanceResult, monthly_financing_rate, par_swap_rate, spot_curve_from_par_or_flat,
    swap_annuity, swap_mtm_rf, swap_unit_rho_continuous,
};

/// VA Greek statistic (`mean`, `cte70`, or `cte95`) driving hedge sizing (D2).
/// Intentionally carries no `Default`: callers must specify explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HedgeGreekTarget {
    Mean,
    Cte70,
    Cte95,
}

/// Which Delta sensitivity on `VaBlockGreeks` sizes equity futures (`REQ-202`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum HedgeDeltaSource {
    /// Primary `VaBlockGreeks.delta_*`; requires `va_greeks.delta_mode = equity_only`.
    #[default]
    PrimaryEquityOnly,
    /// Per-class `VaSensitivity::AssetClassDelta(AssetClass::Equity)`.
    AssetClassEquity,
}

/// Calendar rebalancing schedule for v1 (`D5`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RebalanceFrequency {
    #[default]
    Monthly,
    Quarterly,
}

impl RebalanceFrequency {
    #[inline]
    pub const fn should_rebalance(self, month: u32) -> bool {
        match self {
            Self::Monthly => true,
            Self::Quarterly => month.is_multiple_of(3),
        }
    }
}

/// Opt-in configuration for outer-loop dynamic VA hedging (`REQ-201`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DynamicHedgeConfig {
    pub enabled: bool,
    /// Required when `enabled == true` (D2 — no silent default).
    pub greek_target: Option<HedgeGreekTarget>,
    /// Required reporting-layer error factor `E` in `[0.0, 1.0]` (D1 — no default).
    #[serde(alias = "hedge_effectiveness_e")]
    pub error_factor_e: Option<f64>,
    pub target_basis: String,
    pub target_delta_ratio: f64,
    pub target_rho_ratio: f64,
    pub delta_source: HedgeDeltaSource,
    pub rebalance_frequency: RebalanceFrequency,
    pub swap_tenor_months: u32,
    pub futures_transaction_cost_bps: f64,
    pub futures_roll_cost_bps: f64,
    pub swap_transaction_cost_bps: f64,
    pub swap_roll_cost_bps: f64,
    pub include_inception_cost: bool,
}

impl Default for DynamicHedgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            greek_target: None,
            error_factor_e: None,
            target_basis: "ag43_cte70".to_string(),
            target_delta_ratio: 1.0,
            target_rho_ratio: 1.0,
            delta_source: HedgeDeltaSource::default(),
            rebalance_frequency: RebalanceFrequency::default(),
            swap_tenor_months: 120,
            futures_transaction_cost_bps: 1.0,
            futures_roll_cost_bps: 0.5,
            swap_transaction_cost_bps: 2.0,
            swap_roll_cost_bps: 0.0,
            include_inception_cost: true,
        }
    }
}

/// Validated non-optional parameters extracted from an enabled [`DynamicHedgeConfig`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValidatedHedgeParams {
    pub greek_target: HedgeGreekTarget,
    pub error_factor_e: f64,
}

impl DynamicHedgeConfig {
    /// Validate standalone `DynamicHedgeConfig` invariants (`REQ-201`).
    pub fn validate(&self) -> Result<ValidatedHedgeParams, String> {
        if !self.enabled {
            return Err("dynamic_hedging is disabled".to_string());
        }
        let greek_target = self.greek_target.ok_or_else(|| {
            "dynamic_hedging.greek_target is required when enabled (choose 'mean', 'cte70', or 'cte95')"
                .to_string()
        })?;
        let error_factor_e = self.error_factor_e.ok_or_else(|| {
            "dynamic_hedging.error_factor_e is required when enabled (finite value in [0.0, 1.0])"
                .to_string()
        })?;
        if self.target_basis.trim().is_empty() {
            return Err("dynamic_hedging.target_basis must be non-empty".to_string());
        }
        for (name, val) in [
            ("error_factor_e", error_factor_e),
            ("target_delta_ratio", self.target_delta_ratio),
            ("target_rho_ratio", self.target_rho_ratio),
        ] {
            if !val.is_finite() || !(0.0..=1.0).contains(&val) {
                return Err(format!(
                    "dynamic_hedging.{name} must be finite and in [0.0, 1.0], got {val}"
                ));
            }
        }
        if !(12..=600).contains(&self.swap_tenor_months) {
            return Err(format!(
                "dynamic_hedging.swap_tenor_months must be in 12..=600, got {}",
                self.swap_tenor_months
            ));
        }
        for (name, bps) in [
            (
                "futures_transaction_cost_bps",
                self.futures_transaction_cost_bps,
            ),
            ("futures_roll_cost_bps", self.futures_roll_cost_bps),
            ("swap_transaction_cost_bps", self.swap_transaction_cost_bps),
            ("swap_roll_cost_bps", self.swap_roll_cost_bps),
        ] {
            if !bps.is_finite() || bps < 0.0 {
                return Err(format!(
                    "dynamic_hedging.{name} must be finite and >= 0.0, got {bps}"
                ));
            }
        }
        Ok(ValidatedHedgeParams {
            greek_target,
            error_factor_e,
        })
    }

    /// Validate `DynamicHedgeConfig` together with `va_greeks` (`REQ-202`).
    pub fn validate_with_va_greeks(
        &self,
        va_greeks: Option<&VaGreeksConfig>,
    ) -> Result<ValidatedHedgeParams, String> {
        let params = self.validate()?;
        let vg = va_greeks.filter(|c| c.enabled).ok_or_else(|| {
            "dynamic_hedging.enabled = true requires va_greeks.enabled = true".to_string()
        })?;
        let delta_mode = vg.validate()?;
        if self.target_delta_ratio > 0.0 {
            match self.delta_source {
                HedgeDeltaSource::PrimaryEquityOnly
                    if delta_mode != Some(DeltaSeedMode::EquityOnly) =>
                {
                    return Err(
                        "dynamic_hedging with target_delta_ratio > 0 and primary_equity_only \
                         requires va_greeks.delta_mode = 'equity_only'"
                            .to_string(),
                    );
                }
                HedgeDeltaSource::AssetClassEquity
                    if !vg
                        .extra_sensitivities
                        .contains(&VaSensitivity::AssetClassDelta(AssetClass::Equity)) =>
                {
                    return Err(
                        "dynamic_hedging with delta_source = 'asset_class_equity' requires \
                         'asset_class_delta:equity' in va_greeks.extra_sensitivities"
                            .to_string(),
                    );
                }
                _ => {}
            }
        }
        Ok(params)
    }
}

/// Per-month dynamic hedge P&L, position telemetry, and basis-risk attribution (`REQ-303`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonthlyHedgeAttribution {
    pub month: u32,
    pub rebalanced: bool,
    pub greeks_age_months: u32,
    pub greek_target: HedgeGreekTarget,
    pub rate_rho_mode: RateRhoMode,
    pub equity_futures_notional: f64,
    pub swap_notional: f64,
    pub swap_fixed_rate: f64,
    pub swap_remaining_months: u32,
    pub swap_mtm: f64,
    pub liability_dollar_delta: f64,
    pub liability_rho: f64,
    pub equity_futures_pnl: f64,
    pub swap_carry_pnl: f64,
    pub swap_mtm_change: f64,
    pub hedge_gross_pnl: f64,
    pub transaction_costs: f64,
    pub roll_costs: f64,
    pub hedge_net_pnl: f64,
    /// Cash P&L realized to ledger `00413520` (futures VM + swap carry + unwound swap MTM).
    pub hedge_realized_cash_pnl: f64,
    pub reserve_change: f64,
    pub net_guarantee_claims_paid: f64,
    pub economic_liability_change: f64,
    /// `hedge_net_pnl - economic_liability_change` (cross-asset, gamma, and curve-twist basis).
    pub basis_risk_residual: f64,
}

/// Single-scenario end-of-run per-block dynamic hedging summary (`REQ-502`).
///
/// Multi-scenario sweeps aggregate per-scenario summaries via
/// [`aggregate_multi_scenario_hedging`] into [`MultiScenarioBlockHedgeSummary`]
/// so expected financial outcomes are separated from execution month counters
/// (`#628` PR 1C).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BlockHedgeSummary {
    pub rebalanced_months: u32,
    pub skipped_rebalance_months: u32,
    pub max_greeks_age_months: u32,
    pub total_hedge_net_pnl: f64,
    pub total_transaction_costs: f64,
    pub total_roll_costs: f64,
    pub total_basis_risk_residual: f64,
    pub mean_abs_basis_risk_residual: f64,
    pub attribution_months: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fallback_reasons: BTreeMap<String, u32>,
}

/// Scenario-weighted expected per-scenario dynamic hedging financial outcomes
/// (`#628` PR 1C).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExpectedBlockHedgeSummary {
    pub hedge_net_pnl: f64,
    pub transaction_costs: f64,
    pub roll_costs: f64,
    pub basis_risk_residual: f64,
    pub mean_abs_basis_risk_residual: f64,
}

/// Cross-scenario distribution statistics for per-block dynamic hedging P&L and
/// friction costs (`#628` PR 1C).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BlockHedgeDistributions {
    pub hedge_net_pnl: crate::common::ScenarioMetricDistribution,
    pub transaction_costs: crate::common::ScenarioMetricDistribution,
    pub roll_costs: crate::common::ScenarioMetricDistribution,
    pub basis_risk_residual: crate::common::ScenarioMetricDistribution,
}

/// Operational execution counters for dynamic hedging across an outer scenario
/// sweep (`#628` PR 1C).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HedgeExecutionTotals {
    pub scenarios_executed: usize,
    pub scenarios_with_block: usize,
    pub rebalanced_months: u64,
    pub skipped_rebalance_months: u64,
    pub attribution_months: u64,
    pub max_greeks_age_months: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fallback_reasons: BTreeMap<String, u64>,
}

/// Disambiguated multi-scenario per-block dynamic hedging summary (`#628` PR 1C).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultiScenarioBlockHedgeSummary {
    pub scenario_weighting: crate::common::ScenarioWeightingSummary,
    pub expected: ExpectedBlockHedgeSummary,
    pub distribution: BlockHedgeDistributions,
    pub execution_totals: HedgeExecutionTotals,
}

/// Aggregate per-scenario [`BlockHedgeSummary`] maps across an outer scenario
/// sweep of `num_scenarios` scenarios (`#628` PR 1C).
pub fn aggregate_multi_scenario_hedging<'a, I>(
    num_scenarios: usize,
    per_scenario_maps: I,
) -> BTreeMap<String, MultiScenarioBlockHedgeSummary>
where
    I: IntoIterator<Item = &'a BTreeMap<String, BlockHedgeSummary>>,
{
    use crate::common::manifest::equal_weight_mean;
    use crate::common::{ScenarioMetricDistribution, ScenarioWeightingSummary};
    use std::collections::BTreeSet;

    let maps: Vec<&BTreeMap<String, BlockHedgeSummary>> = per_scenario_maps.into_iter().collect();
    let n = num_scenarios.max(maps.len());
    if n == 0 || maps.is_empty() {
        return BTreeMap::new();
    }
    let block_ids: BTreeSet<&String> = maps.iter().flat_map(|m| m.keys()).collect();
    if block_ids.is_empty() {
        return BTreeMap::new();
    }

    let weighting = ScenarioWeightingSummary::equal_weight(n);
    let mut out = BTreeMap::new();

    for block_id in block_ids {
        let mut net_pnl = Vec::with_capacity(n);
        let mut tx_costs = Vec::with_capacity(n);
        let mut roll_costs = Vec::with_capacity(n);
        let mut basis_res = Vec::with_capacity(n);
        let mut weighted_abs_basis_num = 0.0_f64;
        let mut total_attr_months = 0u64;
        let mut rebalanced_months = 0u64;
        let mut skipped_rebalance_months = 0u64;
        let mut max_greeks_age_months = 0u32;
        let mut scenarios_with_block = 0usize;
        let mut fallback_reasons: BTreeMap<String, u64> = BTreeMap::new();

        for i in 0..n {
            if let Some(blk) = maps.get(i).and_then(|m| m.get(block_id)) {
                scenarios_with_block += 1;
                net_pnl.push(blk.total_hedge_net_pnl);
                tx_costs.push(blk.total_transaction_costs);
                roll_costs.push(blk.total_roll_costs);
                basis_res.push(blk.total_basis_risk_residual);
                weighted_abs_basis_num +=
                    blk.mean_abs_basis_risk_residual * f64::from(blk.attribution_months);
                total_attr_months += u64::from(blk.attribution_months);
                rebalanced_months += u64::from(blk.rebalanced_months);
                skipped_rebalance_months += u64::from(blk.skipped_rebalance_months);
                max_greeks_age_months = max_greeks_age_months.max(blk.max_greeks_age_months);
                for (k, &v) in &blk.fallback_reasons {
                    *fallback_reasons.entry(k.clone()).or_insert(0) += u64::from(v);
                }
            } else {
                net_pnl.push(0.0);
                tx_costs.push(0.0);
                roll_costs.push(0.0);
                basis_res.push(0.0);
            }
        }

        let mean_abs_basis_risk_residual = if total_attr_months > 0 {
            let abs_samples: Vec<f64> = (0..n)
                .filter_map(|i| {
                    maps.get(i)
                        .and_then(|m| m.get(block_id))
                        .filter(|b| b.attribution_months > 0)
                        .map(|b| b.mean_abs_basis_risk_residual)
                })
                .collect();
            if let Some(&first) = abs_samples.first()
                && abs_samples.iter().all(|v| v.to_bits() == first.to_bits())
            {
                first
            } else {
                weighted_abs_basis_num / (total_attr_months as f64)
            }
        } else {
            0.0
        };

        out.insert(
            block_id.clone(),
            MultiScenarioBlockHedgeSummary {
                scenario_weighting: weighting.clone(),
                expected: ExpectedBlockHedgeSummary {
                    hedge_net_pnl: equal_weight_mean(&net_pnl),
                    transaction_costs: equal_weight_mean(&tx_costs),
                    roll_costs: equal_weight_mean(&roll_costs),
                    basis_risk_residual: equal_weight_mean(&basis_res),
                    mean_abs_basis_risk_residual,
                },
                distribution: BlockHedgeDistributions {
                    hedge_net_pnl: ScenarioMetricDistribution::from_samples(&net_pnl),
                    transaction_costs: ScenarioMetricDistribution::from_samples(&tx_costs),
                    roll_costs: ScenarioMetricDistribution::from_samples(&roll_costs),
                    basis_risk_residual: ScenarioMetricDistribution::from_samples(&basis_res),
                },
                execution_totals: HedgeExecutionTotals {
                    scenarios_executed: n,
                    scenarios_with_block,
                    rebalanced_months,
                    skipped_rebalance_months,
                    attribution_months: total_attr_months,
                    max_greeks_age_months,
                    fallback_reasons,
                },
            },
        );
    }

    out
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TailCostStats {
    pub mean: f64,
    pub cte70: f64,
    pub cte95: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SurplusTailStats {
    pub mean: f64,
    pub cte70_shortfall: f64,
    pub cte95_shortfall: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ScenarioHedgeOutcome {
    pub unhedged_guarantee_cost_pv: f64,
    pub hedged_guarantee_cost_pv: f64,
    pub unhedged_terminal_surplus_change: f64,
    pub hedged_terminal_surplus_change: f64,
    pub total_transaction_costs: f64,
    pub total_roll_costs: f64,
    pub abs_basis_risk_residual: f64,
}

/// Outer-scenario economic hedge-effectiveness report (`D1`, `REQ-503`).
/// Intentionally carries no statutory VM-21 labels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgeEffectivenessReport {
    pub num_scenarios: usize,
    pub greek_target: HedgeGreekTarget,
    pub target_basis: String,
    pub error_factor_e: f64,
    pub unhedged_guarantee_cost: TailCostStats,
    pub hedged_guarantee_cost: TailCostStats,
    pub error_factor_adjusted_cost: TailCostStats,
    pub unhedged_surplus_change: SurplusTailStats,
    pub hedged_surplus_change: SurplusTailStats,
    pub mean_total_transaction_costs: f64,
    pub mean_total_roll_costs: f64,
    pub mean_abs_basis_risk_residual: f64,
    pub hedge_effectiveness_ratio_cte70: f64,
}

/// Exact upper-tail CTE at confidence level `alpha` with fractional boundary weighting.
pub fn compute_upper_tail_cte(values: &[f64], alpha: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| b.total_cmp(a));
    let n = sorted.len() as f64;
    let tail = ((1.0 - alpha) * n).max(1.0).min(n);
    let whole = tail.floor() as usize;
    let frac = tail - whole as f64;
    let mut sum: f64 = sorted.iter().take(whole).sum();
    if frac > 0.0 && whole < sorted.len() {
        sum += frac * sorted[whole];
    }
    sum / tail
}

fn summarize_tail_cost(values: &[f64]) -> TailCostStats {
    if values.is_empty() {
        return TailCostStats::default();
    }
    TailCostStats {
        mean: values.iter().sum::<f64>() / values.len() as f64,
        cte70: compute_upper_tail_cte(values, 0.70),
        cte95: compute_upper_tail_cte(values, 0.95),
    }
}

fn summarize_surplus_tail(surplus: &[f64]) -> SurplusTailStats {
    if surplus.is_empty() {
        return SurplusTailStats::default();
    }
    let shortfalls: Vec<f64> = surplus.iter().map(|&s| (-s).max(0.0)).collect();
    SurplusTailStats {
        mean: surplus.iter().sum::<f64>() / surplus.len() as f64,
        cte70_shortfall: compute_upper_tail_cte(&shortfalls, 0.70),
        cte95_shortfall: compute_upper_tail_cte(&shortfalls, 0.95),
    }
}

#[inline]
fn blend_e(unhedged: f64, hedged: f64, e: f64) -> f64 {
    hedged + e * (unhedged - hedged).max(0.0)
}

impl HedgeEffectivenessReport {
    pub fn from_outcomes(
        greek_target: HedgeGreekTarget,
        target_basis: impl Into<String>,
        error_factor_e: f64,
        outcomes: &[ScenarioHedgeOutcome],
    ) -> Self {
        let n = outcomes.len();
        let u_costs: Vec<f64> = outcomes
            .iter()
            .map(|o| o.unhedged_guarantee_cost_pv)
            .collect();
        let h_costs: Vec<f64> = outcomes
            .iter()
            .map(|o| o.hedged_guarantee_cost_pv)
            .collect();
        let u_surp: Vec<f64> = outcomes
            .iter()
            .map(|o| o.unhedged_terminal_surplus_change)
            .collect();
        let h_surp: Vec<f64> = outcomes
            .iter()
            .map(|o| o.hedged_terminal_surplus_change)
            .collect();

        let unhedged_guarantee_cost = summarize_tail_cost(&u_costs);
        let hedged_guarantee_cost = summarize_tail_cost(&h_costs);
        let error_factor_adjusted_cost = TailCostStats {
            mean: blend_e(
                unhedged_guarantee_cost.mean,
                hedged_guarantee_cost.mean,
                error_factor_e,
            ),
            cte70: blend_e(
                unhedged_guarantee_cost.cte70,
                hedged_guarantee_cost.cte70,
                error_factor_e,
            ),
            cte95: blend_e(
                unhedged_guarantee_cost.cte95,
                hedged_guarantee_cost.cte95,
                error_factor_e,
            ),
        };
        let inv_n = if n > 0 { 1.0 / n as f64 } else { 0.0 };
        let hedge_effectiveness_ratio_cte70 = if unhedged_guarantee_cost.cte70 > 0.0 {
            1.0 - (hedged_guarantee_cost.cte70 / unhedged_guarantee_cost.cte70)
        } else {
            0.0
        };
        Self {
            num_scenarios: n,
            greek_target,
            target_basis: target_basis.into(),
            error_factor_e,
            unhedged_guarantee_cost,
            hedged_guarantee_cost,
            error_factor_adjusted_cost,
            unhedged_surplus_change: summarize_surplus_tail(&u_surp),
            hedged_surplus_change: summarize_surplus_tail(&h_surp),
            mean_total_transaction_costs: outcomes
                .iter()
                .map(|o| o.total_transaction_costs)
                .sum::<f64>()
                * inv_n,
            mean_total_roll_costs: outcomes.iter().map(|o| o.total_roll_costs).sum::<f64>() * inv_n,
            mean_abs_basis_risk_residual: outcomes
                .iter()
                .map(|o| o.abs_basis_risk_residual)
                .sum::<f64>()
                * inv_n,
            hedge_effectiveness_ratio_cte70,
        }
    }
}

#[cfg(test)]
mod multi_scenario_summary_tests {
    use super::*;

    #[test]
    fn hundred_identical_scenarios_preserve_expected_hedge_flows_and_count_executions() {
        let single = BlockHedgeSummary {
            rebalanced_months: 13,
            skipped_rebalance_months: 1,
            max_greeks_age_months: 2,
            total_hedge_net_pnl: -1_250.5,
            total_transaction_costs: 85.25,
            total_roll_costs: 32.75,
            total_basis_risk_residual: -140.0,
            mean_abs_basis_risk_residual: 42.5,
            attribution_months: 12,
            fallback_reasons: BTreeMap::from([("stale_greeks".into(), 1)]),
        };
        let map = BTreeMap::from([("VA_01".to_string(), single.clone())]);
        let repeated: Vec<_> = (0..100).map(|_| &map).collect();

        let agg = aggregate_multi_scenario_hedging(100, repeated);
        let blk = &agg["VA_01"];
        assert_eq!(blk.scenario_weighting.scenario_count, 100);
        assert_eq!(
            blk.expected.hedge_net_pnl.to_bits(),
            single.total_hedge_net_pnl.to_bits()
        );
        assert_eq!(
            blk.expected.transaction_costs.to_bits(),
            single.total_transaction_costs.to_bits()
        );
        assert_eq!(
            blk.expected.roll_costs.to_bits(),
            single.total_roll_costs.to_bits()
        );
        assert_eq!(
            blk.expected.mean_abs_basis_risk_residual.to_bits(),
            single.mean_abs_basis_risk_residual.to_bits()
        );
        assert_eq!(blk.execution_totals.scenarios_executed, 100);
        assert_eq!(blk.execution_totals.rebalanced_months, 1_300);
        assert_eq!(blk.execution_totals.skipped_rebalance_months, 100);
        assert_eq!(blk.execution_totals.attribution_months, 1_200);
        assert_eq!(blk.execution_totals.max_greeks_age_months, 2);
        assert_eq!(blk.execution_totals.fallback_reasons["stale_greeks"], 100);
    }
}
