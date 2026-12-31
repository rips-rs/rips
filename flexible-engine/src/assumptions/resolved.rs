//! Resolved (runtime) assumption types.
//!
//! These are the concrete, pre-computed assumption objects produced by
//! the resolver. `Arc`-wrapped for sharing across blocks that use the
//! same underlying component.

use std::sync::{Arc, OnceLock};

use actuarial_math::decrement::LapseTable;
use actuarial_math::error::ActuarialResult;
use actuarial_math::interest::DiscountSource;
use actuarial_math::mortality::MortalityAssumptionSet;

use super::components::ExpenseComponentConfig;
use crate::assumption_bundle::InflationConfig;

/// A fully resolved mortality component, ready for projection use.
#[derive(Debug, Clone)]
pub struct ResolvedMortality {
    /// Component name (for diagnostics and audit trail).
    pub name: String,
    /// The pre-computed mortality table with all adjustments applied.
    pub mortality_set: MortalityAssumptionSet,
}

/// A fully resolved lapse component.
#[derive(Debug, Clone)]
pub struct ResolvedLapse {
    /// Component name.
    pub name: String,
    /// The lapse table (rates already loaded from CSV).
    pub lapse_table: LapseTable,
    /// Scalar multiplier applied to all rates.
    pub multiplier: f64,
}

/// Default precomputed horizon for cached cumulative expense inflation factors
/// (100 years, matching the maximum policy horizon; months past this fall back
/// to [`crate::expenses::inflation_factor`]).
const PRECOMPUTED_INFLATION_MONTHS: usize = 1200;

/// Resolved expense assumptions.
#[derive(Debug)]
pub struct ResolvedExpenses {
    pub name: String,
    /// Inflation applied to dollar-basis columns.
    pub inflation: InflationConfig,
    /// Expense categories — one per bucket, each resolving to its own amount
    /// and carrying its own per-category adjustments.
    pub categories: Vec<crate::expense_category::ExpenseCategory>,
    /// Lazily initialized cumulative monthly inflation lookup table (for `Flat`
    /// and `Vector` modes). Empty inner `Vec` encodes constant `1.0`; `None`
    /// falls back to [`crate::expenses::inflation_factor`] (e.g. `Scenario` or
    /// invalid config). Initialized on first lookup so test fixtures that
    /// tweak `inflation` right after construction see the updated config.
    #[doc(hidden)]
    pub inflation_cache: OnceLock<Option<Arc<Vec<f64>>>>,
    /// Lazily initialized per-category uniform adjustment factors (matching
    /// `self.categories` positionally). `None` when any category carries an
    /// invalid adjustment so callers fall back to `monthly_amount` and surface
    /// the exact validation error.
    #[doc(hidden)]
    pub category_adj_cache: OnceLock<Option<Arc<Vec<f64>>>>,
    /// Lazily initialized flag indicating whether any category uses an
    /// issue-anchored inflating column.
    #[doc(hidden)]
    pub issue_inflation_cache: OnceLock<bool>,
    /// Lazily initialized sorted category schema shared across months.
    #[doc(hidden)]
    pub category_schema_cache: OnceLock<Option<Arc<crate::category_map::CategorySchema>>>,
}

impl Clone for ResolvedExpenses {
    fn clone(&self) -> Self {
        let cache = OnceLock::new();
        if let Some(cached) = self.inflation_cache.get() {
            let _ = cache.set(cached.clone());
        }
        let adj_cache = OnceLock::new();
        if let Some(cached) = self.category_adj_cache.get() {
            let _ = adj_cache.set(cached.clone());
        }
        let issue_cache = OnceLock::new();
        if let Some(&cached) = self.issue_inflation_cache.get() {
            let _ = issue_cache.set(cached);
        }
        let schema_cache = OnceLock::new();
        if let Some(cached) = self.category_schema_cache.get() {
            let _ = schema_cache.set(cached.clone());
        }
        Self {
            name: self.name.clone(),
            inflation: self.inflation.clone(),
            categories: self.categories.clone(),
            inflation_cache: cache,
            category_adj_cache: adj_cache,
            issue_inflation_cache: issue_cache,
            category_schema_cache: schema_cache,
        }
    }
}

