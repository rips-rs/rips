//! Lapse table management and calculation system
//!
//! Provides comprehensive support for multi-dimensional lapse tables varying by
//! policy year, issue age, attained age, product type, and face amount bands.
//!
//! # Overview
//!
//! This module supports both simple duration-based lapse rates and complex
//! multi-dimensional lookups. It integrates with the two-tier assumption
//! architecture defined in the core module.
//!
//! # Storage Types
//!
//! - `LapseRateStorage::Simple(Vec<f64>)` - Simple policy year-based rates
//! - `LapseRateStorage::RateTable { .. }` - Dense 2D `Issue_Age × Policy_Year` table
//! - `LapseRateStorage::MultiDimensional(HashMap<LapseKey, f64>)` - Complex lookups
//!
//! # Example
//!
//! ```rust,ignore
//! use actuarial_math::decrement::lapse::{LapseTable, LapseMetadata, LapseBasis, LapseLookupParams};
//!
//! let metadata = LapseMetadata::new(
//!     "Company_Lapse_2024".to_string(),
//!     "Company Experience Study".to_string(),
//!     "1.0".to_string(),
//!     LapseBasis::HealthyLife,
//! );
//!
//! let rates = vec![0.10, 0.08, 0.06, 0.05, 0.04];
//! let table = LapseTable::new_simple(rates, metadata, 1, 5)?;
//!
//! let params = LapseLookupParams {
//!     issue_age: 35,
//!     policy_year: 3,
//! };
//! let rate = table.base_rate(&params);
//! ```

use crate::common::rate_table::RateTable;
use crate::decrement::core::{
    AgeRange, Decrement, DecrementContext, DecrementMetadata, DecrementType, PolicyYearRange,
    StaticAssumption,
};
use crate::decrement::error::{DecrementError, DecrementResult};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

/// Lookup parameters for lapse rate queries
///
/// Lapse tables use (issue_age, policy_year) indexing for consistency with mortality.
/// Lapse behavior can vary by issue age (someone buying at 25 vs 55 may have different
/// lapse propensity).
///
/// # Design Note - Two-Tier Architecture
///
/// **Tier 1 (Static - Pre-build):**
/// Build separate tables for each dimension combination:
/// - Product type (Term, Whole Life, Universal Life)
/// - Face amount band (Small, Medium, Large)
/// - Premium mode (Annual, Monthly, Quarterly)
/// - Distribution channel (Agent, Broker, Direct)
///
/// **Tier 2 (Dynamic - Runtime):**
/// For path-dependent adjustments (if needed):
/// - Fund performance (in-the-money reduces lapse)
/// - Market conditions (equity shocks increase lapse)
/// - Surrender charges (grading off increases lapse)
///
/// # Example
/// ```rust,ignore
/// use actuarial_math::decrement::lapse::LapseLookupParams;
///
/// // Simple lookup after pre-building dimension-specific table
/// let params = LapseLookupParams {
///     issue_age: 35,
///     policy_year: 10,
/// };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LapseLookupParams {
    /// Issue age of the policy
    pub issue_age: u32,

    /// Policy year (years since policy issue, starting at 1)
    pub policy_year: u32,
}

/// Main lapse table structure supporting multi-dimensional lapse rates
#[derive(Debug, Clone)]
pub struct LapseTable {
    /// Multi-dimensional lapse rates storage
    pub rates: LapseRateStorage,
    /// Metadata about the lapse assumptions
    pub metadata: LapseMetadata,
    /// Adjustment factors for company experience
    pub adjustments: Vec<LapseAdjustment>,
    /// Age and policy year coverage ranges
    pub coverage: (AgeRange, PolicyYearRange),
    /// Whether this table has already warned that it is holding its last
    /// tabulated rate flat (see [`LapseTable::holds_flat_at`]).
    pub held_flat_notice: HeldFlatNotice,
}

/// Remembers whether a [`LapseTable`] has logged its held-flat warning, so
/// each loaded table warns once rather than on every lookup. A clone starts
/// fresh, so a table copied into a new run warns again in that run.
#[derive(Debug, Default)]
pub struct HeldFlatNotice(AtomicBool);

impl Clone for HeldFlatNotice {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl LapseTable {
    /// Create a new lapse table with simple policy year-based rates
    pub fn new_simple(
        rates: Vec<f64>,
        metadata: LapseMetadata,
        min_policy_year: u32,
        max_policy_year: u32,
    ) -> DecrementResult<Self> {
        if rates.is_empty() {
            return Err(DecrementError::ValidationError {
                component: "LapseTable".to_string(),
                reason: "Rates vector cannot be empty".to_string(),
            });
        }

        let expected_length = (max_policy_year - min_policy_year + 1) as usize;
        if rates.len() != expected_length {
            return Err(DecrementError::ValidationError {
                component: "LapseTable".to_string(),
                reason: format!(
                    "Rates vector length {} does not match expected length {} for policy year range {}-{}",
                    rates.len(),
                    expected_length,
                    min_policy_year,
                    max_policy_year
                ),
            });
        }

        // Validate rate bounds
        for (i, &rate) in rates.iter().enumerate() {
            if !(0.0..=1.0).contains(&rate) {
                return Err(DecrementError::InvalidRate {
                    decrement_type: DecrementType::Lapse,
                    attained_age: None, // Not applicable for simple rates
                    policy_year: Some(min_policy_year + i as u32),
                    rate,
                    reason: "Lapse rate must be between 0.0 and 1.0".to_string(),
                });
            }
        }

        Ok(Self {
            rates: LapseRateStorage::Simple(rates),
            metadata,
            adjustments: Vec::new(),
            coverage: (
                AgeRange::new(0, 120), // Default wide age range
                PolicyYearRange::new(min_policy_year, max_policy_year),
            ),
            held_flat_notice: HeldFlatNotice::default(),
        })
    }

    /// Create a new lapse table with multi-dimensional rates
    pub fn new_multi_dimensional(
        rates: HashMap<LapseKey, f64>,
        metadata: LapseMetadata,
        age_range: AgeRange,
        policy_year_range: PolicyYearRange,
    ) -> DecrementResult<Self> {
        if rates.is_empty() {
            return Err(DecrementError::ValidationError {
                component: "LapseTable".to_string(),
                reason: "Rates map cannot be empty".to_string(),
            });
        }

        // Validate all rates are within bounds
        for (key, &rate) in &rates {
            if !(0.0..=1.0).contains(&rate) {
                return Err(DecrementError::InvalidRate {
                    decrement_type: DecrementType::Lapse,
                    attained_age: key.attained_age,
                    policy_year: Some(key.policy_year),
                    rate,
                    reason: "Lapse rate must be between 0.0 and 1.0".to_string(),
                });
            }
        }

        Ok(Self {
            rates: LapseRateStorage::MultiDimensional(rates),
            metadata,
            adjustments: Vec::new(),
            coverage: (age_range, policy_year_range),
            held_flat_notice: HeldFlatNotice::default(),
        })
    }

