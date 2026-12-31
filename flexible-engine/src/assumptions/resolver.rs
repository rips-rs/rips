//! Assumption resolver — assembles runtime assumption sets directly from
//! [`AssumptionBundle`]s in [`ValuationAssumptionRegistry`].

use std::collections::HashMap;
use std::sync::Arc;

use chrono::NaiveDate;

use super::resolved::*;
use crate::assumption_bundle::{
    AssumptionBundle, build_lapse_table_from_bundle, build_mortality_from_bundle,
};
use crate::valuation_assumptions::ValuationAssumptionRegistry;
use actuarial_math::common::rate_table::RateTableRegistry;
use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::mortality::MortalityAssumptionSet;

/// Bound on cached tables inside one [`AssumptionResolver`] so a long-lived
/// warm worker (`rips-engine serve-jobs`) cannot grow without limit across
/// pathological parameter sweeps.
const MAX_CACHED_TABLES: usize = 512;

/// Assembles complete assumption sets from the bundle registry.
///
/// One resolver serves every product group in a run (and can be retained
/// across runs in a warm worker for the same data directory), and a resolved
/// table is shared (`Arc`) across the groups whose inputs to it are the same.
pub struct AssumptionResolver {
    registry: Option<Arc<ValuationAssumptionRegistry>>,
    /// Keyed by the mortality table name, the categorical labels the table
    /// set actually selects on (a non-categorical set ignores the group's
    /// characteristics, so they are left out of the key), and the bundle's
    /// mortality adjustments, X-factor, adjustment order, and improvement scale.
    mortality_cache: HashMap<String, Arc<ResolvedMortality>>,
    /// Keyed identically to `mortality_cache` for variant inner-loop
    /// `MortalityAssumptionSet` lookups across affinity groups and warm runs.
    mortality_set_cache: HashMap<String, Arc<MortalityAssumptionSet>>,
    /// Keyed by the lapse table name plus the bundle's declared
    /// `behavior.lapse.base.adjustments`.
    lapse_cache: HashMap<String, Arc<ResolvedLapse>>,
}

impl AssumptionResolver {
    /// Create a resolver over the assumption bundle registry.
    ///
    /// A bundle section that names a component has it resolved when the bundle
    /// loads (`AssumptionBundle::resolve_components`), so what reaches here is
    /// always a fully-stated bundle.
    pub fn new(registry: Option<ValuationAssumptionRegistry>) -> Self {
        Self {
            registry: registry.map(Arc::new),
            mortality_cache: HashMap::new(),
            mortality_set_cache: HashMap::new(),
            lapse_cache: HashMap::new(),
        }
    }

    /// Create a resolver sharing an existing `Arc<ValuationAssumptionRegistry>`
    /// without deep-cloning the registry.
    pub fn with_shared_registry(registry: Arc<ValuationAssumptionRegistry>) -> Self {
        Self {
            registry: Some(registry),
            mortality_cache: HashMap::new(),
            mortality_set_cache: HashMap::new(),
            lapse_cache: HashMap::new(),
        }
    }

    /// Current entry counts across `(mortality_cache, lapse_cache, mortality_set_cache)`.
    pub fn cache_counts(&self) -> (usize, usize, usize) {
        (
            self.mortality_cache.len(),
            self.lapse_cache.len(),
            self.mortality_set_cache.len(),
        )
    }

