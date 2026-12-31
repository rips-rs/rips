//! Variant generation for mortality and lapse decomposition.
//!
//! Generates sequences of assumption variants for waterfall analysis.
//! Each variant represents a different subset of adjustments applied to the
//! base table, allowing attribution of cash flow changes to specific layers.

use crate::AdjustmentOrder;
use crate::decrement::error::DecrementResult;
use crate::decrement::lapse::LapseTable;
use crate::mortality::{
    MortalityAdjustment, MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};

use super::lapse_prebake::prebake_lapse_adjustments;
use super::types::{DecompositionStrategy, DecrementAxis, VariantLabel};

/// A single mortality variant: precomputed table and label.
pub struct MortalityVariant {
    pub assumption_set: MortalityAssumptionSet,
    pub label: VariantLabel,
}

/// A single lapse variant: prebaked lapse table and label.
pub struct LapseVariant {
    pub lapse_table: LapseTable,
    pub label: VariantLabel,
}

/// Generate mortality variants for decomposition.
///
/// Always includes the base (no adjustments) as the first variant.
///
/// - **Cumulative**: base, base+adj\[0\], base+adj\[0..=1\], ..., base+all
/// - **Marginal**: base, base+adj\[0\], base+adj\[1\], ..., base+adj\[N-1\]
pub fn generate_mortality_variants(
    base_table: &MortalityTable,
    adjustments: &[MortalityAdjustment],
    order: AdjustmentOrder,
    strategy: DecompositionStrategy,
) -> Vec<MortalityVariant> {
    let mut variants = Vec::with_capacity(adjustments.len() + 1);

    // Base variant: no adjustments
    let base_precomputed =
        PrecomputedMortalityTable::from_base_and_adjustments_with_order(base_table, &[], order);
    variants.push(MortalityVariant {
        assumption_set: MortalityAssumptionSet::new(base_precomputed),
        label: VariantLabel {
            axis: DecrementAxis::Mortality,
            label: "Base mortality".to_string(),
            adjustment_index: None,
            adjustment_name: None,
        },
    });

    match strategy {
        DecompositionStrategy::Cumulative => {
            for i in 0..adjustments.len() {
                let subset = &adjustments[..=i];
                let precomputed = PrecomputedMortalityTable::from_base_and_adjustments_with_order(
                    base_table, subset, order,
                );
                let names: Vec<&str> = subset.iter().map(|a| a.name.as_str()).collect();
                variants.push(MortalityVariant {
                    assumption_set: MortalityAssumptionSet::new(precomputed),
                    label: VariantLabel {
                        axis: DecrementAxis::Mortality,
                        label: format!("Base + {}", names.join(" + ")),
                        adjustment_index: Some(i),
                        adjustment_name: Some(adjustments[i].name.clone()),
                    },
                });
            }
        }
        DecompositionStrategy::Marginal => {
            for (i, adj) in adjustments.iter().enumerate() {
                let solo = &adjustments[i..=i];
                let precomputed = PrecomputedMortalityTable::from_base_and_adjustments_with_order(
                    base_table, solo, order,
                );
                variants.push(MortalityVariant {
                    assumption_set: MortalityAssumptionSet::new(precomputed),
                    label: VariantLabel {
                        axis: DecrementAxis::Mortality,
                        label: format!("Base + {}", adj.name),
                        adjustment_index: Some(i),
                        adjustment_name: Some(adj.name.clone()),
                    },
                });
            }
        }
    }

    variants
}

