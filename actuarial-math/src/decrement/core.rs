//! Core decrement trait system and type definitions
//!
//! This module provides the foundational trait system for decrement modeling,
//! including the `Decrement` trait that all decrement types must implement,
//! the `StaticAssumption` and `DynamicAssumption` traits for the two-tier
//! assumption architecture, and supporting types.

use crate::decrement::error::DecrementError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

/// Range of ages covered by a decrement table
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgeRange {
    pub min_age: u32,
    pub max_age: u32,
}

impl AgeRange {
    /// Create a new age range
    pub fn new(min_age: u32, max_age: u32) -> Self {
        Self { min_age, max_age }
    }

    /// Check if an age is within this range
    pub fn contains(&self, age: u32) -> bool {
        age >= self.min_age && age <= self.max_age
    }
}

/// Range of policy years covered by a decrement table
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyYearRange {
    pub min_policy_year: u32,
    pub max_policy_year: u32,
}

impl PolicyYearRange {
    /// Create a new policy year range
    pub fn new(min_policy_year: u32, max_policy_year: u32) -> Self {
        Self {
            min_policy_year,
            max_policy_year,
        }
    }

    /// Check if a policy year is within this range
    pub fn contains(&self, policy_year: u32) -> bool {
        policy_year >= self.min_policy_year && policy_year <= self.max_policy_year
    }
}

/// Enumeration of all supported decrement types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DecrementType {
    /// Mortality decrement
    Mortality,
    /// Voluntary policy lapse/surrender
    Lapse,
    /// Disability incidence (becoming disabled)
    DisabilityIncidence,
    /// Disability termination (recovery or death while disabled)
    DisabilityTermination,
    /// Morbidity-related decrements
    Morbidity(MorbidityType),
}

impl fmt::Display for DecrementType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecrementType::Mortality => write!(f, "Mortality"),
            DecrementType::Lapse => write!(f, "Lapse"),
            DecrementType::DisabilityIncidence => write!(f, "Disability Incidence"),
            DecrementType::DisabilityTermination => write!(f, "Disability Termination"),
            DecrementType::Morbidity(morbidity_type) => write!(f, "Morbidity ({morbidity_type})"),
        }
    }
}

/// Specific types of morbidity decrements
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MorbidityType {
    /// Critical illness incidence
    CriticalIllness,
    /// Long-term care need
    LongTermCare,
    /// Recovery from morbid condition
    Recovery,
    /// Custom morbidity type with identifier
    Custom(u32),
}

impl fmt::Display for MorbidityType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MorbidityType::CriticalIllness => write!(f, "Critical Illness"),
            MorbidityType::LongTermCare => write!(f, "Long-Term Care"),
            MorbidityType::Recovery => write!(f, "Recovery"),
            MorbidityType::Custom(id) => write!(f, "Custom Morbidity {id}"),
        }
    }
}

/// Priority ordering for decrement types (used in dependency calculations)
impl DecrementType {
    /// Get the calculation priority for this decrement type
    /// Lower numbers indicate higher priority in dependency calculations
    pub fn priority(&self) -> u8 {
        match self {
            DecrementType::Mortality => 1,
            DecrementType::DisabilityIncidence => 2,
            DecrementType::Morbidity(_) => 3,
            DecrementType::DisabilityTermination => 4,
            DecrementType::Lapse => 5,
        }
    }

    /// Check if this decrement type is compatible with another for dependency modeling
    pub fn is_compatible_with(&self, other: &DecrementType) -> bool {
        match (self, other) {
            // Mortality is compatible with all other decrements
            (DecrementType::Mortality, _) | (_, DecrementType::Mortality) => true,
            // Lapse is compatible with most decrements
            (DecrementType::Lapse, _) | (_, DecrementType::Lapse) => true,
            // Disability incidence and termination are mutually exclusive
            (DecrementType::DisabilityIncidence, DecrementType::DisabilityTermination) => false,
            (DecrementType::DisabilityTermination, DecrementType::DisabilityIncidence) => false,
            // All other combinations are compatible
            _ => true,
        }
    }
}

/// Sex classification for actuarial tables
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Sex {
    Male,
    Female,
    Unisex,
}

impl fmt::Display for Sex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Sex::Male => write!(f, "Male"),
            Sex::Female => write!(f, "Female"),
            Sex::Unisex => write!(f, "Unisex"),
        }
    }
}

/// Context for decrement calculations
#[derive(Debug, Clone)]
pub struct DecrementContext {
    /// Valuation date
    pub valuation_date: chrono::NaiveDate,
    /// Issue date
    pub issue_date: chrono::NaiveDate,
    /// Issue age of the insured
    pub issue_age: u32,
    /// Current policy year
    pub policy_year: u32,
    /// Attained age of the insured
    pub attained_age: u32,
    /// Sex of the insured
    pub sex: Sex,
    /// Additional context parameters
    pub parameters: HashMap<String, ContextParameter>,
}

/// Context parameter types
#[derive(Debug, Clone)]
pub enum ContextParameter {
    /// String parameter
    String(String),
    /// Integer parameter
    Integer(i64),
    /// Float parameter
    Float(f64),
    /// Boolean parameter
    Bool(bool),
}

impl DecrementContext {
    /// Create a new decrement context
    pub fn new(
        valuation_date: chrono::NaiveDate,
        issue_date: chrono::NaiveDate,
        issue_age: u32,
        sex: Sex,
    ) -> Self {
        // Calculate policy year as the number of complete years since issue
        let years_since_issue = (valuation_date - issue_date).num_days() / 365;
        let policy_year = (years_since_issue + 1) as u32;
        let attained_age = issue_age + years_since_issue as u32;

        Self {
            valuation_date,
            issue_date,
            issue_age,
            policy_year,
            attained_age,
            sex,
            parameters: HashMap::new(),
        }
    }