impl ResolvedExpenses {
    /// Construct resolved expenses with uninitialized lookup caches.
    pub fn new(
        name: String,
        inflation: InflationConfig,
        categories: Vec<crate::expense_category::ExpenseCategory>,
    ) -> Self {
        Self {
            name,
            inflation,
            categories,
            inflation_cache: OnceLock::new(),
            category_adj_cache: OnceLock::new(),
            issue_inflation_cache: OnceLock::new(),
            category_schema_cache: OnceLock::new(),
        }
    }

    /// Cached sorted category-name schema for `self.categories`. Returns `None`
    /// when `self.categories` is empty.
    #[inline]
    pub fn category_schema(&self) -> Option<&Arc<crate::category_map::CategorySchema>> {
        self.category_schema_cache
            .get_or_init(|| {
                if self.categories.is_empty() {
                    None
                } else {
                    Some(crate::category_map::CategorySchema::from_names(
                        self.categories.iter().map(|c| &c.name),
                    ))
                }
            })
            .as_ref()
    }

    /// Cached check for whether any category uses an issue-anchored inflating
    /// column (avoids rescanning `self.categories` every policy-month).
    #[inline]
    pub fn has_issue_inflation(&self) -> bool {
        *self.issue_inflation_cache.get_or_init(|| {
            self.categories
                .iter()
                .any(|c| c.columns.has_issue_inflation())
        })
    }

    /// Borrow the precomputed per-category uniform adjustment factors once per
    /// booking call. Returns `None` if any category has invalid adjustments so
    /// callers fall back to `ExpenseCategory::monthly_amount` and surface the
    /// exact validation error.
    #[inline]
    pub fn category_adjustment_factors(&self) -> Option<&[f64]> {
        self.category_adj_cache
            .get_or_init(|| {
                let mut factors = Vec::with_capacity(self.categories.len());
                for cat in &self.categories {
                    let f = if cat.adjustments.is_empty() {
                        1.0
                    } else {
                        crate::expenses::uniform_adjustment_factor(&cat.adjustments, &cat.name)
                            .ok()?
                    };
                    factors.push(f);
                }
                Some(Arc::new(factors))
            })
            .as_deref()
            .map(Vec::as_slice)
    }

    /// O(1) lookup of the precomputed uniform adjustment factor for
    /// `self.categories[idx]`. Returns `None` if any category has invalid
    /// adjustments or `idx` is out of bounds (caller falls back to
    /// `ExpenseCategory::monthly_amount` to surface the validation error).
    #[inline]
    pub fn category_adjustment_factor(&self, idx: usize) -> Option<f64> {
        self.category_adjustment_factors()
            .and_then(|v| v.get(idx).copied())
    }

    /// O(1) lookup of the cumulative inflation factor at 1-based `month` for
    /// `Flat` and `Vector` modes (falls back to
    /// [`crate::expenses::inflation_factor`] for `Scenario`, invalid configs,
    /// or months beyond the precomputed table).
    #[inline]
    pub fn inflation_factor_at(&self, month: u32) -> ActuarialResult<f64> {
        let cached = self.inflation_cache.get_or_init(|| {
            crate::expenses::precompute_inflation_table(
                &self.inflation,
                PRECOMPUTED_INFLATION_MONTHS,
            )
            .map(Arc::new)
        });
        if let Some(table) = cached {
            if table.is_empty() {
                return Ok(1.0);
            }
            let elapsed = month.saturating_sub(1) as usize;
            if let Some(&f) = table.get(elapsed) {
                return Ok(f);
            }
        }
        crate::expenses::inflation_factor(&self.inflation, month)
    }
}

impl From<&ExpenseComponentConfig> for ResolvedExpenses {
    fn from(config: &ExpenseComponentConfig) -> Self {
        Self::new(
            config.name.clone(),
            crate::assumption_bundle::InflationConfig {
                mode: crate::assumption_bundle::InflationMode::Flat,
                base_date: None,
                rate: Some(0.0),
                vector: None,
                vector_frequency: crate::assumption_bundle::Frequency::default(),
                scenario_index: None,
                real_rate: None,
                margin: None,
                rationale: String::new(),
            },
            config.body.categories.clone(),
        )
    }
}