/// Generate lapse variants for decomposition.
///
/// Always includes the base (no adjustments) as the first variant.
/// Uses the adjustments already attached to `original_table`.
///
/// - **Cumulative**: base, base+adj\[0\], base+adj\[0..=1\], ..., base+all
/// - **Marginal**: base, base+adj\[0\], base+adj\[1\], ..., base+adj\[N-1\]
pub fn generate_lapse_variants(
    original_table: &LapseTable,
    strategy: DecompositionStrategy,
) -> DecrementResult<Vec<LapseVariant>> {
    let adjustments = &original_table.adjustments;
    let mut variants = Vec::with_capacity(adjustments.len() + 1);

    // Base variant: no adjustments applied (raw base rates)
    let base_table = prebake_lapse_adjustments(original_table, &[])?;
    variants.push(LapseVariant {
        lapse_table: base_table,
        label: VariantLabel {
            axis: DecrementAxis::Lapse,
            label: "Base lapse".to_string(),
            adjustment_index: None,
            adjustment_name: None,
        },
    });

    match strategy {
        DecompositionStrategy::Cumulative => {
            for i in 0..adjustments.len() {
                let subset = &adjustments[..=i];
                let prebaked = prebake_lapse_adjustments(original_table, subset)?;
                let names: Vec<&str> = subset.iter().map(|a| a.name.as_str()).collect();
                variants.push(LapseVariant {
                    lapse_table: prebaked,
                    label: VariantLabel {
                        axis: DecrementAxis::Lapse,
                        label: format!("Base + {}", names.join(" + ")),
                        adjustment_index: Some(i),
                        adjustment_name: Some(adjustments[i].name.clone()),
                    },
                });
            }
        }
        DecompositionStrategy::Marginal => {
            for (i, adj) in adjustments.iter().enumerate() {
                let solo = &adjustments[i..=i];
                let prebaked = prebake_lapse_adjustments(original_table, solo)?;
                variants.push(LapseVariant {
                    lapse_table: prebaked,
                    label: VariantLabel {
                        axis: DecrementAxis::Lapse,
                        label: format!("Base + {}", adj.name),
                        adjustment_index: Some(i),
                        adjustment_name: Some(adj.name.clone()),
                    },
                });
            }
        }
    }

    Ok(variants)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decrement::lapse::{LapseBasis, LapseMetadata};
    use crate::mortality::adjustments::AdjustmentType;

    fn test_lapse_metadata() -> LapseMetadata {
        LapseMetadata::new(
            "Test_Lapse".to_string(),
            "Unit Test".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        )
    }

    fn test_base_mortality() -> MortalityTable {
        // Simple 3-age, 5-year table
        let mut rates = Vec::new();
        for age in 30..=32 {
            for year in 1..=5 {
                let rate = 0.001 * (age as f64 - 29.0) + 0.0005 * (year as f64 - 1.0);
                rates.push(rate);
            }
        }
        MortalityTable::new(rates, 30, 32, 5, 0)
    }

    fn test_mortality_adjustments() -> Vec<MortalityAdjustment> {
        vec![
            MortalityAdjustment::new(
                "Experience".to_string(),
                AdjustmentType::OverallFactor(0.95),
            ),
            MortalityAdjustment::new("Margin".to_string(), AdjustmentType::OverallFactor(1.03)),
            MortalityAdjustment::new(
                "Flat Extra".to_string(),
                AdjustmentType::AdditiveConstant(0.0005),
            ),
        ]
    }

    #[test]
    fn test_mortality_cumulative_variant_count() {
        let base = test_base_mortality();
        let adjs = test_mortality_adjustments();
        let variants = generate_mortality_variants(
            &base,
            &adjs,
            AdjustmentOrder::default(),
            DecompositionStrategy::Cumulative,
        );
        // base + 3 cumulative steps = 4
        assert_eq!(variants.len(), 4);
    }

    #[test]
    fn test_mortality_marginal_variant_count() {
        let base = test_base_mortality();
        let adjs = test_mortality_adjustments();
        let variants = generate_mortality_variants(
            &base,
            &adjs,
            AdjustmentOrder::default(),
            DecompositionStrategy::Marginal,
        );
        // base + 3 solo = 4
        assert_eq!(variants.len(), 4);
    }

    #[test]
    fn test_mortality_cumulative_labels() {
        let base = test_base_mortality();
        let adjs = test_mortality_adjustments();
        let variants = generate_mortality_variants(
            &base,
            &adjs,
            AdjustmentOrder::default(),
            DecompositionStrategy::Cumulative,
        );

        assert_eq!(variants[0].label.label, "Base mortality");
        assert!(variants[0].label.adjustment_index.is_none());

        assert_eq!(variants[1].label.label, "Base + Experience");
        assert_eq!(variants[1].label.adjustment_index, Some(0));

        assert_eq!(variants[2].label.label, "Base + Experience + Margin");
        assert_eq!(variants[2].label.adjustment_index, Some(1));

        assert_eq!(
            variants[3].label.label,
            "Base + Experience + Margin + Flat Extra"
        );
        assert_eq!(variants[3].label.adjustment_index, Some(2));
    }

    #[test]
    fn test_mortality_zero_adjustments() {
        let base = test_base_mortality();
        let variants = generate_mortality_variants(
            &base,
            &[],
            AdjustmentOrder::default(),
            DecompositionStrategy::Cumulative,
        );
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].label.label, "Base mortality");
    }

    #[test]
    fn test_lapse_cumulative_variant_count() {
        let mut table =
            LapseTable::new_simple(vec![0.10, 0.08, 0.06], test_lapse_metadata(), 1, 3).unwrap();
        table.add_adjustment(crate::decrement::lapse::LapseAdjustment::multiplicative(
            "Experience".to_string(),
            0.90,
        ));
        table.add_adjustment(crate::decrement::lapse::LapseAdjustment::additive(
            "Loading".to_string(),
            0.01,
        ));

        let variants = generate_lapse_variants(&table, DecompositionStrategy::Cumulative).unwrap();
        // base + 2 cumulative steps = 3
        assert_eq!(variants.len(), 3);
    }

    #[test]
    fn test_lapse_marginal_variant_count() {
        let mut table =
            LapseTable::new_simple(vec![0.10, 0.08, 0.06], test_lapse_metadata(), 1, 3).unwrap();
        table.add_adjustment(crate::decrement::lapse::LapseAdjustment::multiplicative(
            "Experience".to_string(),
            0.90,
        ));
        table.add_adjustment(crate::decrement::lapse::LapseAdjustment::additive(
            "Loading".to_string(),
            0.01,
        ));

        let variants = generate_lapse_variants(&table, DecompositionStrategy::Marginal).unwrap();
        // base + 2 solo = 3
        assert_eq!(variants.len(), 3);
    }

    #[test]
    fn test_lapse_zero_adjustments() {
        let table =
            LapseTable::new_simple(vec![0.10, 0.08, 0.06], test_lapse_metadata(), 1, 3).unwrap();

        let variants = generate_lapse_variants(&table, DecompositionStrategy::Cumulative).unwrap();
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].label.label, "Base lapse");
    }
}