    /// Set a parameter
    pub fn set_parameter(&mut self, key: impl Into<String>, value: ContextParameter) {
        self.parameters.insert(key.into(), value);
    }

    /// Get a parameter
    pub fn get_parameter(&self, key: &str) -> Option<&ContextParameter> {
        self.parameters.get(key)
    }
}

/// Core trait that all decrement types must implement
pub trait Decrement: Send + Sync {
    /// Get the independent (absolute) decrement rate for given conditions
    ///
    /// # Arguments
    /// * `attained_age` - Attained age of the insured
    /// * `policy_year` - Policy year (years since policy issue)
    /// * `context` - Additional context for the calculation
    ///
    /// # Returns
    /// * `Some(rate)` - The independent decrement rate if available
    /// * `None` - If no rate is available for the given conditions
    fn get_independent_rate(
        &self,
        attained_age: u32,
        policy_year: u32,
        context: &DecrementContext,
    ) -> Option<f64>;

    /// Get the decrement type identifier
    fn decrement_type(&self) -> DecrementType;

    /// Validate the decrement configuration and data
    fn validate(&self) -> Result<(), DecrementError>;

    /// Get the applicable age and policy year ranges for this decrement
    fn coverage_range(&self) -> (AgeRange, PolicyYearRange);

    /// Get a human-readable description of this decrement
    fn description(&self) -> String {
        format!("{} decrement", self.decrement_type())
    }

    /// Check if this decrement applies to the given age and policy year
    fn applies_to(&self, age: u32, policy_year: u32) -> bool {
        let (age_range, policy_year_range) = self.coverage_range();
        age_range.contains(age) && policy_year_range.contains(policy_year)
    }
}

/// Core trait for static (pre-built, dimension-specific) assumption tables
///
/// This trait represents Tier 1 of the two-tier assumption architecture:
/// pre-built tables that are dimension-specific (e.g., separate tables for
/// male/female, smoker/non-smoker, etc.) with minimal runtime lookup parameters.
///
/// # Two-Tier Architecture
///
/// - **Tier 1 (Static)**: Pre-built dimension-specific tables (this trait)
///   - Table dimensions (sex, product_type, etc.) determined at construction
///   - Minimal lookup parameters (age, policy_year, duration)
///   - Immutable, thread-safe, optimized for performance
///
/// - **Tier 2 (Dynamic)**: Path-dependent scenario adjustments
///   - Applied on top of static base rates
///   - Scenario-specific (economic, policyholder behavior, etc.)
///   - See `DynamicAssumption` trait
///
/// # Design Philosophy
///
/// Each decrement type defines its own natural lookup parameters:
/// - Mortality: `(issue_age, policy_year)` for select tables
/// - Lapse: `(issue_age, policy_year)` for consistency
/// - Disability: `(age)` for incidence, `(age, duration_months)` for termination
///
/// No forced common structure - actuarial correctness over artificial consistency.
///
/// # Examples
///
/// ```rust,ignore
/// // Build dimension-specific tables at construction time
/// let male_smoker_table = build_mortality_table(Sex::Male, SmokerStatus::Smoker, ...);
/// let female_nonsmoker_table = build_mortality_table(Sex::Female, SmokerStatus::NonSmoker, ...);
///
/// // Runtime: simple lookup with minimal params
/// let params = MortalityLookupParams {
///     issue_age: 25,
///     policy_year: 10,
/// };
/// let rate = male_smoker_table.base_rate(&params)?;
/// ```
pub trait StaticAssumption: Send + Sync {
    /// The lookup parameters for this assumption type
    ///
    /// Each decrement type defines its own natural parameters:
    /// - `MortalityLookupParams`: issue_age, policy_year
    /// - `LapseLookupParams`: issue_age, policy_year
    /// - `DisabilityIncidenceLookupParams`: age
    /// - `DisabilityTerminationLookupParams`: age, duration_months
    type LookupParams;

    /// Get the base rate for the given lookup parameters
    ///
    /// Returns the raw rate from the pre-built table without any
    /// dynamic adjustments. For adjusted rates (Tier 2), see
    /// `DynamicAssumption::adjusted_rate()`.
    ///
    /// # Arguments
    /// * `params` - Type-specific lookup parameters
    ///
    /// # Returns
    /// * `Some(rate)` - The base rate if available for the given parameters
    /// * `None` - If parameters are out of range or no rate is defined
    fn base_rate(&self, params: &Self::LookupParams) -> Option<f64>;

    /// Get the coverage range for this assumption
    ///
    /// Returns the valid ranges of ages and policy years covered by this table.
    /// Used for validation and bounds checking.
    fn coverage_range(&self) -> (AgeRange, PolicyYearRange);

    /// Validate the assumption table
    ///
    /// Checks that the table is internally consistent and all rates are valid.
    fn validate(&self) -> Result<(), DecrementError>;

    /// Get a human-readable description of this assumption
    ///
    /// Default implementation returns "Static assumption". Implementations
    /// should override to provide meaningful descriptions.
    fn description(&self) -> String {
        "Static assumption".to_string()
    }

    /// Check if this assumption applies to the given age and policy year
    ///
    /// Default implementation uses `coverage_range()` for bounds checking.
    fn applies_to(&self, age: u32, policy_year: u32) -> bool {
        let (age_range, policy_year_range) = self.coverage_range();
        age_range.contains(age) && policy_year_range.contains(policy_year)
    }
}