    /// Create a lapse table from a `RateTable` loaded via the CSV pipeline.
    ///
    /// The `RateTable` must have exactly 2 dimensions: `Issue_Age` and `Policy_Year`.
    /// Rates are interpreted as per-1000 values (consistent with COI convention)
    /// and divided by 1000 for storage as probabilities.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let registry = RateTableRegistry::from_directory("data/")?;
    /// let lapse_rt = registry.resolve_single("lapse")?;
    /// let lapse_table = LapseTable::from_rate_table(lapse_rt, "Lapse_2024")?;
    /// ```
    pub fn from_rate_table(rate_table: &RateTable, name: &str) -> DecrementResult<Self> {
        let dims = rate_table.dimensions();
        if dims.len() != 2 {
            return Err(DecrementError::ValidationError {
                component: "LapseTable::from_rate_table".to_string(),
                reason: format!(
                    "Expected 2 dimensions (Issue_Age, Policy_Year), got {}",
                    dims.len()
                ),
            });
        }

        if rate_table.total_size() == 0 {
            return Err(DecrementError::ValidationError {
                component: "LapseTable::from_rate_table".to_string(),
                reason: "No valid rates found in RateTable".to_string(),
            });
        }

        let age_dim = &dims[0];
        let py_dim = &dims[1];

        let metadata = LapseMetadata::new(
            name.to_string(),
            "CSV via RateTable".to_string(),
            "1.0".to_string(),
            LapseBasis::TotalLife,
        );

        Ok(Self {
            rates: LapseRateStorage::RateTable {
                table: rate_table.clone(),
                per_thousand: true,
            },
            metadata,
            adjustments: Vec::new(),
            coverage: (
                AgeRange::new(age_dim.min, age_dim.max),
                PolicyYearRange::new(py_dim.min, py_dim.max),
            ),
            held_flat_notice: HeldFlatNotice::default(),
        })
    }

    /// Add an adjustment factor to the lapse table
    pub fn add_adjustment(&mut self, adjustment: LapseAdjustment) {
        self.adjustments.push(adjustment);
    }

    /// Return a copy of this lapse table with every base annual lapse rate
    /// multiplied by `factor` (clamped to `[0.0, 1.0]`, or `[0.0, 1000.0]` for
    /// per-thousand tables), matching [`crate::mortality::MortalityAssumptionSet::with_overall_factor`].
    pub fn with_overall_factor(&self, factor: f64) -> Self {
        let mut out = self.clone();
        match &mut out.rates {
            LapseRateStorage::Simple(rates) => {
                for r in rates.iter_mut() {
                    *r = (*r * factor).clamp(0.0, 1.0);
                }
            }
            LapseRateStorage::RateTable {
                table,
                per_thousand,
            } => {
                let max_val = if *per_thousand { 1000.0 } else { 1.0 };
                *table = table.scaled(factor, max_val);
            }
            LapseRateStorage::MultiDimensional(map) => {
                for r in map.values_mut() {
                    *r = (*r * factor).clamp(0.0, 1.0);
                }
            }
        }
        out
    }

    /// The last policy year this table tabulates, which later policy years
    /// hold flat at; `None` for multi-dimensional tables, which are never
    /// extended.
    pub fn last_tabulated_policy_year(&self) -> Option<u32> {
        match self.rates {
            LapseRateStorage::MultiDimensional(_) => None,
            LapseRateStorage::Simple(_) | LapseRateStorage::RateTable { .. } => {
                Some(self.coverage.1.max_policy_year)
            }
        }
    }

    /// Whether a lookup at `policy_year` is answered by holding the last
    /// tabulated year's rate flat.
    ///
    /// Decision (2026-12-17, issue #742): when a projection runs past
    /// the last policy year a lapse table tabulates (the shipped tables stop
    /// at year 30, while a rolling 360-month valuation can reach year 60),
    /// hold the rate constant at the last known value for every later year,
    /// rather than refusing the lookup or treating it as zero lapse. The
    /// extension is never silent: [`LapseTable::announce_held_flat`] logs a
    /// warning the first time a run uses it. Only years past the end are
    /// extended. A gap inside the table, an issue age the table does not
    /// cover, and multi-dimensional tables still return `None`.
    pub fn holds_flat_at(&self, policy_year: u32) -> bool {
        self.last_tabulated_policy_year()
            .is_some_and(|last| policy_year > last)
    }

    fn lookup_policy_year(&self, policy_year: u32) -> u32 {
        match self.last_tabulated_policy_year() {
            Some(last) if policy_year > last => last,
            _ => policy_year,
        }
    }

    /// Whether this table has warned that a run used its held-flat rate.
    pub fn held_flat_notice_raised(&self) -> bool {
        self.held_flat_notice.0.load(Ordering::Relaxed)
    }

    /// Log, once per table, that `policy_year` is using the held-flat rate.
    pub fn announce_held_flat(&self, issue_age: Option<u32>, policy_year: u32) {
        let Some(last) = self.last_tabulated_policy_year() else {
            return;
        };
        // Load before swapping so lookups after the first warning stay read-only
        // across threads.
        if policy_year <= last
            || self.held_flat_notice_raised()
            || self.held_flat_notice.0.swap(true, Ordering::Relaxed)
        {
            return;
        }
        tracing::warn!(
            lapse_table = %self.metadata.base.name,
            last_tabulated_policy_year = last,
            policy_year,
            issue_age = ?issue_age,
            "lapse table '{}' ends at policy year {last}; holding its year-{last} rate \
             constant for policy year {policy_year} and later",
            self.metadata.base.name,
        );
    }

    /// Get the base lapse rate for given conditions, holding the last
    /// tabulated year flat past the end of the table (see
    /// [`LapseTable::holds_flat_at`]) and warning when it does.
    pub fn get_base_rate(&self, key: &LapseKey) -> Option<f64> {
        let rate = self.get_base_rate_unannounced(key)?;
        self.announce_held_flat(key.issue_age, key.policy_year);
        Some(rate)
    }

    fn get_base_rate_unannounced(&self, key: &LapseKey) -> Option<f64> {
        match &self.rates {
            LapseRateStorage::Simple(rates) => {
                let (_, policy_year_range) = &self.coverage;
                let policy_year = self.lookup_policy_year(key.policy_year);
                if policy_year >= policy_year_range.min_policy_year
                    && policy_year <= policy_year_range.max_policy_year
                {
                    let index = (policy_year - policy_year_range.min_policy_year) as usize;
                    rates.get(index).copied()
                } else {
                    None
                }
            }
            LapseRateStorage::RateTable {
                table,
                per_thousand,
            } => {
                if key.attained_age.is_some()
                    || key.product_type.is_some()
                    || key.face_amount_band.is_some()
                    || key.premium_mode.is_some()
                {
                    return None;
                }
                let issue_age = key.issue_age?;
                let policy_year = self.lookup_policy_year(key.policy_year);
                table.get(&[issue_age, policy_year]).map(|r| {
                    if *per_thousand {
                        (r / 1000.0).clamp(0.0, 1.0)
                    } else {
                        r.clamp(0.0, 1.0)
                    }
                })
            }
            LapseRateStorage::MultiDimensional(rates) => rates.get(key).copied(),
        }
    }

