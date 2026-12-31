//! Attribution run orchestration.
//!
//! Ties together variant generation, projection, and aggregation to produce
//! a complete waterfall decomposition of mortality and lapse adjustment impacts.

use std::time::Instant;

use rayon::prelude::*;

use crate::decrement::lapse::LapseTable;
use crate::error::ActuarialResult;
use crate::fixed::{ProjectionAssumptions, project_term_life, project_whole_life};
use crate::mortality::{
    MortalityAdjustment, MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    UnderwritingAdjustments,
};
use crate::parallel::should_use_parallel;

use super::lapse_prebake::prebake_lapse_adjustments;
use super::types::*;
use super::variant::{generate_lapse_variants, generate_mortality_variants};

/// Input bundle for an attribution run.
pub struct AttributionInput<'a> {
    /// Products to project (all projected for each variant).
    pub products: Vec<AttributionProduct>,
    /// Base mortality table before any adjustments.
    pub base_mortality_table: &'a MortalityTable,
    /// Ordered mortality adjustments.
    pub mortality_adjustments: &'a [MortalityAdjustment],
    /// Lapse table with adjustments attached.
    pub lapse_table: &'a LapseTable,
    /// Optional underwriting adjustments (passed through to every projection).
    pub underwriting: Option<&'a UnderwritingAdjustments>,
    /// Configuration.
    pub config: AttributionConfig,
}

/// Run the attribution decomposition.
///
/// Produces two waterfalls:
/// - **Mortality**: vary mortality adjustments, hold lapse at final (all adjustments).
/// - **Lapse**: vary lapse adjustments, hold mortality at final (all adjustments).
///
/// The last variant in each waterfall represents the full production assumptions.
pub fn run_attribution(input: &AttributionInput) -> ActuarialResult<AttributionResult> {
    let start = Instant::now();
    let strategy = input.config.strategy;
    let order = input.config.mortality_adjustment_order;

    // === Mortality waterfall ===
    // Hold lapse at "final" (all adjustments applied).
    let final_lapse = prebake_lapse_adjustments(input.lapse_table, &input.lapse_table.adjustments)?;

    let mortality_variants = generate_mortality_variants(
        input.base_mortality_table,
        input.mortality_adjustments,
        order,
        strategy,
    );

    let mut mortality_waterfall = Vec::with_capacity(mortality_variants.len());
    for variant in &mortality_variants {
        let assumptions = build_assumptions(
            &variant.assumption_set,
            input.underwriting,
            Some(&final_lapse),
            &input.config,
        );
        let aggregated = project_and_aggregate(&input.products, &assumptions)?;
        mortality_waterfall.push(VariantResult {
            label: variant.label.clone(),
            cash_flows: aggregated,
        });
    }

    // === Lapse waterfall ===
    // Hold mortality at "final" (all adjustments applied). Under Cumulative
    // (or zero mortality adjustments), the last mortality variant ALREADY
    // built the exact final mortality table, so reuse it instead of rebuilding.
    let owned_final_mortality;
    let final_mortality: &MortalityAssumptionSet = if strategy == DecompositionStrategy::Cumulative
        || input.mortality_adjustments.is_empty()
    {
        &mortality_variants
            .last()
            .expect("mortality_variants always includes base")
            .assumption_set
    } else {
        let final_mortality_table = PrecomputedMortalityTable::from_base_and_adjustments_with_order(
            input.base_mortality_table,
            input.mortality_adjustments,
            order,
        );
        owned_final_mortality = MortalityAssumptionSet::new(final_mortality_table);
        &owned_final_mortality
    };

    let lapse_variants = generate_lapse_variants(input.lapse_table, strategy)?;

    // Under Cumulative (or zero adjustments on both axes), the last lapse
    // variant uses the exact same (final mortality, final lapse) assumptions as
    // the last mortality variant — clone its aggregated cash flows instead of
    // re-projecting the entire portfolio.
    let can_reuse_final_cf = strategy == DecompositionStrategy::Cumulative
        || (input.mortality_adjustments.is_empty() && input.lapse_table.adjustments.is_empty());

    let mut lapse_waterfall = Vec::with_capacity(lapse_variants.len());
    let last_lapse_idx = lapse_variants.len().saturating_sub(1);
    for (idx, variant) in lapse_variants.iter().enumerate() {
        let aggregated = if can_reuse_final_cf && idx == last_lapse_idx {
            mortality_waterfall
                .last()
                .expect("mortality_waterfall always includes base")
                .cash_flows
                .clone()
        } else {
            let assumptions = build_assumptions(
                final_mortality,
                input.underwriting,
                Some(&variant.lapse_table),
                &input.config,
            );
            project_and_aggregate(&input.products, &assumptions)?
        };
        lapse_waterfall.push(VariantResult {
            label: variant.label.clone(),
            cash_flows: aggregated,
        });
    }

    let total_variants = mortality_waterfall.len() + lapse_waterfall.len();
    let policies_per_variant = input.products.len();

    Ok(AttributionResult {
        strategy,
        mortality_waterfall,
        lapse_waterfall,
        stats: AttributionStats {
            total_variants,
            policies_per_variant,
            total_projections: total_variants * policies_per_variant,
            elapsed_ms: start.elapsed().as_millis() as u64,
        },
    })
}