/// Registry for organizing pre-built dimension-specific assumption tables
///
/// This generic registry stores tables that implement `StaticAssumption`,
/// allowing efficient lookup by descriptive names. Tables are typically
/// built during initialization and then used for fast runtime lookups.
///
/// # Two-Tier Architecture Pattern
///
/// The registry is a key component of Tier 1 (static assumptions):
/// 1. **Construction Phase**: Build dimension-specific tables and insert into registry
/// 2. **Runtime Phase**: Fast lookup by name, then simple parameter-based rate retrieval
///
/// # Example
///
/// ```rust,ignore
/// use actuarial_math::decrement::{StaticAssumptionRegistry, MortalityTable};
///
/// let mut registry = StaticAssumptionRegistry::new();
///
/// // Construction: Pre-build dimension-specific tables
/// let male_smoker = build_mortality_table(Sex::Male, SmokerStatus::Smoker);
/// let female_nonsmoker = build_mortality_table(Sex::Female, SmokerStatus::NonSmoker);
///
/// registry.insert("CSO2017_Male_Smoker".to_string(), male_smoker);
/// registry.insert("CSO2017_Female_NonSmoker".to_string(), female_nonsmoker);
///
/// // Runtime: Simple lookup + rate query
/// let table = registry.get("CSO2017_Male_Smoker").unwrap();
/// let params = MortalityLookupParams { issue_age: 35, policy_year: 10 };
/// let rate = table.base_rate(&params);
/// ```
///
/// # Thread Safety
///
/// The registry itself is not thread-safe for mutation, but once populated,
/// it can be wrapped in `Arc` for shared read-only access across threads:
///
/// ```rust,ignore
/// use std::sync::Arc;
///
/// let registry = Arc::new(populated_registry);
/// // Share registry across threads for concurrent read access
/// ```
pub struct StaticAssumptionRegistry<T: StaticAssumption> {
    /// Map of table name to pre-built table
    tables: HashMap<String, T>,
}

impl<T: StaticAssumption> StaticAssumptionRegistry<T> {
    /// Create a new empty registry
    ///
    /// # Example
    /// ```rust,ignore
    /// use actuarial_math::decrement::StaticAssumptionRegistry;
    /// use actuarial_math::mortality::MortalityTable;
    ///
    /// let registry: StaticAssumptionRegistry<MortalityTable> = StaticAssumptionRegistry::new();
    /// ```
    pub fn new() -> Self {
        Self {
            tables: HashMap::new(),
        }
    }

    /// Create a registry with pre-allocated capacity
    ///
    /// Use this when you know approximately how many tables you'll store
    /// to avoid reallocation during construction.
    ///
    /// # Arguments
    /// * `capacity` - Initial capacity for the registry
    ///
    /// # Example
    /// ```rust,ignore
    /// // Expecting ~100 dimension combinations
    /// let registry = StaticAssumptionRegistry::with_capacity(100);
    /// ```
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            tables: HashMap::with_capacity(capacity),
        }
    }

    /// Insert a table into the registry
    ///
    /// Returns the previous table with the same name, if any.
    ///
    /// # Arguments
    /// * `name` - Unique identifier for this table (e.g., "CSO2017_Male_Smoker")
    /// * `table` - The pre-built table to store
    ///
    /// # Returns
    /// * `Some(T)` - The previous table if name already existed
    /// * `None` - If this is a new entry
    ///
    /// # Example
    /// ```rust,ignore
    /// let previous = registry.insert("CSO2017_Male_Smoker".to_string(), table);
    /// assert!(previous.is_none()); // First time inserting this name
    /// ```
    pub fn insert(&mut self, name: String, table: T) -> Option<T> {
        self.tables.insert(name, table)
    }

    /// Get a reference to a table by name
    ///
    /// # Arguments
    /// * `name` - The table identifier
    ///
    /// # Returns
    /// * `Some(&T)` - Reference to the table if found
    /// * `None` - If name doesn't exist in registry
    ///
    /// # Example
    /// ```rust,ignore
    /// if let Some(table) = registry.get("CSO2017_Male_Smoker") {
    ///     let rate = table.base_rate(&params);
    /// }
    /// ```
    pub fn get(&self, name: &str) -> Option<&T> {
        self.tables.get(name)
    }

    /// Get a mutable reference to a table by name
    ///
    /// # Arguments
    /// * `name` - The table identifier
    ///
    /// # Returns
    /// * `Some(&mut T)` - Mutable reference to the table if found
    /// * `None` - If name doesn't exist in registry
    pub fn get_mut(&mut self, name: &str) -> Option<&mut T> {
        self.tables.get_mut(name)
    }

    /// Check if a table exists in the registry
    ///
    /// # Arguments
    /// * `name` - The table identifier to check
    ///
    /// # Returns
    /// `true` if the table exists, `false` otherwise
    ///
    /// # Example
    /// ```rust,ignore
    /// if registry.contains("CSO2017_Male_Smoker") {
    ///     println!("Table exists");
    /// }
    /// ```
    pub fn contains(&self, name: &str) -> bool {
        self.tables.contains_key(name)
    }

    /// Remove a table from the registry
    ///
    /// # Arguments
    /// * `name` - The table identifier to remove
    ///
    /// # Returns
    /// * `Some(T)` - The removed table if it existed
    /// * `None` - If name didn't exist in registry
    pub fn remove(&mut self, name: &str) -> Option<T> {
        self.tables.remove(name)
    }

    /// Get an iterator over table names
    ///
    /// # Returns
    /// Iterator yielding references to table names
    ///
    /// # Example
    /// ```rust,ignore
    /// for name in registry.keys() {
    ///     println!("Available table: {}", name);
    /// }
    /// ```
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.tables.keys()
    }

    /// Get an iterator over table references
    ///
    /// # Returns
    /// Iterator yielding references to tables
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.tables.values()
    }

    /// Get an iterator over (name, table) pairs
    ///
    /// # Returns
    /// Iterator yielding (name, table) references
    ///
    /// # Example
    /// ```rust,ignore
    /// for (name, table) in registry.iter() {
    ///     println!("{}: {}", name, table.description());
    /// }
    /// ```
    pub fn iter(&self) -> impl Iterator<Item = (&String, &T)> {
        self.tables.iter()
    }

    /// Get the number of tables in the registry
    ///
    /// # Returns
    /// The count of tables currently stored
    ///
    /// # Example
    /// ```rust,ignore
    /// println!("Registry contains {} tables", registry.len());
    /// ```
    pub fn len(&self) -> usize {
        self.tables.len()
    }

    /// Check if the registry is empty
    ///
    /// # Returns
    /// `true` if the registry contains no tables, `false` otherwise
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Clear all tables from the registry
    ///
    /// Removes all entries, leaving the registry empty.
    pub fn clear(&mut self) {
        self.tables.clear();
    }

    /// Validate all tables in the registry
    ///
    /// Calls `validate()` on each table and collects any errors.
    ///
    /// # Returns
    /// * `Ok(())` - If all tables are valid
    /// * `Err(Vec<(String, DecrementError)>)` - Vector of (table_name, error) pairs for failed validations
    ///
    /// # Example
    /// ```rust,ignore
    /// match registry.validate_all() {
    ///     Ok(()) => println!("All tables valid"),
    ///     Err(errors) => {
    ///         for (name, error) in errors {
    ///             eprintln!("Table '{}' validation failed: {}", name, error);
    ///         }
    ///     }
    /// }
    /// ```
    pub fn validate_all(&self) -> Result<(), Vec<(String, DecrementError)>> {
        let errors: Vec<(String, DecrementError)> = self
            .tables
            .iter()
            .filter_map(|(name, table)| table.validate().err().map(|err| (name.clone(), err)))
            .collect();

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl<T: StaticAssumption> Default for StaticAssumptionRegistry<T> {
    fn default() -> Self {
        Self::new()
    }
}

// Implement Debug if T implements Debug
impl<T: StaticAssumption + std::fmt::Debug> std::fmt::Debug for StaticAssumptionRegistry<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticAssumptionRegistry")
            .field("count", &self.tables.len())
            .field("tables", &self.tables)
            .finish()
    }
}