    /// [`StaticAssumption::base_rate`] without the held-flat warning, for
    /// callers that build whole-horizon tables ahead of knowing which years a
    /// run reaches. Such a caller announces the extension itself, through
    /// [`LapseTable::announce_held_flat`], once it knows a run uses it.
    pub fn base_rate_unannounced(&self, params: &LapseLookupParams) -> Option<f64> {
        match &self.rates {
            LapseRateStorage::Simple(_) => {
                let key = LapseKey {
                    policy_year: params.policy_year,
                    issue_age: None, // Simple tables don't need issue_age
                    attained_age: None,
                    product_type: None,
                    face_amount_band: None,
                    premium_mode: None,
                };
                return self.get_base_rate_unannounced(&key);
            }
            LapseRateStorage::RateTable {
                table,
                per_thousand,
            } => {
                let policy_year = self.lookup_policy_year(params.policy_year);
                return table.get(&[params.issue_age, policy_year]).map(|r| {
                    if *per_thousand {
                        (r / 1000.0).clamp(0.0, 1.0)
                    } else {
                        r.clamp(0.0, 1.0)
                    }
                });
            }
            LapseRateStorage::MultiDimensional(_) => {}
        }

        // For multi-dimensional tables, try with issue_age first, then without
        let key_with_age = LapseKey {
            policy_year: params.policy_year,
            issue_age: Some(params.issue_age),
            attained_age: None,
            product_type: None,
            face_amount_band: None,
            premium_mode: None,
        };

        if let Some(rate) = self.get_base_rate_unannounced(&key_with_age) {
            return Some(rate);
        }

        // Fallback: try simple key without issue_age
        let key_simple = LapseKey {
            policy_year: params.policy_year,
            issue_age: None,
            attained_age: None,
            product_type: None,
            face_amount_band: None,
            premium_mode: None,
        };

        self.get_base_rate_unannounced(&key_simple)
    }

    /// Raw probability-checked equivalent of [`LapseTable::base_rate_unannounced`]
    /// for GPU/table-builder gates (`#746` F3). Returns `None` instead of
    /// clamping when a rate is negative, greater than `1.0`, or non-finite so
    /// invalid tables are refused loudly rather than carried forward as `0.0`
    /// or `1.0`.
    pub fn checked_base_rate_unannounced(&self, params: &LapseLookupParams) -> Option<f64> {
        let raw = match &self.rates {
            LapseRateStorage::Simple(rates) => {
                let (_, policy_year_range) = &self.coverage;
                let py = self.lookup_policy_year(params.policy_year);
                if py >= policy_year_range.min_policy_year
                    && py <= policy_year_range.max_policy_year
                {
                    let index = (py - policy_year_range.min_policy_year) as usize;
                    rates.get(index).copied()?
                } else {
                    return None;
                }
            }
            LapseRateStorage::RateTable {
                table,
                per_thousand,
            } => {
                let py = self.lookup_policy_year(params.policy_year);
                let r = table.get(&[params.issue_age, py])?;
                if *per_thousand { r / 1000.0 } else { r }
            }
            LapseRateStorage::MultiDimensional(_) => self.base_rate_unannounced(params)?,
        };
        (raw.is_finite() && (0.0..=1.0).contains(&raw)).then_some(raw)
    }

    /// Get the effective lapse rate after applying all adjustments
    ///
    /// This method returns the base rate with all applicable adjustments applied.
    ///
    /// # Arguments
    /// * `key` - The lookup key for the lapse rate
    ///
    /// # Returns
    /// * `Some(rate)` - The effective lapse rate after adjustments
    /// * `None` - If the base rate is not available
    pub fn get_effective_rate(&self, key: &LapseKey) -> Option<f64> {
        let mut rate = self.get_base_rate(key)?;

        // Apply all applicable adjustments
        for adjustment in &self.adjustments {
            if adjustment.applies_to(key) {
                rate = adjustment.apply(rate);
            }
        }

        Some(rate.clamp(0.0, 1.0))
    }
}

impl Decrement for LapseTable {
    fn get_independent_rate(
        &self,
        attained_age: u32,
        policy_year: u32,
        context: &DecrementContext,
    ) -> Option<f64> {
        let key = LapseKey {
            policy_year,
            issue_age: Some(context.issue_age),
            attained_age: Some(attained_age),
            product_type: None,
            face_amount_band: None,
            premium_mode: None,
        };

        self.get_base_rate(&key).or_else(|| {
            self.base_rate(&LapseLookupParams {
                policy_year,
                issue_age: attained_age.saturating_sub(policy_year.saturating_sub(1)),
            })
        })
    }

    fn decrement_type(&self) -> DecrementType {
        DecrementType::Lapse
    }

    fn validate(&self) -> Result<(), DecrementError> {
        // Validate metadata
        if self.metadata.base.name.is_empty() {
            return Err(DecrementError::ValidationError {
                component: "LapseTable".to_string(),
                reason: "Metadata name cannot be empty".to_string(),
            });
        }

        // Validate rates storage
        match &self.rates {
            LapseRateStorage::Simple(rates) => {
                if rates.is_empty() {
                    return Err(DecrementError::ValidationError {
                        component: "LapseTable".to_string(),
                        reason: "Simple rates cannot be empty".to_string(),
                    });
                }
            }
            LapseRateStorage::RateTable { table, .. } => {
                if table.dimensions().len() != 2 || table.total_size() == 0 {
                    return Err(DecrementError::ValidationError {
                        component: "LapseTable".to_string(),
                        reason: "Dense 2D RateTable storage requires 2 non-empty dimensions"
                            .to_string(),
                    });
                }
            }
            LapseRateStorage::MultiDimensional(rates) => {
                if rates.is_empty() {
                    return Err(DecrementError::ValidationError {
                        component: "LapseTable".to_string(),
                        reason: "Multi-dimensional rates cannot be empty".to_string(),
                    });
                }
            }
        }

        // Validate adjustments
        for adjustment in &self.adjustments {
            adjustment.validate()?;
        }

        Ok(())
    }

    fn coverage_range(&self) -> (AgeRange, PolicyYearRange) {
        self.coverage.clone()
    }
}

// StaticAssumption trait implementation for two-tier architecture
impl StaticAssumption for LapseTable {
    type LookupParams = LapseLookupParams;

    fn base_rate(&self, params: &Self::LookupParams) -> Option<f64> {
        let rate = self.base_rate_unannounced(params)?;
        self.announce_held_flat(Some(params.issue_age), params.policy_year);
        Some(rate)
    }

    fn coverage_range(&self) -> (AgeRange, PolicyYearRange) {
        self.coverage.clone()
    }

    fn validate(&self) -> Result<(), DecrementError> {
        Decrement::validate(self)
    }

    fn description(&self) -> String {
        format!(
            "Lapse table: {} ({})",
            self.metadata.base.name, self.metadata.base.source
        )
    }
}

/// Storage types for lapse rates supporting different access patterns
#[derive(Debug, Clone)]
pub enum LapseRateStorage {
    /// Dense array for simple policy year-based rates
    Simple(Vec<f64>),
    /// Dense 2D `RateTable` (`Issue_Age` × `Policy_Year`) from the CSV pipeline.
    /// Raw CSV tables store per-1000 values (`per_thousand = true`, applying
    /// `(r / 1000.0).clamp(0.0, 1.0)` on lookup); prebaked tables store clamped
    /// `[0.0, 1.0]` probabilities (`per_thousand = false`).
    RateTable {
        table: RateTable,
        per_thousand: bool,
    },
    /// Multi-dimensional HashMap for complex lookups
    MultiDimensional(HashMap<LapseKey, f64>),
}

/// Key structure for multi-dimensional lapse rate lookups
///
/// This struct is used internally for multi-dimensional table storage.
/// For external lookups, use `LapseLookupParams` with `base_rate()`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LapseKey {
    /// Policy year (years since policy issue)
    pub policy_year: u32,