    fn mortality_cache_key(
        bundle: &AssumptionBundle,
        characteristics: &HashMap<String, String>,
        rate_tables: &RateTableRegistry,
    ) -> String {
        let labels: Vec<String> = rate_tables
            .get_set(&bundle.mortality.table)
            .map(|set| {
                set.categorical_names()
                    .iter()
                    .map(|dim| {
                        let value = characteristics.get(dim).map_or("", String::as_str);
                        format!("{dim}={value}")
                    })
                    .collect()
            })
            .unwrap_or_default();
        let improvement_labels: Vec<String> = bundle
            .mortality
            .improvement
            .as_ref()
            .and_then(|cfg| rate_tables.get_set(&cfg.scale))
            .map(|set| {
                set.categorical_names()
                    .iter()
                    .map(|dim| {
                        let value = characteristics.get(dim).map_or("", String::as_str);
                        format!("{dim}={value}")
                    })
                    .collect()
            })
            .unwrap_or_default();
        format!(
            "{}|{labels:?}|{:?}|{:?}|{:?}|{:?}|{improvement_labels:?}",
            bundle.mortality.table,
            bundle.mortality.adjustments,
            bundle.mortality.x_factor,
            bundle.mortality.adjustment_order,
            bundle.mortality.improvement,
        )
    }

    /// Resolve a shared `Arc<MortalityAssumptionSet>` for an inner-loop
    /// demographic variant, reusing any cached set built for the same inputs.
    pub fn resolve_mortality_set(
        &mut self,
        bundle: &AssumptionBundle,
        characteristics: &HashMap<String, String>,
        rate_tables: &RateTableRegistry,
    ) -> ActuarialResult<Arc<MortalityAssumptionSet>> {
        let key = Self::mortality_cache_key(bundle, characteristics, rate_tables);
        if let Some(shared) = self.mortality_set_cache.get(&key) {
            return Ok(Arc::clone(shared));
        }
        let built = if let Some(resolved) = self.mortality_cache.get(&key) {
            Arc::new(resolved.mortality_set.clone())
        } else {
            Arc::new(build_mortality_from_bundle(
                bundle,
                rate_tables,
                characteristics,
            )?)
        };
        if self.mortality_set_cache.len() >= MAX_CACHED_TABLES {
            self.mortality_set_cache.clear();
        }
        self.mortality_set_cache.insert(key, Arc::clone(&built));
        Ok(built)
    }

    /// Resolve one (bundle id, basis) to assembled assumptions.
    ///
    /// `set_name` is a bundle id addressed per `(product, basis)`.
    pub fn resolve(
        &mut self,
        set_name: &str,
        basis_name: &str,
        issue_date: NaiveDate,
        characteristics: &HashMap<String, String>,
        rate_tables: &RateTableRegistry,
    ) -> ActuarialResult<AssembledAssumptions> {
        let bundle = self
            .registry
            .as_ref()
            .and_then(|reg| reg.resolve_bundle(set_name, issue_date).cloned());
        if let Some(bundle) = bundle {
            return self.resolve_from_bundle(&bundle, characteristics, rate_tables);
        }

        Err(ActuarialError::Validation(format!(
            "No assumptions found for set='{}', basis='{}', date={}",
            set_name, basis_name, issue_date
        )))
    }

    /// Resolve directly from an [`AssumptionBundle`], caching resolved
    /// mortality and lapse tables by their effective inputs.
    pub fn resolve_from_bundle(
        &mut self,
        bundle: &AssumptionBundle,
        characteristics: &HashMap<String, String>,
        rate_tables: &RateTableRegistry,
    ) -> ActuarialResult<AssembledAssumptions> {
        let mortality_key = Self::mortality_cache_key(bundle, characteristics, rate_tables);
        let mortality = if let Some(shared) = self.mortality_cache.get(&mortality_key) {
            Arc::clone(shared)
        } else {
            let mortality_set = build_mortality_from_bundle(bundle, rate_tables, characteristics)?;
            let resolved = Arc::new(ResolvedMortality {
                name: bundle.mortality.table.clone(),
                mortality_set,
            });
            if self.mortality_cache.len() >= MAX_CACHED_TABLES {
                self.mortality_cache.clear();
            }
            self.mortality_cache
                .insert(mortality_key, Arc::clone(&resolved));
            resolved
        };

        let lapse = if let Some(ref base) = bundle.behavior.lapse.base {
            let cache_key = format!("{}|{:?}", base.table, base.adjustments);
            if let Some(shared) = self.lapse_cache.get(&cache_key) {
                Some(Arc::clone(shared))
            } else {
                let lapse_table = build_lapse_table_from_bundle(bundle, rate_tables)?
                    .expect("bundle has behavior.lapse.base");
                let resolved = Arc::new(ResolvedLapse {
                    name: base.table.clone(),
                    lapse_table,
                    multiplier: 1.0,
                });
                if self.lapse_cache.len() >= MAX_CACHED_TABLES {
                    self.lapse_cache.clear();
                }
                self.lapse_cache.insert(cache_key, Arc::clone(&resolved));
                Some(resolved)
            }
        } else {
            None
        };

        Ok(self.assemble_bundle(bundle, mortality, lapse))
    }