/// Scenario context for dynamic assumption adjustments
///
/// Contains path-dependent and scenario-specific information used by
/// `DynamicAssumption` implementations to adjust base rates. This represents
/// Tier 2 of the two-tier architecture.
///
/// # Examples
///
/// ```rust,ignore
/// use actuarial_math::decrement::ScenarioContext;
///
/// let mut context = ScenarioContext::new();
///
/// // Add scenario-specific data
/// context.set_float("fund_performance", 0.15); // 15% fund return
/// context.set_float("equity_shock", -0.30);    // 30% equity decline
/// context.set_int("policy_month", 137);         // Months since issue
/// context.set_bool("in_surrender_charge", true);
///
/// // Use in dynamic adjustments
/// let adjusted_rate = dynamic_assumption.adjusted_rate(&base_params, &context)?;
/// ```
#[derive(Debug, Clone, Default)]
pub struct ScenarioContext {
    /// Float-valued scenario parameters (e.g., fund performance, shocks)
    float_params: HashMap<String, f64>,
    /// Integer-valued scenario parameters (e.g., policy month, duration)
    int_params: HashMap<String, i64>,
    /// Boolean flags (e.g., in_the_money, surrender_charge_active)
    bool_params: HashMap<String, bool>,
    /// String-valued parameters (e.g., scenario_name, product_variant)
    string_params: HashMap<String, String>,
}

impl ScenarioContext {
    /// Create a new empty scenario context
    pub fn new() -> Self {
        Self::default()
    }

    /// Set a floating-point parameter
    ///
    /// # Arguments
    /// * `key` - Parameter name
    /// * `value` - Floating-point value
    ///
    /// # Example
    /// ```rust,ignore
    /// context.set_float("fund_performance", 0.12);
    /// context.set_float("equity_shock", -0.25);
    /// ```
    pub fn set_float(&mut self, key: impl Into<String>, value: f64) {
        self.float_params.insert(key.into(), value);
    }

    /// Get a floating-point parameter
    ///
    /// # Returns
    /// * `Some(f64)` - The parameter value if it exists
    /// * `None` - If the parameter doesn't exist
    pub fn get_float(&self, key: &str) -> Option<f64> {
        self.float_params.get(key).copied()
    }

    /// Set an integer parameter
    ///
    /// # Arguments
    /// * `key` - Parameter name
    /// * `value` - Integer value
    ///
    /// # Example
    /// ```rust,ignore
    /// context.set_int("policy_month", 137);
    /// context.set_int("calendar_year", 2025);
    /// ```
    pub fn set_int(&mut self, key: impl Into<String>, value: i64) {
        self.int_params.insert(key.into(), value);
    }

    /// Get an integer parameter
    ///
    /// # Returns
    /// * `Some(i64)` - The parameter value if it exists
    /// * `None` - If the parameter doesn't exist
    pub fn get_int(&self, key: &str) -> Option<i64> {
        self.int_params.get(key).copied()
    }

    /// Set a boolean parameter
    ///
    /// # Arguments
    /// * `key` - Parameter name
    /// * `value` - Boolean value
    ///
    /// # Example
    /// ```rust,ignore
    /// context.set_bool("in_the_money", true);
    /// context.set_bool("surrender_charge_active", false);
    /// ```
    pub fn set_bool(&mut self, key: impl Into<String>, value: bool) {
        self.bool_params.insert(key.into(), value);
    }