/// A complete assembled assumption set for one (product, basis, characteristics) combination.
///
/// Components are `Arc`-wrapped so that blocks sharing the same underlying
/// mortality or lapse component share a single in-memory copy.
#[derive(Debug, Clone)]
pub struct AssembledAssumptions {
    /// Mortality component (always required).
    pub mortality: Arc<ResolvedMortality>,
    /// Lapse component (optional — omitted for statutory reserves).
    pub lapse: Option<Arc<ResolvedLapse>>,
    /// Expense component (optional).
    pub expenses: Option<ResolvedExpenses>,
    /// Commission categories for this (product, basis).
    pub commissions: Vec<crate::commission_category::CommissionCategory>,
    /// Annual credited rate.
    pub credited_rate: f64,
    /// Annual discount rate (scalar; commutation path and flat fallback).
    pub discount_rate: f64,
    /// Optional spot-rate curve for cash-flow prospective discounting, carried
    /// from the basis's `DiscountSpec` (spot-rate-discount feature). `None` =>
    /// flat discounting at `discount_rate`. Propagated to
    /// `FlexibleAssumptions::discount_source` by `to_flexible_assumptions`.
    pub discount_source: Option<DiscountSource>,
    /// Mode 3 derive-from-yield parameters carried from the basis's
    /// `DiscountSpec`. Propagated to `FlexibleAssumptions::discount_derive`.
    pub discount_derive: Option<crate::discount_spec::DiscountDeriveParams>,
    /// Maximum projection months.
    pub max_months: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assumption_bundle::{ExpenseAdjustmentConfig, InflationMode};
    use crate::expense_category::{ColumnSpec, ColumnSpecs, ExpenseCategory, InflationAnchor};

    #[test]
    fn resolved_expenses_caches_and_invalid_fallback() {
        let cat = |name: &str, deferrable, anchor, adjustments| ExpenseCategory {
            name: name.into(),
            deferrable,
            adjustments,
            columns: ColumnSpecs {
                per_policy: ColumnSpec {
                    inflate: true,
                    anchor,
                    stated: None,
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let inf = InflationConfig {
            mode: InflationMode::Flat,
            rate: Some(0.03),
            base_date: None,
            vector: None,
            vector_frequency: Default::default(),
            scenario_index: None,
            real_rate: None,
            margin: None,
            rationale: String::new(),
        };
        let issue = ResolvedExpenses::new(
            "i".into(),
            inf.clone(),
            vec![
                cat("maintenance", false, InflationAnchor::Calendar, vec![]),
                cat("acquisition", true, InflationAnchor::Issue, vec![]),
            ],
        );
        let sc = issue.category_schema().unwrap();
        assert!(issue.has_issue_inflation() && sc.names().len() == 2);
        assert_eq!(sc.names()[0].as_ref(), "acquisition");
        let cl = issue.clone();
        assert_eq!(cl.issue_inflation_cache.get(), Some(&true));
        assert!(cl.category_schema_cache.get().is_some());
        assert_eq!(cl.category_adjustment_factors(), Some(&[1.0, 1.0][..]));
        let cal = ResolvedExpenses::new(
            "c".into(),
            inf.clone(),
            vec![cat("m", false, InflationAnchor::Calendar, vec![])],
        );
        assert!(!cal.has_issue_inflation());
        assert_eq!(cal.clone().issue_inflation_cache.get(), Some(&false));
        let bad_adj = ExpenseAdjustmentConfig {
            name: "x".into(),
            adj_type: crate::valuation_assumptions::AdjustmentTypeConfig::AdditiveConstant,
            value: Some(10.0),
            applies_to: Default::default(),
            rationale: String::new(),
        };
        let bad = ResolvedExpenses::new(
            "b".into(),
            inf,
            vec![cat("m", false, InflationAnchor::Calendar, vec![bad_adj])],
        );
        assert_eq!(bad.category_adjustment_factors(), None);
        assert_eq!(bad.category_adjustment_factor(0), None);
        assert_eq!(bad.clone().category_adjustment_factors(), None);
    }
}