    /// Assemble the rest of [`AssembledAssumptions`] from a bundle after
    /// mortality and lapse are resolved.
    fn assemble_bundle(
        &self,
        bundle: &AssumptionBundle,
        mortality: Arc<ResolvedMortality>,
        lapse: Option<Arc<ResolvedLapse>>,
    ) -> AssembledAssumptions {
        let discount_rate = bundle.discount_rate();
        let credited_rate = discount_rate;

        let expenses = (!bundle.expenses.categories.is_empty()).then(|| {
            ResolvedExpenses::new(
                format!("{}#expenses", bundle.mortality.table),
                bundle.inflation.clone(),
                bundle.expenses.categories.clone(),
            )
        });

        AssembledAssumptions {
            commissions: bundle.commissions.categories.clone(),
            mortality,
            lapse,
            expenses,
            credited_rate,
            discount_rate,
            discount_source: bundle.discount.as_constant_discount_source(),
            discount_derive: bundle.discount.as_derive_params(),
            max_months: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::valuation_assumptions::{AdjustmentTypeConfig, MortalityAdjustmentConfig};
    use actuarial_math::common::RateTableBuilder;
    use actuarial_math::decrement::StaticAssumption;

    fn registry() -> RateTableRegistry {
        use actuarial_math::common::rate_table::RateTableSet;
        let mort = RateTableBuilder::new("mort")
            .add_dimension("Issue_Age", 30, 30)
            .add_dimension("Duration", 1, 1)
            .build(vec![0.010])
            .unwrap();
        let lapse = RateTableBuilder::new("lapse")
            .add_dimension("Issue_Age", 30, 30)
            .add_dimension("Policy_Year", 1, 1)
            .build(vec![100.0])
            .unwrap();
        // A set that selects on Gender: two physical tables behind one name.
        let mut by_gender = RateTableSet::new("mort_by_gender", vec!["Gender".to_string()]);
        for (g, q) in [("M", 0.012), ("F", 0.008)] {
            let t = RateTableBuilder::new(format!("mort_by_gender_{g}"))
                .add_dimension("Issue_Age", 30, 30)
                .add_dimension("Duration", 1, 1)
                .build(vec![q])
                .unwrap();
            by_gender.insert(vec![g.to_string()], t);
        }
        let mut r = RateTableRegistry::new();
        r.add_table(mort);
        r.add_table(lapse);
        r.insert("mort_by_gender", by_gender);
        r
    }

    fn chars(gender: &str, class: &str) -> HashMap<String, String> {
        HashMap::from([
            ("Gender".to_string(), gender.to_string()),
            ("Risk_Class".to_string(), class.to_string()),
        ])
    }

    fn bundle(adjustments: Vec<MortalityAdjustmentConfig>) -> AssumptionBundle {
        let mut b = AssumptionBundle::from_toml(
            r#"
bundle_id       = "test_bundle"
effective_start = "2025-01-01"
[discount]
rate = 0.04
[inflation]
mode = "Flat"
rate = 0.0
[mortality]
table = "mort"
[behavior.lapse.base]
table = "lapse"
"#,
        )
        .expect("test bundle parses");
        b.behavior.lapse.base.as_mut().unwrap().adjustments = adjustments;
        b
    }

    /// The mortality cache keys on what the table set actually selects on.
    /// A plain table is shared by every group whatever its characteristics;
    /// a set keyed by Gender is shared across risk classes and split across
    /// genders.
    #[test]
    fn mortality_is_shared_exactly_where_the_table_set_ignores_the_difference() {
        use actuarial_math::mortality::MortalityLookupParams;
        let rt = registry();
        let mut resolver = AssumptionResolver::new(None);

        let plain = bundle(vec![]);
        let m1 = resolver
            .resolve_from_bundle(&plain, &chars("M", "NS"), &rt)
            .unwrap()
            .mortality;
        let f1 = resolver
            .resolve_from_bundle(&plain, &chars("F", "SM"), &rt)
            .unwrap()
            .mortality;
        assert!(
            Arc::ptr_eq(&m1, &f1),
            "a non-categorical table is one table for everyone"
        );

        let mut by_gender = bundle(vec![]);
        by_gender.mortality.table = "mort_by_gender".to_string();
        let m_ns = resolver
            .resolve_from_bundle(&by_gender, &chars("M", "NS"), &rt)
            .unwrap()
            .mortality;
        let m_sm = resolver
            .resolve_from_bundle(&by_gender, &chars("M", "SM"), &rt)
            .unwrap()
            .mortality;
        let f_ns = resolver
            .resolve_from_bundle(&by_gender, &chars("F", "NS"), &rt)
            .unwrap()
            .mortality;
        assert!(
            Arc::ptr_eq(&m_ns, &m_sm),
            "risk class is not a dimension of this set"
        );
        assert!(
            !Arc::ptr_eq(&m_ns, &f_ns),
            "gender is, so the tables differ"
        );
        let q = |m: &Arc<ResolvedMortality>| {
            m.mortality_set
                .base_table
                .base_rate(&MortalityLookupParams::new(30, 1))
                .unwrap()
        };
        assert!((q(&m_ns) - 0.012).abs() < 1e-12);
        assert!((q(&f_ns) - 0.008).abs() < 1e-12);
    }

    /// Two product groups naming the same lapse table with the same
    /// adjustments share ONE resolved table; a different adjustment set gets
    /// its own. Pinned by pointer identity, which is what saves the memory.
    #[test]
    fn same_lapse_table_and_adjustments_resolve_to_one_shared_table() {
        let rt = registry();
        let chars = HashMap::new();
        let mut resolver = AssumptionResolver::new(None);

        let a = resolver
            .resolve_from_bundle(&bundle(vec![]), &chars, &rt)
            .unwrap();
        let b = resolver
            .resolve_from_bundle(&bundle(vec![]), &chars, &rt)
            .unwrap();
        let (a, b) = (a.lapse.unwrap(), b.lapse.unwrap());
        assert!(
            Arc::ptr_eq(&a, &b),
            "second group must reuse the first's table"
        );

        let margin = MortalityAdjustmentConfig {
            name: "margin".to_string(),
            adj_type: AdjustmentTypeConfig::OverallFactor,
            value: Some(0.85),
            ranges: None,
            offsets: None,
            factors: None,
        };
        let c = resolver
            .resolve_from_bundle(&bundle(vec![margin]), &chars, &rt)
            .unwrap()
            .lapse
            .unwrap();
        assert!(!Arc::ptr_eq(&a, &c), "different adjustments must not share");
        let params = actuarial_math::decrement::lapse::LapseLookupParams {
            issue_age: 30,
            policy_year: 1,
        };
        assert!((a.lapse_table.base_rate(&params).unwrap() - 0.10).abs() < 1e-12);
        assert!((c.lapse_table.base_rate(&params).unwrap() - 0.085).abs() < 1e-12);
    }

    #[test]
    fn mortality_cache_distinguishes_improvement_and_scale_categoricals() {
        use crate::valuation_assumptions::ImprovementConfig;
        use actuarial_math::common::rate_table::RateTableSet;

        let mut rt = registry();
        // Add a 1D improvement scale and a Gender-categorical improvement scale.
        let scale_1d = RateTableBuilder::new("scale_g2")
            .add_dimension("Age", 20, 40)
            .build_with_fill(0.015)
            .unwrap();
        rt.add_table(scale_1d);

        let mut scale_by_gender = RateTableSet::new("mp_gender", vec!["Gender".to_string()]);
        for (g, imp) in [("M", 0.010), ("F", 0.020)] {
            let t = RateTableBuilder::new(format!("mp_gender_{g}"))
                .add_dimension("Age", 20, 40)
                .build_with_fill(imp)
                .unwrap();
            scale_by_gender.insert(vec![g.to_string()], t);
        }
        rt.insert("mp_gender", scale_by_gender);

        let mut resolver = AssumptionResolver::new(None);
        let no_imp = bundle(vec![]);
        let mut with_imp = bundle(vec![]);
        with_imp.mortality.improvement = Some(ImprovementConfig {
            scale: "scale_g2".to_string(),
            base_year: 2020,
        });

        let r_none = resolver
            .resolve_from_bundle(&no_imp, &chars("M", "NS"), &rt)
            .unwrap()
            .mortality;
        let r_imp = resolver
            .resolve_from_bundle(&with_imp, &chars("M", "NS"), &rt)
            .unwrap()
            .mortality;
        assert!(r_none.mortality_set.improvement.is_none());
        assert!(r_imp.mortality_set.improvement.is_some());

        // Unisex base mortality table ("mort") paired with a Gender-split improvement scale
        // must not share cached mortality across M vs F!
        let mut gender_imp = bundle(vec![]);
        gender_imp.mortality.improvement = Some(ImprovementConfig {
            scale: "mp_gender".to_string(),
            base_year: 2020,
        });
        let r_m = resolver
            .resolve_from_bundle(&gender_imp, &chars("M", "NS"), &rt)
            .unwrap()
            .mortality;
        let r_f = resolver
            .resolve_from_bundle(&gender_imp, &chars("F", "NS"), &rt)
            .unwrap()
            .mortality;
        assert!(!Arc::ptr_eq(&r_m, &r_f));
        let f_m = r_m
            .mortality_set
            .improvement
            .as_ref()
            .unwrap()
            .factor(30, 2025);
        let f_f = r_f
            .mortality_set
            .improvement
            .as_ref()
            .unwrap()
            .factor(30, 2025);
        assert!((f_m - (1.0 - 0.010_f64).powi(5)).abs() < 1e-12);
        assert!((f_f - (1.0 - 0.020_f64).powi(5)).abs() < 1e-12);
    }

    #[test]
    fn resolve_mortality_set_caches_across_calls_and_respects_characteristics() {
        let rt = registry();
        let mut resolver = AssumptionResolver::new(None);

        let b = bundle(vec![]);
        let s_m1 = resolver
            .resolve_mortality_set(&b, &chars("M", "NS"), &rt)
            .unwrap();
        let s_m2 = resolver
            .resolve_mortality_set(&b, &chars("M", "NS"), &rt)
            .unwrap();
        assert!(Arc::ptr_eq(&s_m1, &s_m2));

        let mut split = bundle(vec![]);
        split.mortality.table = "mort_by_gender".to_string();
        let split_m = resolver
            .resolve_mortality_set(&split, &chars("M", "NS"), &rt)
            .unwrap();
        let split_f = resolver
            .resolve_mortality_set(&split, &chars("F", "NS"), &rt)
            .unwrap();
        assert!(!Arc::ptr_eq(&split_m, &split_f));
        assert_eq!(resolver.cache_counts().2, 3);
    }
}