    /// Get a boolean parameter
    ///
    /// # Returns
    /// * `Some(bool)` - The parameter value if it exists
    /// * `None` - If the parameter doesn't exist
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.bool_params.get(key).copied()
    }

    /// Set a string parameter
    ///
    /// # Arguments
    /// * `key` - Parameter name
    /// * `value` - String value
    ///
    /// # Example
    /// ```rust,ignore
    /// context.set_string("scenario_name", "Base");
    /// context.set_string("economic_regime", "RecessionDeep");
    /// ```
    pub fn set_string(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.string_params.insert(key.into(), value.into());
    }

    /// Get a string parameter
    ///
    /// # Returns
    /// * `Some(&str)` - Reference to the parameter value if it exists
    /// * `None` - If the parameter doesn't exist
    pub fn get_string(&self, key: &str) -> Option<&str> {
        self.string_params.get(key).map(|s| s.as_str())
    }

    /// Check if the context is empty (no parameters set)
    pub fn is_empty(&self) -> bool {
        self.float_params.is_empty()
            && self.int_params.is_empty()
            && self.bool_params.is_empty()
            && self.string_params.is_empty()
    }

    /// Clear all parameters
    pub fn clear(&mut self) {
        self.float_params.clear();
        self.int_params.clear();
        self.bool_params.clear();
        self.string_params.clear();
    }
}

/// Trait for dynamic (path-dependent, scenario-specific) assumption adjustments
///
/// This trait represents Tier 2 of the two-tier assumption architecture.
/// Implementations apply scenario-specific adjustments on top of static base rates.
///
/// # Two-Tier Architecture
///
/// - **Tier 1 (Static)**: `StaticAssumption` provides base rates from pre-built tables
/// - **Tier 2 (Dynamic)**: `DynamicAssumption` adjusts rates based on scenario context
///
/// # Use Cases
///
/// - **Lapse**: Fund performance (in-the-money reduces lapse), market shocks, surrender charges
/// - **Mortality**: Health shocks, pandemic scenarios, underwriting re-rating
/// - **Disability**: Economic conditions affecting claims propensity
///
/// # Design Philosophy
///
/// Dynamic adjustments are optional and scenario-specific. Not all decrements need
/// dynamic behavior. Static assumptions alone are sufficient for most calculations.
///
/// # Example
///
/// ```rust,ignore
/// use actuarial_math::decrement::{DynamicAssumption, ScenarioContext};
///
/// // Define a dynamic lapse adjustment based on fund performance
/// struct DynamicLapseAdjustment {
///     base_table: LapseTable,
/// }
///
/// impl DynamicAssumption for DynamicLapseAdjustment {
///     type BaseAssumption = LapseTable;
///     type LookupParams = LapseLookupParams;
///
///     fn base_assumption(&self) -> &Self::BaseAssumption {
///         &self.base_table
///     }
///
///     fn adjusted_rate(
///         &self,
///         params: &Self::LookupParams,
///         context: &ScenarioContext,
///     ) -> Option<f64> {
///         // Get base rate from Tier 1
///         let base_rate = self.base_table.base_rate(params)?;
///
///         // Apply dynamic adjustments based on scenario
///         let fund_return = context.get_float("fund_performance").unwrap_or(0.0);
///
///         // In-the-money policies (positive fund performance) have lower lapse
///         let adjustment_factor = if fund_return > 0.10 {
///             0.7  // 30% reduction in lapse for strong performers
///         } else if fund_return < -0.10 {
///             1.3  // 30% increase in lapse for poor performers
///         } else {
///             1.0  // No adjustment for moderate performance
///         };
///
///         Some(base_rate * adjustment_factor)
///     }
/// }
/// ```
pub trait DynamicAssumption: Send + Sync {
    /// The underlying static assumption type
    type BaseAssumption: StaticAssumption;

    /// The lookup parameters type (must match the base assumption)
    type LookupParams;

    /// Get a reference to the underlying base assumption
    ///
    /// Provides access to the Tier 1 static table.
    fn base_assumption(&self) -> &Self::BaseAssumption;

    /// Get the adjusted rate incorporating scenario-specific dynamics
    ///
    /// Implementations should:
    /// 1. Retrieve the base rate from the static assumption
    /// 2. Apply scenario-specific adjustments from the context
    /// 3. Return the adjusted rate
    ///
    /// # Arguments
    /// * `params` - Lookup parameters (age, policy_year, etc.)
    /// * `context` - Scenario context with path-dependent information
    ///
    /// # Returns
    /// * `Some(rate)` - The adjusted rate if available
    /// * `None` - If base rate is unavailable or adjustment can't be applied
    ///
    /// # Example
    /// ```rust,ignore
    /// let base_rate = self.base_assumption().base_rate(params)?;
    /// let shock = context.get_float("equity_shock").unwrap_or(0.0);
    /// let adjusted = base_rate * (1.0 + shock * sensitivity);
    /// Some(adjusted.max(0.0).min(1.0)) // Clamp to [0,1]
    /// ```
    fn adjusted_rate(&self, params: &Self::LookupParams, context: &ScenarioContext) -> Option<f64>;

    /// Validate the dynamic assumption
    ///
    /// Default implementation validates the base assumption.
    /// Override to add validation of dynamic adjustment logic.
    fn validate(&self) -> Result<(), DecrementError> {
        self.base_assumption().validate()
    }

    /// Get a description of this dynamic assumption
    ///
    /// Default implementation returns the base assumption description.
    /// Override to include information about the dynamic adjustments.
    fn description(&self) -> String {
        format!("Dynamic: {}", self.base_assumption().description())
    }
}

/// Metadata for decrement tables
#[derive(Debug, Clone)]
pub struct DecrementMetadata {
    /// Table name
    pub name: String,
    /// Source of the table
    pub source: String,
    /// Version
    pub version: String,
    /// Quality notes
    pub quality_notes: Vec<String>,
}

impl DecrementMetadata {
    /// Create new metadata
    pub fn new(name: String, source: String, version: String) -> Self {
        Self {
            name,
            source,
            version,
            quality_notes: Vec::new(),
        }
    }