    /// Issue age of the insured (optional for simple lookups)
    pub issue_age: Option<u32>,
    /// Attained age of the insured (optional for simple lookups)
    pub attained_age: Option<u32>,
    /// Product type (optional)
    pub product_type: Option<ProductType>,
    /// Face amount band (optional)
    pub face_amount_band: Option<FaceAmountBand>,
    /// Premium payment mode (optional)
    pub premium_mode: Option<PremiumMode>,
}

impl LapseKey {
    /// Create a simple key with just policy year
    pub fn simple(policy_year: u32) -> Self {
        Self {
            policy_year,
            issue_age: None,
            attained_age: None,
            product_type: None,
            face_amount_band: None,
            premium_mode: None,
        }
    }

    /// Create a key with policy year and ages
    pub fn with_ages(policy_year: u32, issue_age: u32, attained_age: u32) -> Self {
        Self {
            policy_year,
            issue_age: Some(issue_age),
            attained_age: Some(attained_age),
            product_type: None,
            face_amount_band: None,
            premium_mode: None,
        }
    }

    /// Add product type to the key
    pub fn with_product_type(mut self, product_type: ProductType) -> Self {
        self.product_type = Some(product_type);
        self
    }

    /// Add face amount band to the key
    pub fn with_face_amount_band(mut self, face_amount_band: FaceAmountBand) -> Self {
        self.face_amount_band = Some(face_amount_band);
        self
    }

    /// Add premium mode to the key
    pub fn with_premium_mode(mut self, premium_mode: PremiumMode) -> Self {
        self.premium_mode = Some(premium_mode);
        self
    }
}

/// Product type enumeration for lapse rate differentiation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProductType {
    /// Whole life insurance
    WholeLife,
    /// Term life insurance
    Term,
    /// Universal life insurance
    UniversalLife,
    /// Variable life insurance
    VariableLife,
    /// Annuity products
    Annuity,
    /// Custom product type with identifier
    Custom(u32),
}

impl ProductType {
    /// Parse product type from string
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "whole_life" | "wholelife" => Some(ProductType::WholeLife),
            "term" => Some(ProductType::Term),
            "universal_life" | "universallife" => Some(ProductType::UniversalLife),
            "variable_life" | "variablelife" => Some(ProductType::VariableLife),
            "annuity" => Some(ProductType::Annuity),
            _ => {
                // Try to parse as custom type
                if let Some(id_str) = s.strip_prefix("custom_") {
                    id_str.parse::<u32>().ok().map(ProductType::Custom)
                } else {
                    None
                }
            }
        }
    }
}

impl fmt::Display for ProductType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProductType::WholeLife => write!(f, "Whole Life"),
            ProductType::Term => write!(f, "Term"),
            ProductType::UniversalLife => write!(f, "Universal Life"),
            ProductType::VariableLife => write!(f, "Variable Life"),
            ProductType::Annuity => write!(f, "Annuity"),
            ProductType::Custom(id) => write!(f, "Custom Product {id}"),
        }
    }
}

/// Face amount bands for lapse rate differentiation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FaceAmountBand {
    /// Under $25,000
    Under25K,
    /// $25,000 - $100,000
    Band25k100k,
    /// $100,000 - $250,000
    Band100k250k,
    /// $250,000 - $500,000
    Band250k500k,
    /// $500,000 - $1,000,000
    Band500k1m,
    /// Over $1,000,000
    Over1M,
    /// Custom band with min and max amounts
    Custom(u32, u32),
}

impl FaceAmountBand {
    /// Parse face amount band from string
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "under_25k" | "under25k" => Some(FaceAmountBand::Under25K),
            "band_25k_100k" | "25k_100k" => Some(FaceAmountBand::Band25k100k),
            "band_100k_250k" | "100k_250k" => Some(FaceAmountBand::Band100k250k),
            "band_250k_500k" | "250k_500k" => Some(FaceAmountBand::Band250k500k),
            "band_500k_1m" | "500k_1m" => Some(FaceAmountBand::Band500k1m),
            "over_1m" | "over1m" => Some(FaceAmountBand::Over1M),
            _ => None, // Custom parsing could be added later
        }
    }

    /// Check if a face amount falls within this band
    pub fn contains(&self, amount: u32) -> bool {
        match self {
            FaceAmountBand::Under25K => amount < 25_000,
            FaceAmountBand::Band25k100k => (25_000..100_000).contains(&amount),
            FaceAmountBand::Band100k250k => (100_000..250_000).contains(&amount),
            FaceAmountBand::Band250k500k => (250_000..500_000).contains(&amount),
            FaceAmountBand::Band500k1m => (500_000..1_000_000).contains(&amount),
            FaceAmountBand::Over1M => amount >= 1_000_000,
            FaceAmountBand::Custom(min, max) => amount >= *min && amount < *max,
        }
    }
}

impl fmt::Display for FaceAmountBand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FaceAmountBand::Under25K => write!(f, "Under $25K"),
            FaceAmountBand::Band25k100k => write!(f, "$25K-$100K"),
            FaceAmountBand::Band100k250k => write!(f, "$100K-$250K"),
            FaceAmountBand::Band250k500k => write!(f, "$250K-$500K"),
            FaceAmountBand::Band500k1m => write!(f, "$500K-$1M"),
            FaceAmountBand::Over1M => write!(f, "Over $1M"),
            FaceAmountBand::Custom(min, max) => write!(f, "${min}-${max}"),
        }
    }
}

/// Premium payment mode enumeration
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PremiumMode {
    /// Annual premium payments
    Annual,
    /// Semi-annual premium payments
    SemiAnnual,
    /// Quarterly premium payments
    Quarterly,
    /// Monthly premium payments
    Monthly,
    /// Single premium
    Single,
}

impl PremiumMode {
    /// Parse premium mode from string
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "annual" => Some(PremiumMode::Annual),
            "semi_annual" | "semiannual" => Some(PremiumMode::SemiAnnual),
            "quarterly" => Some(PremiumMode::Quarterly),
            "monthly" => Some(PremiumMode::Monthly),
            "single" => Some(PremiumMode::Single),
            _ => None,
        }
    }

    /// Get the number of payments per year
    pub fn payments_per_year(&self) -> u32 {
        match self {
            PremiumMode::Annual => 1,
            PremiumMode::SemiAnnual => 2,
            PremiumMode::Quarterly => 4,
            PremiumMode::Monthly => 12,
            PremiumMode::Single => 0, // Single premium has no recurring payments
        }
    }
}

