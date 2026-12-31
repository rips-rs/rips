//! Prebake lapse adjustments into base rates.
//!
//! The projection engine calls `LapseTable::base_rate()` which returns the raw
//! base rate without applying adjustments. This module provides a function that
//! applies a subset of adjustments to every base rate and returns a new
//! `LapseTable` with those adjusted rates as the base — mirroring how
//! `PrecomputedMortalityTable` works for mortality.

use std::collections::HashMap;

use crate::decrement::error::DecrementResult;
use crate::decrement::lapse::{LapseAdjustment, LapseKey, LapseRateStorage, LapseTable};

/// Create a new `LapseTable` with a subset of adjustments baked into the base rates.
///
/// The returned table has the adjusted rates as its base rates and an empty
/// adjustments vector, so that `base_rate()` returns the fully adjusted value.
///
/// # Arguments
/// * `original` - The original lapse table (base rates, adjustments, coverage)
/// * `adjustments_to_apply` - Subset of adjustments to bake in (applied sequentially)
///
/// # Returns
/// A new `LapseTable` with adjusted base rates and no adjustments.
pub fn prebake_lapse_adjustments(
    original: &LapseTable,
    adjustments_to_apply: &[LapseAdjustment],
) -> DecrementResult<LapseTable> {
    let (age_range, policy_year_range) = &original.coverage;

    match &original.rates {
        LapseRateStorage::Simple(rates) => {
            let new_rates: Vec<f64> = rates
                .iter()
                .enumerate()
                .map(|(idx, &base_rate)| {
                    let policy_year = policy_year_range.min_policy_year + idx as u32;
                    let key = LapseKey::simple(policy_year);
                    let mut rate = base_rate;
                    for adj in adjustments_to_apply {
                        if adj.applies_to(&key) {
                            rate = adj.apply(rate);
                        }
                    }
                    rate.clamp(0.0, 1.0)
                })
                .collect();

            LapseTable::new_simple(
                new_rates,
                original.metadata.clone(),
                policy_year_range.min_policy_year,
                policy_year_range.max_policy_year,
            )
        }
        LapseRateStorage::RateTable {
            table,
            per_thousand,
        } => {
            let dims = table.dimensions();
            if dims.len() != 2 {
                return Err(crate::decrement::error::DecrementError::ValidationError {
                    component: "prebake_lapse_adjustments".to_string(),
                    reason: format!(
                        "Expected 2 dimensions (Issue_Age, Policy_Year), got {}",
                        dims.len()
                    ),
                });
            }
            let age_dim = &dims[0];
            let py_dim = &dims[1];
            let mut new_rates = Vec::with_capacity(table.total_size());
            for issue_age in age_dim.min..=age_dim.max {
                for policy_year in py_dim.min..=py_dim.max {
                    let Some(raw) = table.get(&[issue_age, policy_year]) else {
                        new_rates.push(0.0);
                        continue;
                    };
                    let mut rate = if *per_thousand {
                        (raw / 1000.0).clamp(0.0, 1.0)
                    } else {
                        raw.clamp(0.0, 1.0)
                    };
                    let key = LapseKey {
                        policy_year,
                        issue_age: Some(issue_age),
                        attained_age: Some(issue_age + policy_year.saturating_sub(1)),
                        product_type: None,
                        face_amount_band: None,
                        premium_mode: None,
                    };
                    for adj in adjustments_to_apply {
                        if adj.applies_to(&key) {
                            rate = adj.apply(rate);
                        }
                    }
                    new_rates.push(rate.clamp(0.0, 1.0));
                }
            }
            let new_table = crate::common::rate_table::RateTableBuilder::new(table.name.clone())
                .add_dimension(age_dim.name.clone(), age_dim.min, age_dim.max)
                .add_dimension(py_dim.name.clone(), py_dim.min, py_dim.max)
                .build(new_rates)
                .map_err(
                    |e| crate::decrement::error::DecrementError::ValidationError {
                        component: "prebake_lapse_adjustments".to_string(),
                        reason: e.to_string(),
                    },
                )?
                .with_populated_mask(table.populated_mask().map(|m| m.to_vec()));

            Ok(LapseTable {
                rates: LapseRateStorage::RateTable {
                    table: new_table,
                    per_thousand: false,
                },
                metadata: original.metadata.clone(),
                adjustments: Vec::new(),
                coverage: (age_range.clone(), policy_year_range.clone()),
                held_flat_notice: Default::default(),
            })
        }
        LapseRateStorage::MultiDimensional(rates_map) => {
            let new_rates: HashMap<LapseKey, f64> = rates_map
                .iter()
                .map(|(key, &base_rate)| {
                    let mut match_key = key.clone();
                    if match_key.attained_age.is_none() {
                        match_key.attained_age = key
                            .issue_age
                            .map(|ia| ia + key.policy_year.saturating_sub(1));
                    }
                    let mut rate = base_rate;
                    for adj in adjustments_to_apply {
                        if adj.applies_to(&match_key) {
                            rate = adj.apply(rate);
                        }
                    }
                    (key.clone(), rate.clamp(0.0, 1.0))
                })
                .collect();

            LapseTable::new_multi_dimensional(
                new_rates,
                original.metadata.clone(),
                age_range.clone(),
                policy_year_range.clone(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decrement::StaticAssumption;
    use crate::decrement::core::PolicyYearRange;
    use crate::decrement::lapse::{LapseBasis, LapseMetadata};

    fn test_metadata() -> LapseMetadata {
        LapseMetadata::new(
            "Test_Lapse".to_string(),
            "Unit Test".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        )
    }

    fn simple_table(rates: Vec<f64>) -> LapseTable {
        let len = rates.len() as u32;
        LapseTable::new_simple(rates, test_metadata(), 1, len).unwrap()
    }

    #[test]
    fn test_prebake_empty_adjustments_returns_identical_rates() {
        let table = simple_table(vec![0.10, 0.08, 0.06, 0.05, 0.04]);
        let prebaked = prebake_lapse_adjustments(&table, &[]).unwrap();

        // Verify base rates are unchanged
        for year in 1..=5 {
            let params = crate::decrement::lapse::LapseLookupParams {
                issue_age: 35,
                policy_year: year,
            };
            let original_rate = table.base_rate(&params).unwrap();
            let prebaked_rate = prebaked.base_rate(&params).unwrap();
            assert!(
                (original_rate - prebaked_rate).abs() < 1e-12,
                "Year {}: expected {}, got {}",
                year,
                original_rate,
                prebaked_rate
            );
        }
    }

    #[test]
    fn test_prebake_single_multiplicative() {
        let table = simple_table(vec![0.10, 0.08, 0.06]);
        let adj = LapseAdjustment::multiplicative("Experience".to_string(), 0.90);
        let prebaked = prebake_lapse_adjustments(&table, &[adj]).unwrap();

        let expected = [0.09, 0.072, 0.054];
        for (i, &exp) in expected.iter().enumerate() {
            let params = crate::decrement::lapse::LapseLookupParams {
                issue_age: 35,
                policy_year: (i + 1) as u32,
            };
            let rate = prebaked.base_rate(&params).unwrap();
            assert!(
                (rate - exp).abs() < 1e-12,
                "Year {}: expected {}, got {}",
                i + 1,
                exp,
                rate
            );
        }
    }

    #[test]
    fn test_prebake_single_additive() {
        let table = simple_table(vec![0.10, 0.08, 0.06]);
        let adj = LapseAdjustment::additive("Flat Extra".to_string(), 0.02);
        let prebaked = prebake_lapse_adjustments(&table, &[adj]).unwrap();

        let expected = [0.12, 0.10, 0.08];
        for (i, &exp) in expected.iter().enumerate() {
            let params = crate::decrement::lapse::LapseLookupParams {
                issue_age: 35,
                policy_year: (i + 1) as u32,
            };
            let rate = prebaked.base_rate(&params).unwrap();
            assert!(
                (rate - exp).abs() < 1e-12,
                "Year {}: expected {}, got {}",
                i + 1,
                exp,
                rate
            );
        }
    }

    #[test]
    fn test_prebake_multiple_adjustments_sequential() {
        let table = simple_table(vec![0.10, 0.08]);
        let adj1 = LapseAdjustment::multiplicative("Experience".to_string(), 0.90);
        let adj2 = LapseAdjustment::additive("Loading".to_string(), 0.01);
        let prebaked = prebake_lapse_adjustments(&table, &[adj1, adj2]).unwrap();

        // Year 1: (0.10 * 0.90) + 0.01 = 0.10
        // Year 2: (0.08 * 0.90) + 0.01 = 0.082
        let expected = [0.10, 0.082];
        for (i, &exp) in expected.iter().enumerate() {
            let params = crate::decrement::lapse::LapseLookupParams {
                issue_age: 35,
                policy_year: (i + 1) as u32,
            };
            let rate = prebaked.base_rate(&params).unwrap();
            assert!(
                (rate - exp).abs() < 1e-12,
                "Year {}: expected {}, got {}",
                i + 1,
                exp,
                rate
            );
        }
    }

    #[test]
    fn test_prebake_conditional_adjustment() {
        let table = simple_table(vec![0.10, 0.08, 0.06, 0.05, 0.04]);
        // Only applies to policy years 1-3
        let conditions =
            crate::decrement::lapse::AdjustmentConditions::new().with_policy_year_range(1, 3);
        let adj = LapseAdjustment::multiplicative("Early Duration".to_string(), 0.50)
            .with_conditions(conditions);
        let prebaked = prebake_lapse_adjustments(&table, &[adj]).unwrap();

        // Years 1-3 halved, years 4-5 unchanged
        let expected = [0.05, 0.04, 0.03, 0.05, 0.04];
        for (i, &exp) in expected.iter().enumerate() {
            let params = crate::decrement::lapse::LapseLookupParams {
                issue_age: 35,
                policy_year: (i + 1) as u32,
            };
            let rate = prebaked.base_rate(&params).unwrap();
            assert!(
                (rate - exp).abs() < 1e-12,
                "Year {}: expected {}, got {}",
                i + 1,
                exp,
                rate
            );
        }
    }

    #[test]
    fn test_prebake_clamps_rates() {
        let table = simple_table(vec![0.95]);
        let adj = LapseAdjustment::additive("Huge Loading".to_string(), 0.20);
        let prebaked = prebake_lapse_adjustments(&table, &[adj]).unwrap();

        let params = crate::decrement::lapse::LapseLookupParams {
            issue_age: 35,
            policy_year: 1,
        };
        let rate = prebaked.base_rate(&params).unwrap();
        assert!(
            (rate - 1.0).abs() < 1e-12,
            "Expected clamped to 1.0, got {}",
            rate
        );
    }

    #[test]
    fn test_prebake_multi_dimensional() {
        let mut rates = HashMap::new();
        rates.insert(LapseKey::simple(1), 0.10);
        rates.insert(LapseKey::simple(2), 0.08);

        let table = LapseTable::new_multi_dimensional(
            rates,
            test_metadata(),
            crate::decrement::core::AgeRange::new(0, 120),
            PolicyYearRange::new(1, 2),
        )
        .unwrap();

        let adj = LapseAdjustment::multiplicative("Experience".to_string(), 0.80);
        let prebaked = prebake_lapse_adjustments(&table, &[adj]).unwrap();

        // Verify via get_base_rate since base_rate() for multi-dimensional
        // needs a full LapseKey
        let key1 = LapseKey::simple(1);
        let key2 = LapseKey::simple(2);
        assert!((prebaked.get_base_rate(&key1).unwrap() - 0.08).abs() < 1e-12);
        assert!((prebaked.get_base_rate(&key2).unwrap() - 0.064).abs() < 1e-12);
    }

    #[test]
    fn test_prebake_dense_rate_table_stays_dense_and_bit_identical_to_hashmap() {
        use crate::common::rate_table::RateTableBuilder;
        use crate::decrement::lapse::{AdjustmentConditions, LapseLookupParams};

        let mut rt = RateTableBuilder::new("Lapse_2D")
            .add_dimension("Issue_Age", 30, 35)
            .add_dimension("Policy_Year", 1, 5)
            .build_with_fill(25.0)
            .unwrap();
        rt.set(&[30, 1], 120.0).unwrap();
        rt.set(&[32, 3], 67.5).unwrap();
        rt.set(&[35, 5], 1200.0).unwrap(); // clamped at 1.0 before adjustment

        let dense = LapseTable::from_rate_table(&rt, "Lapse_2D").unwrap();
        assert!(matches!(
            dense.rates,
            LapseRateStorage::RateTable {
                per_thousand: true,
                ..
            }
        ));

        // Build equivalent MultiDimensional HashMap table for 0-ULP comparison
        let mut map = HashMap::new();
        for ia in 30..=35 {
            for py in 1..=5 {
                let raw = rt.get(&[ia, py]).unwrap();
                map.insert(
                    LapseKey {
                        policy_year: py,
                        issue_age: Some(ia),
                        attained_age: None,
                        product_type: None,
                        face_amount_band: None,
                        premium_mode: None,
                    },
                    (raw / 1000.0).clamp(0.0, 1.0),
                );
            }
        }
        let sparse = LapseTable::new_multi_dimensional(
            map,
            dense.metadata.clone(),
            dense.coverage.0.clone(),
            dense.coverage.1.clone(),
        )
        .unwrap();

        let adj1 = LapseAdjustment::multiplicative("Exp".to_string(), 0.85)
            .with_conditions(AdjustmentConditions::new().with_policy_year_range(1, 3));
        let adj2 = LapseAdjustment::additive("Margin".to_string(), 0.015);
        let margin_adj = LapseAdjustment::multiplicative("VM20".to_string(), 0.90);

        // Chained prebake (mirroring apply_basis_lapse_adjustments -> apply_vm20_lapse_margin)
        let dense_baked = prebake_lapse_adjustments(&dense, &[adj1.clone(), adj2.clone()]).unwrap();
        let dense_baked =
            prebake_lapse_adjustments(&dense_baked, std::slice::from_ref(&margin_adj)).unwrap();
        assert!(matches!(
            dense_baked.rates,
            LapseRateStorage::RateTable {
                per_thousand: false,
                ..
            }
        ));

        let sparse_baked = prebake_lapse_adjustments(&sparse, &[adj1, adj2]).unwrap();
        let sparse_baked = prebake_lapse_adjustments(&sparse_baked, &[margin_adj]).unwrap();

        for ia in 30..=35 {
            for py in 1..=5 {
                let params = LapseLookupParams {
                    issue_age: ia,
                    policy_year: py,
                };
                assert_eq!(
                    dense_baked.base_rate(&params).unwrap().to_bits(),
                    sparse_baked.base_rate(&params).unwrap().to_bits(),
                    "0-ULP mismatch at age={ia}, py={py}"
                );
            }
        }
    }

    #[test]
    fn test_prebake_2d_rate_table_applies_attained_age_range_adjustments() {
        use crate::common::rate_table::RateTableBuilder;
        use crate::decrement::lapse::{AdjustmentConditions, LapseLookupParams};

        let rt = RateTableBuilder::new("Lapse_2D_Age")
            .add_dimension("Issue_Age", 30, 35)
            .add_dimension("Policy_Year", 1, 5)
            .build_with_fill(50.0) // 5% base lapse
            .unwrap();
        let dense = LapseTable::from_rate_table(&rt, "Lapse_2D_Age").unwrap();

        // Attained age 35..=39 gets 2× lapse; younger attained ages stay at 0.05.
        let adj = LapseAdjustment::multiplicative("SeniorLapse".to_string(), 2.0)
            .with_conditions(AdjustmentConditions::new().with_age_range(35, 39));

        let baked = prebake_lapse_adjustments(&dense, &[adj]).unwrap();
        // issue_age=30, policy_year=1 => attained_age=30 (outside 35..=39) => 0.05
        assert!(
            (baked
                .base_rate(&LapseLookupParams {
                    issue_age: 30,
                    policy_year: 1
                })
                .unwrap()
                - 0.05)
                .abs()
                < 1e-12
        );
        // issue_age=32, policy_year=4 => attained_age=35 (inside 35..=39) => 0.10
        assert!(
            (baked
                .base_rate(&LapseLookupParams {
                    issue_age: 32,
                    policy_year: 4
                })
                .unwrap()
                - 0.10)
                .abs()
                < 1e-12
        );
    }
}