    /// Add a quality note
    pub fn with_quality_note(mut self, note: String) -> Self {
        self.quality_notes.push(note);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn test_decrement_type_display() {
        assert_eq!(format!("{}", DecrementType::Mortality), "Mortality");
        assert_eq!(format!("{}", DecrementType::Lapse), "Lapse");
        assert_eq!(
            format!("{}", DecrementType::DisabilityIncidence),
            "Disability Incidence"
        );
        assert_eq!(
            format!(
                "{}",
                DecrementType::Morbidity(MorbidityType::CriticalIllness)
            ),
            "Morbidity (Critical Illness)"
        );
    }

    #[test]
    fn test_decrement_type_priority() {
        assert!(DecrementType::Mortality.priority() < DecrementType::Lapse.priority());
        assert!(DecrementType::DisabilityIncidence.priority() < DecrementType::Lapse.priority());
    }

    #[test]
    fn test_decrement_type_compatibility() {
        assert!(DecrementType::Mortality.is_compatible_with(&DecrementType::Lapse));
        assert!(DecrementType::Lapse.is_compatible_with(&DecrementType::Mortality));
        assert!(
            !DecrementType::DisabilityIncidence
                .is_compatible_with(&DecrementType::DisabilityTermination)
        );
    }

    #[test]
    fn test_age_range() {
        let range = AgeRange::new(18, 65);
        assert!(range.contains(25));
        assert!(range.contains(18));
        assert!(range.contains(65));
        assert!(!range.contains(17));
        assert!(!range.contains(66));
    }

    #[test]
    fn test_policy_year_range() {
        let range = PolicyYearRange::new(1, 30);
        assert!(range.contains(15));
        assert!(range.contains(1));
        assert!(range.contains(30));
        assert!(!range.contains(0));
        assert!(!range.contains(31));
    }

    #[test]
    fn test_decrement_context_creation() {
        let valuation_date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let issue_date = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();

        let context = DecrementContext::new(valuation_date, issue_date, 30, Sex::Male);

        assert_eq!(context.issue_age, 30);
        // On the 4th anniversary, we're entering policy year 5 (year 1 starts at issue)
        assert_eq!(context.policy_year, 5);
        assert_eq!(context.attained_age, 34);
        assert_eq!(context.sex, Sex::Male);
    }

    // Mock implementation for testing StaticAssumptionRegistry
    #[derive(Debug, Clone)]
    struct MockAssumption {
        name: String,
        rate: f64,
        min_age: u32,
        max_age: u32,
    }

    impl StaticAssumption for MockAssumption {
        type LookupParams = u32; // Just use age as the param

        fn base_rate(&self, age: &Self::LookupParams) -> Option<f64> {
            if *age >= self.min_age && *age <= self.max_age {
                Some(self.rate)
            } else {
                None
            }
        }

        fn coverage_range(&self) -> (AgeRange, PolicyYearRange) {
            (
                AgeRange::new(self.min_age, self.max_age),
                PolicyYearRange::new(1, 100),
            )
        }

        fn validate(&self) -> Result<(), DecrementError> {
            if self.rate < 0.0 || self.rate > 1.0 {
                Err(DecrementError::ValidationError {
                    component: self.name.clone(),
                    reason: "Rate must be between 0.0 and 1.0".to_string(),
                })
            } else {
                Ok(())
            }
        }

        fn description(&self) -> String {
            self.name.clone()
        }
    }

    #[test]
    fn test_registry_new() {
        let registry: StaticAssumptionRegistry<MockAssumption> = StaticAssumptionRegistry::new();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn test_registry_with_capacity() {
        let registry: StaticAssumptionRegistry<MockAssumption> =
            StaticAssumptionRegistry::with_capacity(10);
        assert!(registry.is_empty());
    }

    #[test]
    fn test_registry_insert_and_get() {
        let mut registry = StaticAssumptionRegistry::new();

        let table1 = MockAssumption {
            name: "Test1".to_string(),
            rate: 0.01,
            min_age: 20,
            max_age: 65,
        };

        let previous = registry.insert("Test1".to_string(), table1);
        assert!(previous.is_none());
        assert_eq!(registry.len(), 1);

        let retrieved = registry.get("Test1");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().name, "Test1");
    }

    #[test]
    fn test_registry_insert_duplicate() {
        let mut registry = StaticAssumptionRegistry::new();

        let table1 = MockAssumption {
            name: "Test1".to_string(),
            rate: 0.01,
            min_age: 20,
            max_age: 65,
        };

        let table2 = MockAssumption {
            name: "Test1_Updated".to_string(),
            rate: 0.02,
            min_age: 25,
            max_age: 70,
        };

        registry.insert("Test1".to_string(), table1);
        let previous = registry.insert("Test1".to_string(), table2);

        assert!(previous.is_some());
        assert_eq!(previous.unwrap().rate, 0.01);
        assert_eq!(registry.get("Test1").unwrap().rate, 0.02);
    }

    #[test]
    fn test_registry_contains() {
        let mut registry = StaticAssumptionRegistry::new();

        let table = MockAssumption {
            name: "Test".to_string(),
            rate: 0.01,
            min_age: 20,
            max_age: 65,
        };

        assert!(!registry.contains("Test"));
        registry.insert("Test".to_string(), table);
        assert!(registry.contains("Test"));
        assert!(!registry.contains("NotExist"));
    }

    #[test]
    fn test_registry_remove() {
        let mut registry = StaticAssumptionRegistry::new();

        let table = MockAssumption {
            name: "Test".to_string(),
            rate: 0.01,
            min_age: 20,
            max_age: 65,
        };

        registry.insert("Test".to_string(), table);
        assert_eq!(registry.len(), 1);

        let removed = registry.remove("Test");
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().name, "Test");
        assert_eq!(registry.len(), 0);

        let not_found = registry.remove("NotExist");
        assert!(not_found.is_none());
    }