impl fmt::Display for PremiumMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PremiumMode::Annual => write!(f, "Annual"),
            PremiumMode::SemiAnnual => write!(f, "Semi-Annual"),
            PremiumMode::Quarterly => write!(f, "Quarterly"),
            PremiumMode::Monthly => write!(f, "Monthly"),
            PremiumMode::Single => write!(f, "Single"),
        }
    }
}

/// Metadata specific to lapse assumptions
#[derive(Debug, Clone)]
pub struct LapseMetadata {
    /// Base metadata
    pub base: DecrementMetadata,
    /// Product types covered by this table
    pub product_types: Vec<ProductType>,
    /// Lapse basis (healthy life vs total life)
    pub basis: LapseBasis,
    /// Study period for the lapse data
    pub study_period: Option<(u32, u32)>,
}

impl LapseMetadata {
    /// Create new lapse metadata
    pub fn new(name: String, source: String, version: String, basis: LapseBasis) -> Self {
        Self {
            base: DecrementMetadata::new(name, source, version),
            product_types: Vec::new(),
            basis,
            study_period: None,
        }
    }

    /// Add a product type to the metadata
    pub fn with_product_type(mut self, product_type: ProductType) -> Self {
        self.product_types.push(product_type);
        self
    }

    /// Set the study period
    pub fn with_study_period(mut self, start_year: u32, end_year: u32) -> Self {
        self.study_period = Some((start_year, end_year));
        self
    }

    /// Add a quality note
    pub fn with_quality_note(mut self, note: String) -> Self {
        self.base = self.base.with_quality_note(note);
        self
    }
}

/// Lapse basis enumeration
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LapseBasis {
    /// Healthy life lapse rates (excluding disabled lives)
    HealthyLife,
    /// Total life lapse rates (including all lives)
    TotalLife,
}

impl fmt::Display for LapseBasis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LapseBasis::HealthyLife => write!(f, "Healthy Life"),
            LapseBasis::TotalLife => write!(f, "Total Life"),
        }
    }
}

/// Adjustment factors for company experience
#[derive(Debug, Clone)]
pub struct LapseAdjustment {
    /// Name of the adjustment
    pub name: String,
    /// Adjustment type
    pub adjustment_type: AdjustmentType,
    /// Adjustment factor or parameters
    pub factor: f64,
    /// Conditions under which this adjustment applies
    pub conditions: AdjustmentConditions,
}

impl LapseAdjustment {
    /// Create a multiplicative adjustment
    pub fn multiplicative(name: String, factor: f64) -> Self {
        Self {
            name,
            adjustment_type: AdjustmentType::Multiplicative,
            factor,
            conditions: AdjustmentConditions::default(),
        }
    }

    /// Create an additive adjustment
    pub fn additive(name: String, factor: f64) -> Self {
        Self {
            name,
            adjustment_type: AdjustmentType::Additive,
            factor,
            conditions: AdjustmentConditions::default(),
        }
    }

    /// Add conditions to the adjustment
    pub fn with_conditions(mut self, conditions: AdjustmentConditions) -> Self {
        self.conditions = conditions;
        self
    }

    /// Check if this adjustment applies to the given key
    pub fn applies_to(&self, key: &LapseKey) -> bool {
        self.conditions.matches(key)
    }

    /// Apply the adjustment to a base rate
    pub fn apply(&self, base_rate: f64) -> f64 {
        match self.adjustment_type {
            AdjustmentType::Multiplicative => base_rate * self.factor,
            AdjustmentType::Additive => base_rate + self.factor,
        }
    }

    /// Validate the adjustment
    pub fn validate(&self) -> DecrementResult<()> {
        if self.name.is_empty() {
            return Err(DecrementError::ValidationError {
                component: "LapseAdjustment".to_string(),
                reason: "Adjustment name cannot be empty".to_string(),
            });
        }

        match self.adjustment_type {
            AdjustmentType::Multiplicative => {
                if self.factor < 0.0 {
                    return Err(DecrementError::ValidationError {
                        component: "LapseAdjustment".to_string(),
                        reason: "Multiplicative adjustment factor cannot be negative".to_string(),
                    });
                }
            }
            AdjustmentType::Additive => {
                // Additive adjustments can be negative (to reduce rates)
                // but should be reasonable
                if self.factor.abs() > 1.0 {
                    return Err(DecrementError::ValidationError {
                        component: "LapseAdjustment".to_string(),
                        reason: "Additive adjustment factor should be between -1.0 and 1.0"
                            .to_string(),
                    });
                }
            }
        }

        Ok(())
    }
}

/// Types of adjustments that can be applied
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdjustmentType {
    /// Multiply the base rate by the factor - MULTIPLICATIVE
    Multiplicative,
    /// Add the factor to the base rate - ADDITIVE
    Additive,
}

impl AdjustmentType {
    /// Returns true if this adjustment is additive
    pub fn is_additive(&self) -> bool {
        matches!(self, AdjustmentType::Additive)
    }

    /// Returns true if this adjustment is multiplicative
    pub fn is_multiplicative(&self) -> bool {
        matches!(self, AdjustmentType::Multiplicative)
    }
}

/// Conditions under which an adjustment applies
#[derive(Debug, Clone, Default)]
pub struct AdjustmentConditions {
    /// Duration range for the adjustment
    pub policy_year_range: Option<PolicyYearRange>,
    /// Age range for the adjustment
    pub age_range: Option<AgeRange>,
    /// Product types for the adjustment
    pub product_types: Option<Vec<ProductType>>,
    /// Face amount bands for the adjustment
    pub face_amount_bands: Option<Vec<FaceAmountBand>>,
}

impl AdjustmentConditions {
    /// Create new empty conditions
    pub fn new() -> Self {
        Self::default()
    }

    /// Add policy year range condition
    pub fn with_policy_year_range(mut self, min_policy_year: u32, max_policy_year: u32) -> Self {
        self.policy_year_range = Some(PolicyYearRange::new(min_policy_year, max_policy_year));
        self
    }

    /// Add age range condition
    pub fn with_age_range(mut self, min_age: u32, max_age: u32) -> Self {
        self.age_range = Some(AgeRange::new(min_age, max_age));
        self
    }

    /// Add product type condition
    pub fn with_product_types(mut self, product_types: Vec<ProductType>) -> Self {
        self.product_types = Some(product_types);
        self
    }

    /// Add face amount band condition
    pub fn with_face_amount_bands(mut self, face_amount_bands: Vec<FaceAmountBand>) -> Self {
        self.face_amount_bands = Some(face_amount_bands);
        self
    }

