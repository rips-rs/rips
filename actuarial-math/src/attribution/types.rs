//! Types for assumption attribution and decomposition runs.

use serde::{Deserialize, Serialize};

use crate::AdjustmentOrder;
use crate::fixed::{TermLifeProduct, WholeLifeProduct};

/// Strategy for decomposing adjustment layers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecompositionStrategy {
    /// Add adjustments in the order applied when creating the assumption.
    ///
    /// Produces: base, base+adj1, base+adj1+adj2, ..., base+all
    #[default]
    Cumulative,

    /// Apply each adjustment independently against the base.
    ///
    /// Produces: base, base+adj1, base+adj2, ..., base+adjN
    Marginal,
}

/// Which decrement axis is being decomposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecrementAxis {
    Mortality,
    Lapse,
}

/// Product types supported in an attribution run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AttributionProduct {
    TermLife(TermLifeProduct),
    WholeLife(WholeLifeProduct),
}

/// Configuration for an attribution run.
#[derive(Debug, Clone)]
pub struct AttributionConfig {
    /// Decomposition strategy (default: Cumulative).
    pub strategy: DecompositionStrategy,
    /// Annual effective discount rate for present value calculations.
    pub discount_rate: f64,
    /// Optional cap on projection years.
    pub max_years: Option<u32>,
    /// How mortality multiplicative/additive adjustments are ordered.
    pub mortality_adjustment_order: AdjustmentOrder,
}

impl Default for AttributionConfig {
    fn default() -> Self {
        Self {
            strategy: DecompositionStrategy::Cumulative,
            discount_rate: 0.05,
            max_years: None,
            mortality_adjustment_order: AdjustmentOrder::default(),
        }
    }
}

/// Identifies the adjustments active in a single variant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariantLabel {
    /// Which axis this variant belongs to.
    pub axis: DecrementAxis,
    /// Human-readable label, e.g. "Base + Experience + Margin".
    pub label: String,
    /// Index of the adjustment added in this step (cumulative) or applied
    /// solo (marginal). `None` for the base variant.
    pub adjustment_index: Option<usize>,
    /// Name of the adjustment added/applied.
    pub adjustment_name: Option<String>,
}

/// A single projection period aggregated across all policies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AggregatedPeriod {
    /// Policy year (1-indexed).
    pub period: u32,
    /// Sum of expected premiums across policies.
    pub total_premium: f64,
    /// Sum of expected death benefits across policies.
    pub total_death_benefit: f64,
    /// Sum of expected surrender benefits across policies.
    pub total_surrender_benefit: f64,
    /// Sum of expected maturity benefits across policies.
    #[serde(default)]
    pub total_maturity_benefit: f64,
    /// Sum of present value of net cash flows across policies.
    pub total_present_value: f64,
    /// Sum of beginning-of-period in-force probabilities across policies.
    pub total_bop_inforce: f64,
    /// Sum of end-of-period in-force probabilities across policies.
    pub total_eop_inforce: f64,
}

/// Aggregated cash flows for a single variant across all policies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AggregatedCashFlows {
    /// Per-period aggregates.
    pub periods: Vec<AggregatedPeriod>,
    /// Total PV of benefits across all policies.
    pub total_pv_benefits: f64,
    /// Total PV of premiums across all policies.
    pub total_pv_premiums: f64,
    /// Total NPV across all policies.
    pub total_npv: f64,
}

/// Complete result for one variant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariantResult {
    /// Label describing which adjustments are active.
    pub label: VariantLabel,
    /// Aggregated cash flows for the population under this variant.
    pub cash_flows: AggregatedCashFlows,
}

/// Complete result of an attribution run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttributionResult {
    /// Strategy used.
    pub strategy: DecompositionStrategy,
    /// Mortality waterfall variants (mortality varied, lapse held at final).
    pub mortality_waterfall: Vec<VariantResult>,
    /// Lapse waterfall variants (lapse varied, mortality held at final).
    pub lapse_waterfall: Vec<VariantResult>,
    /// Processing statistics.
    pub stats: AttributionStats,
}

/// Processing statistics for an attribution run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttributionStats {
    /// Number of assumption variants projected.
    pub total_variants: usize,
    /// Number of policies projected per variant.
    pub policies_per_variant: usize,
    /// Total individual projections executed.
    pub total_projections: usize,
    /// Wall-clock time in milliseconds.
    pub elapsed_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decomposition_strategy_default() {
        assert_eq!(
            DecompositionStrategy::default(),
            DecompositionStrategy::Cumulative
        );
    }

    #[test]
    fn test_attribution_config_default() {
        let config = AttributionConfig::default();
        assert_eq!(config.strategy, DecompositionStrategy::Cumulative);
        assert!((config.discount_rate - 0.05).abs() < 1e-12);
        assert!(config.max_years.is_none());
    }

    #[test]
    fn test_aggregated_period_default() {
        let period = AggregatedPeriod::default();
        assert_eq!(period.period, 0);
        assert!((period.total_premium).abs() < 1e-12);
    }

    #[test]
    fn test_serialization_roundtrip() {
        let label = VariantLabel {
            axis: DecrementAxis::Mortality,
            label: "Base + Experience".to_string(),
            adjustment_index: Some(0),
            adjustment_name: Some("Experience".to_string()),
        };
        let json = serde_json::to_string(&label).unwrap();
        let deserialized: VariantLabel = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.label, "Base + Experience");
        assert_eq!(deserialized.axis, DecrementAxis::Mortality);
    }
}