    #[test]
    fn test_registry_keys() {
        let mut registry = StaticAssumptionRegistry::new();

        registry.insert(
            "Table1".to_string(),
            MockAssumption {
                name: "T1".to_string(),
                rate: 0.01,
                min_age: 20,
                max_age: 65,
            },
        );
        registry.insert(
            "Table2".to_string(),
            MockAssumption {
                name: "T2".to_string(),
                rate: 0.02,
                min_age: 25,
                max_age: 70,
            },
        );

        let keys: Vec<_> = registry.keys().collect();
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&&"Table1".to_string()));
        assert!(keys.contains(&&"Table2".to_string()));
    }

    #[test]
    fn test_registry_iter() {
        let mut registry = StaticAssumptionRegistry::new();

        registry.insert(
            "Table1".to_string(),
            MockAssumption {
                name: "T1".to_string(),
                rate: 0.01,
                min_age: 20,
                max_age: 65,
            },
        );

        for (name, table) in registry.iter() {
            assert_eq!(name, "Table1");
            assert_eq!(table.name, "T1");
        }
    }

    #[test]
    fn test_registry_clear() {
        let mut registry = StaticAssumptionRegistry::new();

        registry.insert(
            "Table1".to_string(),
            MockAssumption {
                name: "T1".to_string(),
                rate: 0.01,
                min_age: 20,
                max_age: 65,
            },
        );
        registry.insert(
            "Table2".to_string(),
            MockAssumption {
                name: "T2".to_string(),
                rate: 0.02,
                min_age: 25,
                max_age: 70,
            },
        );

        assert_eq!(registry.len(), 2);
        registry.clear();
        assert_eq!(registry.len(), 0);
        assert!(registry.is_empty());
    }

    #[test]
    fn test_registry_validate_all_success() {
        let mut registry = StaticAssumptionRegistry::new();

        registry.insert(
            "Valid1".to_string(),
            MockAssumption {
                name: "V1".to_string(),
                rate: 0.01,
                min_age: 20,
                max_age: 65,
            },
        );
        registry.insert(
            "Valid2".to_string(),
            MockAssumption {
                name: "V2".to_string(),
                rate: 0.5,
                min_age: 25,
                max_age: 70,
            },
        );

        assert!(registry.validate_all().is_ok());
    }

    #[test]
    fn test_registry_validate_all_failure() {
        let mut registry = StaticAssumptionRegistry::new();

        registry.insert(
            "Valid".to_string(),
            MockAssumption {
                name: "V".to_string(),
                rate: 0.5,
                min_age: 20,
                max_age: 65,
            },
        );
        registry.insert(
            "Invalid".to_string(),
            MockAssumption {
                name: "I".to_string(),
                rate: 1.5, // Invalid rate
                min_age: 25,
                max_age: 70,
            },
        );

        let result = registry.validate_all();
        assert!(result.is_err());

        let errors = result.unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, "Invalid");
    }

    #[test]
    fn test_registry_default() {
        let registry: StaticAssumptionRegistry<MockAssumption> = Default::default();
        assert!(registry.is_empty());
    }

    // ========================================================================
    // ScenarioContext tests
    // ========================================================================

    #[test]
    fn test_scenario_context_new() {
        let context = ScenarioContext::new();
        assert!(context.is_empty());
    }

    #[test]
    fn test_scenario_context_float_params() {
        let mut context = ScenarioContext::new();

        context.set_float("fund_performance", 0.15);
        context.set_float("equity_shock", -0.30);

        assert_eq!(context.get_float("fund_performance"), Some(0.15));
        assert_eq!(context.get_float("equity_shock"), Some(-0.30));
        assert_eq!(context.get_float("nonexistent"), None);
        assert!(!context.is_empty());
    }

    #[test]
    fn test_scenario_context_int_params() {
        let mut context = ScenarioContext::new();

        context.set_int("policy_month", 137);
        context.set_int("calendar_year", 2025);

        assert_eq!(context.get_int("policy_month"), Some(137));
        assert_eq!(context.get_int("calendar_year"), Some(2025));
        assert_eq!(context.get_int("nonexistent"), None);
    }

    #[test]
    fn test_scenario_context_bool_params() {
        let mut context = ScenarioContext::new();

        context.set_bool("in_the_money", true);
        context.set_bool("surrender_charge_active", false);

        assert_eq!(context.get_bool("in_the_money"), Some(true));
        assert_eq!(context.get_bool("surrender_charge_active"), Some(false));
        assert_eq!(context.get_bool("nonexistent"), None);
    }

    #[test]
    fn test_scenario_context_string_params() {
        let mut context = ScenarioContext::new();

        context.set_string("scenario_name", "Base");
        context.set_string("economic_regime", "RecessionDeep");

        assert_eq!(context.get_string("scenario_name"), Some("Base"));
        assert_eq!(context.get_string("economic_regime"), Some("RecessionDeep"));
        assert_eq!(context.get_string("nonexistent"), None);
    }

    #[test]
    fn test_scenario_context_mixed_params() {
        let mut context = ScenarioContext::new();

        context.set_float("fund_performance", 0.12);
        context.set_int("policy_month", 50);
        context.set_bool("in_the_money", true);
        context.set_string("scenario_name", "Stress");

        assert_eq!(context.get_float("fund_performance"), Some(0.12));
        assert_eq!(context.get_int("policy_month"), Some(50));
        assert_eq!(context.get_bool("in_the_money"), Some(true));
        assert_eq!(context.get_string("scenario_name"), Some("Stress"));
    }

    #[test]
    fn test_scenario_context_clear() {
        let mut context = ScenarioContext::new();

        context.set_float("fund_performance", 0.12);
        context.set_int("policy_month", 50);
        assert!(!context.is_empty());

        context.clear();
        assert!(context.is_empty());
        assert_eq!(context.get_float("fund_performance"), None);
        assert_eq!(context.get_int("policy_month"), None);
    }

    #[test]
    fn test_scenario_context_default() {
        let context: ScenarioContext = Default::default();
        assert!(context.is_empty());
    }

    // ========================================================================
    // DynamicAssumption tests
    // ========================================================================

    // Mock dynamic assumption for testing
    #[derive(Debug, Clone)]
    struct MockDynamicAssumption {
        base: MockAssumption,
        sensitivity: f64, // Sensitivity to equity shocks
    }

    impl DynamicAssumption for MockDynamicAssumption {
        type BaseAssumption = MockAssumption;
        type LookupParams = u32;

        fn base_assumption(&self) -> &Self::BaseAssumption {
            &self.base
        }

        fn adjusted_rate(
            &self,
            params: &Self::LookupParams,
            context: &ScenarioContext,
        ) -> Option<f64> {
            // Get base rate
            let base_rate = self.base.base_rate(params)?;

            // Apply equity shock adjustment if present
            let equity_shock = context.get_float("equity_shock").unwrap_or(0.0);
            let adjustment_factor = 1.0 + (equity_shock * self.sensitivity);

            // Clamp to valid range
            let adjusted = (base_rate * adjustment_factor).clamp(0.0, 1.0);
            Some(adjusted)
        }

        fn description(&self) -> String {
            format!(
                "Dynamic (sensitivity: {:.2}): {}",
                self.sensitivity,
                self.base.description()
            )
        }
    }

    #[test]
    fn test_dynamic_assumption_base_rate() {
        let base = MockAssumption {
            name: "Base".to_string(),
            rate: 0.10,
            min_age: 20,
            max_age: 65,
        };

        let dynamic = MockDynamicAssumption {
            base,
            sensitivity: 0.5,
        };

        assert_eq!(dynamic.base_assumption().name, "Base");
        assert_eq!(dynamic.base_assumption().rate, 0.10);
    }

    #[test]
    fn test_dynamic_assumption_no_shock() {
        let base = MockAssumption {
            name: "Base".to_string(),
            rate: 0.10,
            min_age: 20,
            max_age: 65,
        };

        let dynamic = MockDynamicAssumption {
            base,
            sensitivity: 0.5,
        };

        let context = ScenarioContext::new(); // Empty context
        let rate = dynamic.adjusted_rate(&35, &context);

        assert_eq!(rate, Some(0.10)); // No adjustment, returns base rate
    }

    #[test]
    fn test_dynamic_assumption_negative_shock() {
        let base = MockAssumption {
            name: "Base".to_string(),
            rate: 0.10,
            min_age: 20,
            max_age: 65,
        };

        let dynamic = MockDynamicAssumption {
            base,
            sensitivity: 0.5,
        };

        let mut context = ScenarioContext::new();
        context.set_float("equity_shock", -0.30); // 30% decline

        let rate = dynamic.adjusted_rate(&35, &context);

        // Expected: 0.10 * (1.0 + (-0.30 * 0.5)) = 0.10 * 0.85 = 0.085
        assert_eq!(rate, Some(0.085));
    }

    #[test]
    fn test_dynamic_assumption_positive_shock() {
        let base = MockAssumption {
            name: "Base".to_string(),
            rate: 0.10,
            min_age: 20,
            max_age: 65,
        };

        let dynamic = MockDynamicAssumption {
            base,
            sensitivity: 0.5,
        };

        let mut context = ScenarioContext::new();
        context.set_float("equity_shock", 0.20); // 20% gain

        let rate = dynamic.adjusted_rate(&35, &context);

        // Expected: 0.10 * (1.0 + (0.20 * 0.5)) = 0.10 * 1.10 = 0.11
        // Use approximate equality for floating point
        assert!(rate.is_some());
        assert!((rate.unwrap() - 0.11).abs() < 1e-10);
    }

    #[test]
    fn test_dynamic_assumption_clamping() {
        let base = MockAssumption {
            name: "Base".to_string(),
            rate: 0.80,
            min_age: 20,
            max_age: 65,
        };

        let dynamic = MockDynamicAssumption {
            base,
            sensitivity: 1.0, // High sensitivity
        };

        let mut context = ScenarioContext::new();
        context.set_float("equity_shock", 0.50); // 50% gain

        let rate = dynamic.adjusted_rate(&35, &context);

        // Expected: 0.80 * (1.0 + (0.50 * 1.0)) = 0.80 * 1.50 = 1.20
        // But clamped to 1.0
        assert_eq!(rate, Some(1.0));
    }

    #[test]
    fn test_dynamic_assumption_out_of_range() {
        let base = MockAssumption {
            name: "Base".to_string(),
            rate: 0.10,
            min_age: 20,
            max_age: 65,
        };

        let dynamic = MockDynamicAssumption {
            base,
            sensitivity: 0.5,
        };

        let mut context = ScenarioContext::new();
        context.set_float("equity_shock", -0.30);

        // Age outside range
        let rate = dynamic.adjusted_rate(&70, &context);
        assert_eq!(rate, None);
    }

    #[test]
    fn test_dynamic_assumption_validate() {
        let base = MockAssumption {
            name: "Base".to_string(),
            rate: 0.50,
            min_age: 20,
            max_age: 65,
        };

        let dynamic = MockDynamicAssumption {
            base,
            sensitivity: 0.5,
        };

        assert!(dynamic.validate().is_ok());
    }

    #[test]
    fn test_dynamic_assumption_description() {
        let base = MockAssumption {
            name: "TestBase".to_string(),
            rate: 0.10,
            min_age: 20,
            max_age: 65,
        };

        let dynamic = MockDynamicAssumption {
            base,
            sensitivity: 0.75,
        };

        let desc = dynamic.description();
        assert!(desc.contains("Dynamic"));
        assert!(desc.contains("0.75"));
    }
}