    /// Check if the conditions match the given key
    pub fn matches(&self, key: &LapseKey) -> bool {
        // Check policy year range
        if let Some(policy_year_range) = &self.policy_year_range
            && !policy_year_range.contains(key.policy_year)
        {
            return false;
        }

        // Check age range
        if let Some(age_range) = &self.age_range {
            if let Some(attained_age) = key.attained_age {
                if !age_range.contains(attained_age) {
                    return false;
                }
            } else {
                // If age range is specified but key has no age, no match
                return false;
            }
        }

        // Check product types
        if let Some(product_types) = &self.product_types {
            if let Some(key_product_type) = key.product_type {
                if !product_types.contains(&key_product_type) {
                    return false;
                }
            } else {
                // If product types are specified but key has no product type, no match
                return false;
            }
        }

        // Check face amount bands
        if let Some(face_amount_bands) = &self.face_amount_bands {
            if let Some(key_face_amount_band) = key.face_amount_band {
                if !face_amount_bands.contains(&key_face_amount_band) {
                    return false;
                }
            } else {
                // If face amount bands are specified but key has no band, no match
                return false;
            }
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guards the `starter/data/tables/lapse/lapse_starter.csv` fixture: confirms it
    /// loads through the real RateTable path and resolves to `(11 - policy_year)%`
    /// through year 10 and `2%` at year 11 via the engine's production lookup
    /// (`StaticAssumption::base_rate`). The Rate column is per-mille, so the
    /// loader's `/1000` turns `100` into a `0.10` probability.
    #[test]
    fn simple_lapse_fixture_resolves_to_eleven_minus_year_pct() {
        use crate::common::RateTableRegistry;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../starter/data/tables/lapse/lapse_starter.csv");
        let mut registry = RateTableRegistry::new();
        registry.load_file(&path).expect("load lapse_starter.csv");
        let rt = registry
            .resolve_single("lapse_starter")
            .expect("resolve lapse_starter");
        let table = LapseTable::from_rate_table(rt, "lapse_starter").expect("from_rate_table");

        for (policy_year, expected) in [(1u32, 0.10), (5, 0.06), (10, 0.01), (11, 0.02)] {
            let rate = table
                .base_rate(&LapseLookupParams {
                    issue_age: 35,
                    policy_year,
                })
                .unwrap_or_else(|| panic!("no rate at policy year {policy_year}"));
            assert!(
                (rate - expected).abs() < 1e-9,
                "policy year {policy_year}: expected {expected}, got {rate}"
            );
        }
    }

    #[test]
    fn test_lapse_lookup_params() {
        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 10,
        };

        assert_eq!(params.issue_age, 35);
        assert_eq!(params.policy_year, 10);

        // Test Copy trait
        let params2 = params;
        assert_eq!(params2.issue_age, 35);
        assert_eq!(params2.policy_year, 10);
        assert_eq!(params.issue_age, 35); // Original still accessible
        assert_eq!(params.policy_year, 10);

        // Test PartialEq
        assert_eq!(params, params2);
    }

    #[test]
    fn test_lapse_table_base_rate_simple() {
        let metadata = LapseMetadata {
            base: DecrementMetadata::new(
                "Test Simple Lapse".to_string(),
                "Test".to_string(),
                "1.0".to_string(),
            ),
            product_types: vec![],
            basis: LapseBasis::TotalLife,
            study_period: None,
        };

        let rates = vec![0.05, 0.04, 0.03, 0.02, 0.01];
        let table = LapseTable::new_simple(rates, metadata, 1, 5).unwrap();

        // Test base_rate with parameter object
        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 1,
        };
        assert_eq!(StaticAssumption::base_rate(&table, &params), Some(0.05));

        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 3,
        };
        assert_eq!(StaticAssumption::base_rate(&table, &params), Some(0.03));

        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 5,
        };
        assert_eq!(StaticAssumption::base_rate(&table, &params), Some(0.01));

        // Test out of range
        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 0,
        };
        assert_eq!(StaticAssumption::base_rate(&table, &params), None);

        // Past the last tabulated year, year 5's rate holds flat.
        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 6,
        };
        assert_eq!(StaticAssumption::base_rate(&table, &params), Some(0.01));
    }

    #[test]
    fn test_lapse_table_base_rate_multi_dimensional() {
        let metadata = LapseMetadata {
            base: DecrementMetadata::new(
                "Test Multi-D Lapse".to_string(),
                "Test".to_string(),
                "1.0".to_string(),
            ),
            product_types: vec![ProductType::Term],
            basis: LapseBasis::TotalLife,
            study_period: None,
        };

        let mut rates = HashMap::new();
        rates.insert(LapseKey::simple(1), 0.10);
        rates.insert(LapseKey::simple(2), 0.08);
        rates.insert(LapseKey::simple(3), 0.06);

        let table = LapseTable::new_multi_dimensional(
            rates,
            metadata,
            AgeRange::new(18, 65),
            PolicyYearRange::new(1, 30),
        )
        .unwrap();

        // Test base_rate with minimal params (works for simple policy_year lookup)
        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 1,
        };
        assert_eq!(StaticAssumption::base_rate(&table, &params), Some(0.10));

        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 2,
        };
        assert_eq!(StaticAssumption::base_rate(&table, &params), Some(0.08));

        let params = LapseLookupParams {
            issue_age: 35,
            policy_year: 3,
        };
        assert_eq!(StaticAssumption::base_rate(&table, &params), Some(0.06));
    }

    #[test]
    fn test_lapse_key_creation() {
        let key = LapseKey::simple(5);
        assert_eq!(key.policy_year, 5);
        assert_eq!(key.issue_age, None);

        let key = LapseKey::with_ages(5, 30, 35)
            .with_product_type(ProductType::WholeLife)
            .with_face_amount_band(FaceAmountBand::Band100k250k);

        assert_eq!(key.policy_year, 5);
        assert_eq!(key.issue_age, Some(30));
        assert_eq!(key.attained_age, Some(35));
        assert_eq!(key.product_type, Some(ProductType::WholeLife));
        assert_eq!(key.face_amount_band, Some(FaceAmountBand::Band100k250k));
    }

    #[test]
    fn test_product_type_parsing() {
        assert_eq!(
            ProductType::parse("whole_life"),
            Some(ProductType::WholeLife)
        );
        assert_eq!(ProductType::parse("term"), Some(ProductType::Term));
        assert_eq!(
            ProductType::parse("custom_123"),
            Some(ProductType::Custom(123))
        );
        assert_eq!(ProductType::parse("invalid"), None);
    }

    #[test]
    fn test_face_amount_band_contains() {
        assert!(FaceAmountBand::Under25K.contains(20_000));
        assert!(!FaceAmountBand::Under25K.contains(30_000));

        assert!(FaceAmountBand::Band100k250k.contains(150_000));
        assert!(!FaceAmountBand::Band100k250k.contains(50_000));
        assert!(!FaceAmountBand::Band100k250k.contains(300_000));
    }

    #[test]
    fn test_premium_mode_payments_per_year() {
        assert_eq!(PremiumMode::Annual.payments_per_year(), 1);
        assert_eq!(PremiumMode::Monthly.payments_per_year(), 12);
        assert_eq!(PremiumMode::Single.payments_per_year(), 0);
    }

    /// Issue #742 (2026-12-17): past the last tabulated policy year a
    /// lapse table holds its last rate flat, per issue age, and warns once.
    #[test]
    fn rates_past_the_last_tabulated_year_hold_flat_and_warn_once() {
        let rt = crate::common::rate_table::RateTableBuilder::new("lapse_30yr")
            .add_dimension("issue_age", 30, 31)
            .add_dimension("policy_year", 1, 30)
            .build((0..60).map(|i| f64::from(i + 1)).collect())
            .unwrap();
        let table = LapseTable::from_rate_table(&rt, "lapse_30yr").unwrap();
        let at = |issue_age, policy_year| LapseLookupParams {
            issue_age,
            policy_year,
        };

        assert_eq!(table.last_tabulated_policy_year(), Some(30));
        assert!(!table.holds_flat_at(30));
        assert!(table.holds_flat_at(31));
        for policy_year in [31, 45, 60] {
            assert_eq!(
                table.base_rate_unannounced(&at(30, policy_year)),
                Some(0.030)
            );
            assert_eq!(
                table.base_rate_unannounced(&at(31, policy_year)),
                Some(0.060)
            );
        }
        // Issue ages the table does not cover are still missing.
        assert_eq!(table.base_rate_unannounced(&at(29, 31)), None);

        assert!(!table.held_flat_notice_raised());
        assert_eq!(
            StaticAssumption::base_rate(&table, &at(30, 30)),
            Some(0.030)
        );
        assert!(
            !table.held_flat_notice_raised(),
            "a tabulated year must not announce the extension"
        );
        assert_eq!(table.base_rate_unannounced(&at(30, 31)), Some(0.030));
        assert!(!table.held_flat_notice_raised());
        assert_eq!(
            StaticAssumption::base_rate(&table, &at(30, 31)),
            Some(0.030)
        );
        assert!(table.held_flat_notice_raised());
        assert!(
            !table.clone().held_flat_notice_raised(),
            "a cloned table warns again in its own run"
        );
    }

    #[test]
    fn checked_base_rate_unannounced_rejects_negative_above_one_and_non_finite_rates() {
        let mut rt = crate::common::rate_table::RateTableBuilder::new("lapse_invalid")
            .add_dimension("issue_age", 30, 31)
            .add_dimension("policy_year", 1, 30)
            .build_with_fill(40.0)
            .unwrap();
        assert!(rt.set(&[30, 28], f64::NAN).is_err());
        rt.set(&[30, 29], 1500.0).unwrap();
        rt.set(&[30, 30], -1.0).unwrap();
        let table = LapseTable::from_rate_table(&rt, "lapse_invalid").unwrap();
        let at = |issue_age, policy_year| LapseLookupParams {
            issue_age,
            policy_year,
        };
        assert_eq!(table.checked_base_rate_unannounced(&at(30, 1)), Some(0.04));
        assert_eq!(table.checked_base_rate_unannounced(&at(30, 29)), None);
        assert_eq!(table.checked_base_rate_unannounced(&at(30, 30)), None);
        assert_eq!(table.checked_base_rate_unannounced(&at(30, 31)), None);
        assert!(!table.held_flat_notice_raised());

        let mut simple = LapseTable::new_simple(
            vec![0.04, 0.03],
            LapseMetadata::new(
                "simple_nan".to_string(),
                "Test".to_string(),
                "1.0".to_string(),
                LapseBasis::HealthyLife,
            ),
            1,
            2,
        )
        .unwrap();
        if let LapseRateStorage::Simple(ref mut rates) = simple.rates {
            rates[1] = f64::NAN;
        }
        assert_eq!(simple.checked_base_rate_unannounced(&at(30, 1)), Some(0.04));
        assert_eq!(simple.checked_base_rate_unannounced(&at(30, 2)), None);
        assert_eq!(simple.checked_base_rate_unannounced(&at(30, 3)), None);
    }

    #[test]
    fn multi_dimensional_tables_are_not_held_flat() {
        let mut rates = HashMap::new();
        rates.insert(LapseKey::simple(1), 0.05);
        let metadata = LapseMetadata::new(
            "md".to_string(),
            "Test".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        );
        let table = LapseTable::new_multi_dimensional(
            rates,
            metadata,
            AgeRange::new(0, 120),
            PolicyYearRange::new(1, 1),
        )
        .unwrap();
        assert_eq!(table.last_tabulated_policy_year(), None);
        assert!(!table.holds_flat_at(2));
        assert_eq!(table.get_base_rate(&LapseKey::simple(2)), None);
    }

    #[test]
    fn test_simple_lapse_table_creation() {
        let rates = vec![0.05, 0.04, 0.03, 0.02, 0.01];
        let metadata = LapseMetadata::new(
            "Test Lapse Table".to_string(),
            "Test Source".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        );

        let table = LapseTable::new_simple(rates, metadata, 1, 5).unwrap();

        assert_eq!(table.get_base_rate(&LapseKey::simple(1)), Some(0.05));
        assert_eq!(table.get_base_rate(&LapseKey::simple(3)), Some(0.03));
        assert_eq!(table.get_base_rate(&LapseKey::simple(6)), Some(0.01));
    }

    #[test]
    fn test_lapse_table_validation() {
        let rates = vec![0.05, 1.5]; // Invalid rate > 1.0
        let metadata = LapseMetadata::new(
            "Test Lapse Table".to_string(),
            "Test Source".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        );

        let result = LapseTable::new_simple(rates, metadata, 1, 2);
        assert!(result.is_err());
    }

    #[test]
    fn test_lapse_adjustment() {
        let adjustment = LapseAdjustment::multiplicative("Company Experience".to_string(), 0.8)
            .with_conditions(
                AdjustmentConditions::new()
                    .with_policy_year_range(1, 10)
                    .with_product_types(vec![ProductType::WholeLife]),
            );

        let key = LapseKey::simple(5).with_product_type(ProductType::WholeLife);
        assert!(adjustment.applies_to(&key));
        assert!((adjustment.apply(0.05) - 0.04).abs() < 1e-10);

        let key_term = LapseKey::simple(5).with_product_type(ProductType::Term);
        assert!(!adjustment.applies_to(&key_term));
    }

    #[test]
    fn test_lapse_table_with_adjustments() {
        let rates = vec![0.05, 0.04, 0.03];
        let metadata = LapseMetadata::new(
            "Test Lapse Table".to_string(),
            "Test Source".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        );

        let mut table = LapseTable::new_simple(rates, metadata, 1, 3).unwrap();

        let adjustment = LapseAdjustment::multiplicative("Company Experience".to_string(), 0.8);
        table.add_adjustment(adjustment);

        // Base rate should be unadjusted
        assert_eq!(table.get_base_rate(&LapseKey::simple(1)), Some(0.05));
        let effective_rate = table.get_effective_rate(&LapseKey::simple(1)).unwrap();
        assert!((effective_rate - 0.04).abs() < 1e-10); // 0.05 * 0.8
    }

    #[test]
    fn test_simple_lapse_rate_lookups() {
        let rates = vec![0.10, 0.08, 0.06, 0.04, 0.02];
        let metadata = LapseMetadata::new(
            "Simple Lookup Test".to_string(),
            "Test Source".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        );

        let table = LapseTable::new_simple(rates, metadata, 1, 5).unwrap();

        // Test basic duration-based lookups
        assert_eq!(table.get_base_rate(&LapseKey::simple(1)), Some(0.10));
        assert_eq!(table.get_base_rate(&LapseKey::simple(2)), Some(0.08));
        assert_eq!(table.get_base_rate(&LapseKey::simple(3)), Some(0.06));
        assert_eq!(table.get_base_rate(&LapseKey::simple(4)), Some(0.04));
        assert_eq!(table.get_base_rate(&LapseKey::simple(5)), Some(0.02));

        // Before the table: none. Past it: year 5 holds flat.
        assert_eq!(table.get_base_rate(&LapseKey::simple(0)), None);
        assert_eq!(table.get_base_rate(&LapseKey::simple(6)), Some(0.02));

        // Test effective rate (should be same as base rate with no adjustments)
        assert_eq!(table.get_effective_rate(&LapseKey::simple(1)), Some(0.10));
        assert_eq!(table.get_effective_rate(&LapseKey::simple(5)), Some(0.02));
    }

    #[test]
    fn test_multi_dimensional_lapse_rate_lookups() {
        let mut rates = HashMap::new();

        // Add rates for different combinations
        rates.insert(
            LapseKey::with_ages(1, 30, 31)
                .with_product_type(ProductType::WholeLife)
                .with_face_amount_band(FaceAmountBand::Band100k250k),
            0.05,
        );

        rates.insert(
            LapseKey::with_ages(1, 30, 31)
                .with_product_type(ProductType::Term)
                .with_face_amount_band(FaceAmountBand::Band100k250k),
            0.08,
        );

        rates.insert(
            LapseKey::with_ages(2, 30, 32)
                .with_product_type(ProductType::WholeLife)
                .with_face_amount_band(FaceAmountBand::Band100k250k),
            0.04,
        );

        rates.insert(
            LapseKey::with_ages(1, 30, 31)
                .with_product_type(ProductType::WholeLife)
                .with_face_amount_band(FaceAmountBand::Over1M),
            0.03,
        );

        let metadata = LapseMetadata::new(
            "Multi-Dimensional Test".to_string(),
            "Test Source".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        );

        let table = LapseTable::new_multi_dimensional(
            rates,
            metadata,
            AgeRange::new(25, 65),
            PolicyYearRange::new(1, 30),
        )
        .unwrap();

        // Test exact matches
        let key1 = LapseKey::with_ages(1, 30, 31)
            .with_product_type(ProductType::WholeLife)
            .with_face_amount_band(FaceAmountBand::Band100k250k);
        assert_eq!(table.get_base_rate(&key1), Some(0.05));

        let key2 = LapseKey::with_ages(1, 30, 31)
            .with_product_type(ProductType::Term)
            .with_face_amount_band(FaceAmountBand::Band100k250k);
        assert_eq!(table.get_base_rate(&key2), Some(0.08));

        // Test different duration
        let key3 = LapseKey::with_ages(2, 30, 32)
            .with_product_type(ProductType::WholeLife)
            .with_face_amount_band(FaceAmountBand::Band100k250k);
        assert_eq!(table.get_base_rate(&key3), Some(0.04));

        // Test different face amount band
        let key4 = LapseKey::with_ages(1, 30, 31)
            .with_product_type(ProductType::WholeLife)
            .with_face_amount_band(FaceAmountBand::Over1M);
        assert_eq!(table.get_base_rate(&key4), Some(0.03));

        // Test non-existent combination
        let key5 = LapseKey::with_ages(3, 30, 33)
            .with_product_type(ProductType::WholeLife)
            .with_face_amount_band(FaceAmountBand::Band100k250k);
        assert_eq!(table.get_base_rate(&key5), None);
    }

    #[test]
    fn test_lapse_metadata_builder() {
        let metadata = LapseMetadata::new(
            "Test".to_string(),
            "Test Source".to_string(),
            "1.0".to_string(),
            LapseBasis::HealthyLife,
        )
        .with_product_type(ProductType::WholeLife)
        .with_study_period(2018, 2023)
        .with_quality_note("High quality data".to_string());

        assert_eq!(metadata.base.name, "Test");
        assert_eq!(metadata.product_types.len(), 1);
        assert_eq!(metadata.study_period, Some((2018, 2023)));
        assert_eq!(metadata.base.quality_notes.len(), 1);
    }

    #[test]
    fn test_adjustment_type() {
        assert!(AdjustmentType::Additive.is_additive());
        assert!(!AdjustmentType::Additive.is_multiplicative());
        assert!(AdjustmentType::Multiplicative.is_multiplicative());
        assert!(!AdjustmentType::Multiplicative.is_additive());
    }

    #[test]
    fn test_lapse_basis_display() {
        assert_eq!(format!("{}", LapseBasis::HealthyLife), "Healthy Life");
        assert_eq!(format!("{}", LapseBasis::TotalLife), "Total Life");
    }

    #[test]
    fn test_decrement_get_independent_rate_from_2d_rate_table() {
        use crate::common::rate_table::RateTableBuilder;
        use crate::decrement::core::Sex;
        use chrono::NaiveDate;

        let mut rt = RateTableBuilder::new("Lapse_2D")
            .add_dimension("Issue_Age", 30, 40)
            .add_dimension("Policy_Year", 1, 5)
            .build_with_fill(20.0)
            .unwrap();
        // Distinct rates (per 1000) across both issue age and policy year
        rt.set(&[35, 1], 80.0).unwrap();
        rt.set(&[35, 3], 55.0).unwrap();
        rt.set(&[37, 1], 42.0).unwrap();

        let lapse_table = LapseTable::from_rate_table(&rt, "Lapse_2D").unwrap();

        let issue_date = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        let val_date = NaiveDate::from_ymd_opt(2022, 1, 1).unwrap();
        let ctx = DecrementContext::new(val_date, issue_date, 35, Sex::Male);

        // Policy year 1 at issue age 35 -> attained age 35
        assert_eq!(
            lapse_table.base_rate(&LapseLookupParams {
                issue_age: 35,
                policy_year: 1,
            }),
            Some(0.08)
        );
        assert_eq!(lapse_table.get_independent_rate(35, 1, &ctx), Some(0.08));

        // Policy year 3 at issue age 35 -> attained age 37 (distinct from issue age 37 year 1 = 0.042)
        assert_eq!(
            lapse_table.base_rate(&LapseLookupParams {
                issue_age: 35,
                policy_year: 3,
            }),
            Some(0.055)
        );
        assert_eq!(lapse_table.get_independent_rate(37, 3, &ctx), Some(0.055));
        assert!(matches!(
            lapse_table.rates,
            LapseRateStorage::RateTable {
                per_thousand: true,
                ..
            }
        ));
    }

    #[test]
    fn test_dense_rate_table_storage_clamps_and_bounds_checks() {
        use crate::common::rate_table::RateTableBuilder;

        let mut rt = RateTableBuilder::new("Lapse_Clamp")
            .add_dimension("Issue_Age", 30, 31)
            .add_dimension("Policy_Year", 1, 2)
            .build_with_fill(50.0)
            .unwrap();
        rt.set(&[30, 1], -10.0).unwrap();
        rt.set(&[30, 2], 1500.0).unwrap();

        let table = LapseTable::from_rate_table(&rt, "Lapse_Clamp").unwrap();
        assert!(Decrement::validate(&table).is_ok());
        assert_eq!(
            table.base_rate(&LapseLookupParams {
                issue_age: 30,
                policy_year: 1,
            }),
            Some(0.0)
        );
        assert_eq!(
            table.base_rate(&LapseLookupParams {
                issue_age: 30,
                policy_year: 2,
            }),
            Some(1.0)
        );
        assert_eq!(
            table.base_rate(&LapseLookupParams {
                issue_age: 29,
                policy_year: 1,
            }),
            None
        );
    }
}