/// Build `ProjectionAssumptions` from components.
fn build_assumptions<'a>(
    mortality: &'a MortalityAssumptionSet,
    underwriting: Option<&'a UnderwritingAdjustments>,
    lapse: Option<&'a LapseTable>,
    config: &AttributionConfig,
) -> ProjectionAssumptions<'a> {
    let mut assumptions = ProjectionAssumptions::new(mortality, config.discount_rate);
    if let Some(uw) = underwriting {
        assumptions = assumptions.with_underwriting(uw);
    }
    if let Some(lt) = lapse {
        assumptions = assumptions.with_lapse(lt);
    }
    if let Some(max) = config.max_years {
        assumptions = assumptions.with_max_years(max);
    }
    assumptions
}

/// Project all products on the monthly driver and aggregate per-period cash flows.
/// Uses Rayon parallelism across products for large portfolios, folding in
/// deterministic product order.
fn project_and_aggregate(
    products: &[AttributionProduct],
    assumptions: &ProjectionAssumptions,
) -> ActuarialResult<AggregatedCashFlows> {
    let projections: Vec<_> = if should_use_parallel(products.len()) {
        products
            .par_iter()
            .map(|product| match product {
                AttributionProduct::TermLife(p) => project_term_life(p, assumptions),
                AttributionProduct::WholeLife(p) => project_whole_life(p, assumptions),
            })
            .collect::<ActuarialResult<Vec<_>>>()?
    } else {
        products
            .iter()
            .map(|product| match product {
                AttributionProduct::TermLife(p) => project_term_life(p, assumptions),
                AttributionProduct::WholeLife(p) => project_whole_life(p, assumptions),
            })
            .collect::<ActuarialResult<Vec<_>>>()?
    };

    let mut aggregated = AggregatedCashFlows::default();
    for projection in projections {
        aggregated.total_pv_benefits += projection.pv_benefits;
        aggregated.total_pv_premiums += projection.pv_premiums;
        aggregated.total_npv += projection.npv;

        for cf in &projection.periods {
            let idx = (cf.period - 1) as usize;
            while aggregated.periods.len() <= idx {
                aggregated.periods.push(AggregatedPeriod {
                    period: aggregated.periods.len() as u32 + 1,
                    ..Default::default()
                });
            }
            let agg = &mut aggregated.periods[idx];
            agg.total_premium += cf.premium;
            agg.total_death_benefit += cf.death_benefit;
            agg.total_surrender_benefit += cf.surrender_benefit;
            agg.total_maturity_benefit += cf.maturity_benefit;
            agg.total_present_value += cf.present_value;
            agg.total_bop_inforce += cf.bop_inforce;
            agg.total_eop_inforce += cf.eop_inforce;
        }
    }

    Ok(aggregated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decrement::lapse::{LapseAdjustment, LapseBasis, LapseMetadata};
    use crate::fixed::TermLifeProduct;
    use crate::mortality::adjustments::AdjustmentType;

    fn test_lapse_metadata() -> LapseMetadata {
        LapseMetadata::new(
            "Test_Lapse".to_string(),
            "Unit Test".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        )
    }

    /// Build a simple mortality table (ages 30-50, 30 policy years).
    fn test_mortality_table() -> MortalityTable {
        let mut rates = Vec::new();
        for age in 30..=50 {
            for year in 1..=30 {
                let attained_age = age + year - 1;
                // Simple Makeham-ish: qx increases with age
                let rate = 0.0005 + 0.00003 * (attained_age as f64).powi(2) / 1000.0;
                rates.push(rate.min(1.0));
            }
        }
        MortalityTable::new(rates, 30, 50, 30, 0)
    }

    fn test_mortality_adjustments() -> Vec<MortalityAdjustment> {
        vec![
            MortalityAdjustment::new(
                "Experience".to_string(),
                AdjustmentType::OverallFactor(0.95),
            ),
            MortalityAdjustment::new("Margin".to_string(), AdjustmentType::OverallFactor(1.03)),
        ]
    }

    fn test_lapse_table() -> LapseTable {
        let rates = vec![0.08, 0.06, 0.05, 0.04, 0.03, 0.03, 0.03, 0.03, 0.03, 0.03];
        let mut table = LapseTable::new_simple(rates, test_lapse_metadata(), 1, 10).unwrap();
        table.add_adjustment(LapseAdjustment::multiplicative(
            "Company Experience".to_string(),
            0.85,
        ));
        table.add_adjustment(LapseAdjustment::additive(
            "Shock Loading".to_string(),
            0.005,
        ));
        table
    }

    fn test_products() -> Vec<AttributionProduct> {
        vec![
            AttributionProduct::TermLife(TermLifeProduct::new(
                "policy-1", 35, 10, 100_000.0, 150.0,
            )),
            AttributionProduct::TermLife(TermLifeProduct::new(
                "policy-2", 45, 10, 250_000.0, 500.0,
            )),
        ]
    }

    fn run_standard_projection(
        base_table: &MortalityTable,
        adjustments: &[MortalityAdjustment],
        lapse_table: &LapseTable,
        products: &[AttributionProduct],
        config: &AttributionConfig,
    ) -> ActuarialResult<AggregatedCashFlows> {
        let order = config.mortality_adjustment_order;
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments_with_order(
            base_table,
            adjustments,
            order,
        );
        let mortality = MortalityAssumptionSet::new(precomputed);
        let final_lapse = prebake_lapse_adjustments(lapse_table, &lapse_table.adjustments).unwrap();
        let assumptions = build_assumptions(&mortality, None, Some(&final_lapse), config);
        project_and_aggregate(products, &assumptions)
    }

    #[test]
    fn test_cumulative_end_to_end() {
        let base_mort = test_mortality_table();
        let mort_adjs = test_mortality_adjustments();
        let lapse = test_lapse_table();
        let products = test_products();

        let input = AttributionInput {
            products,
            base_mortality_table: &base_mort,
            mortality_adjustments: &mort_adjs,
            lapse_table: &lapse,
            underwriting: None,
            config: AttributionConfig::default(),
        };

        let result = run_attribution(&input).unwrap();

        assert_eq!(result.strategy, DecompositionStrategy::Cumulative);
        // base + 2 mortality adjustments = 3 variants
        assert_eq!(result.mortality_waterfall.len(), 3);
        // base + 2 lapse adjustments = 3 variants
        assert_eq!(result.lapse_waterfall.len(), 3);
        assert_eq!(result.stats.policies_per_variant, 2);
        assert_eq!(result.stats.total_variants, 6);
        assert_eq!(result.stats.total_projections, 12);

        // All variants should have 10 periods (10-year term)
        for v in &result.mortality_waterfall {
            assert_eq!(v.cash_flows.periods.len(), 10);
        }
    }

    #[test]
    fn test_marginal_end_to_end() {
        let base_mort = test_mortality_table();
        let mort_adjs = test_mortality_adjustments();
        let lapse = test_lapse_table();
        let products = test_products();

        let input = AttributionInput {
            products,
            base_mortality_table: &base_mort,
            mortality_adjustments: &mort_adjs,
            lapse_table: &lapse,
            underwriting: None,
            config: AttributionConfig {
                strategy: DecompositionStrategy::Marginal,
                ..Default::default()
            },
        };

        let result = run_attribution(&input).unwrap();

        assert_eq!(result.strategy, DecompositionStrategy::Marginal);
        assert_eq!(result.mortality_waterfall.len(), 3);
        assert_eq!(result.lapse_waterfall.len(), 3);
    }

    #[test]
    fn test_final_cumulative_variant_matches_production() {
        let base_mort = test_mortality_table();
        let mort_adjs = test_mortality_adjustments();
        let lapse = test_lapse_table();
        let products = test_products();
        let config = AttributionConfig::default();

        // Run attribution
        let input = AttributionInput {
            products: products.clone(),
            base_mortality_table: &base_mort,
            mortality_adjustments: &mort_adjs,
            lapse_table: &lapse,
            underwriting: None,
            config: config.clone(),
        };
        let result = run_attribution(&input).unwrap();

        // Run standard projection with all adjustments
        let production =
            run_standard_projection(&base_mort, &mort_adjs, &lapse, &products, &config).unwrap();

        // Last mortality waterfall variant should match production
        let last_mort = &result.mortality_waterfall.last().unwrap().cash_flows;
        assert!(
            (last_mort.total_npv - production.total_npv).abs() < 1e-6,
            "Mortality waterfall final NPV {} != production NPV {}",
            last_mort.total_npv,
            production.total_npv,
        );

        // Last lapse waterfall variant should also match production
        let last_lapse = &result.lapse_waterfall.last().unwrap().cash_flows;
        assert!(
            (last_lapse.total_npv - production.total_npv).abs() < 1e-6,
            "Lapse waterfall final NPV {} != production NPV {}",
            last_lapse.total_npv,
            production.total_npv,
        );
    }

    #[test]
    fn test_consistency_last_variants_match() {
        let base_mort = test_mortality_table();
        let mort_adjs = test_mortality_adjustments();
        let lapse = test_lapse_table();
        let products = test_products();

        let input = AttributionInput {
            products,
            base_mortality_table: &base_mort,
            mortality_adjustments: &mort_adjs,
            lapse_table: &lapse,
            underwriting: None,
            config: AttributionConfig::default(),
        };
        let result = run_attribution(&input).unwrap();

        // Last mortality variant and last lapse variant should be identical
        // (both represent full production assumptions).
        let last_mort = &result.mortality_waterfall.last().unwrap().cash_flows;
        let last_lapse = &result.lapse_waterfall.last().unwrap().cash_flows;

        assert!(
            (last_mort.total_npv - last_lapse.total_npv).abs() < 1e-6,
            "Consistency check failed: mort final NPV {} != lapse final NPV {}",
            last_mort.total_npv,
            last_lapse.total_npv,
        );

        for (mp, lp) in last_mort.periods.iter().zip(last_lapse.periods.iter()) {
            assert!(
                (mp.total_premium - lp.total_premium).abs() < 1e-6,
                "Period {} premium mismatch",
                mp.period,
            );
            assert!(
                (mp.total_death_benefit - lp.total_death_benefit).abs() < 1e-6,
                "Period {} death benefit mismatch",
                mp.period,
            );
        }
    }

    #[test]
    fn test_no_adjustments_single_variant_each() {
        let base_mort = test_mortality_table();
        let lapse =
            LapseTable::new_simple(vec![0.05, 0.04, 0.03], test_lapse_metadata(), 1, 3).unwrap();
        // No adjustments on either axis

        let products = vec![AttributionProduct::TermLife(TermLifeProduct::new(
            "policy-1", 35, 3, 100_000.0, 150.0,
        ))];

        let input = AttributionInput {
            products,
            base_mortality_table: &base_mort,
            mortality_adjustments: &[],
            lapse_table: &lapse,
            underwriting: None,
            config: AttributionConfig::default(),
        };
        let result = run_attribution(&input).unwrap();

        // Only base variants
        assert_eq!(result.mortality_waterfall.len(), 1);
        assert_eq!(result.lapse_waterfall.len(), 1);
        assert_eq!(result.mortality_waterfall[0].label.label, "Base mortality");
        assert_eq!(result.lapse_waterfall[0].label.label, "Base lapse");
    }
}
