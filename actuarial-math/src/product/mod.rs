//! Product Library
//!
//! A product-as-workbook architecture where each product is a self-contained
//! Rust module with its own input variables, output variables, and calculation
//! logic. Products yield standardized cash flows that the framework converts
//! to accounting transactions.
//!
//! # Architecture
//!
//! - [`ProductDefinition`] — the "workbook template" (factory). Registered in
//!   a library, creates projection instances from policy inputs and assumptions.
//! - [`ProductProjection`] — a "live projection" instance (iterator). Owns its
//!   state, advances period by period, yields standardized [`PeriodCashFlows`].
//!
//! Products don't know about the accounting layer. The framework doesn't know
//! about product internals.
//!
//! # Creating a New Product
//!
//! 1. Copy an existing product file (e.g., `term_life.rs`)
//! 2. Modify the calculation logic and input/output variables
//! 3. Register the new product with a distinct product code in [`ProductLibrary`]
//!
//! # Example
//!
//! ```rust,ignore
//! use actuarial_math::product::{
//!     ProductLibrary, TermLifeDefinition, PolicyInputs, SimpleAssumptionSet,
//! };
//!
//! let mut library = ProductLibrary::new();
//! library.register(Arc::new(TermLifeDefinition::new("TERM_20", 20)));
//!
//! let product = library.get("TERM_20").unwrap();
//! let projection = product.create_projection(&policy, &assumptions, start_date)?;
//! ```

pub mod mappings;
pub mod projection_item;
pub mod term_life;
pub mod whole_life;

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json;
use uuid::Uuid;

use crate::decrement::lapse::LapseTable;
use crate::error::{ActuarialError, ActuarialResult};
use crate::mortality::MortalityAssumptionSet;

// Re-export product definitions for convenience
pub use mappings::{AlmSection, ProductMappingConfig, ProductSection};
pub use projection_item::{
    Counterpart, EXCLUDED_FIELDS, Emitter, EmitterKind, ItemDirection, ProjectionItem,
};
pub use term_life::TermLifeDefinition;
pub use whole_life::WholeLifeDefinition;

// ============================================================================
// Cash Flow Categories (Universal Output Contract)
// ============================================================================

/// Universal output categories for product cash flows.
///
/// Standard categories cover the common insurance cash flows. Products
/// can declare additional categories via `Custom(String)` for
/// product-specific items (e.g., COI charges, expense charges).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CashFlowCategory {
    /// Premium income from policyholder
    PremiumReceived,
    /// Death benefit claim payment
    DeathClaim,
    /// Surrender/withdrawal benefit
    SurrenderBenefit,
    /// Maturity endowment — the account value (net of any loan) paid to a
    /// contract that reaches `maturity_age`. Outgo; ceded pro-rata under
    /// coinsurance like every other benefit. No default account mapping yet
    /// (the chart carries no maturity-benefit code), so the ledger bridge
    /// skips it until one is configured.
    MaturityBenefit,
    /// Change in policy reserves
    ReserveChange,
    /// Realized capital gain/(loss) from forced asset sales
    /// (reinvest-liquidation R5). Amounts are positive; direction is set
    /// explicitly (gain = Income, loss = Outgo).
    RealizedCapitalGainLoss,
    /// Product-specific category (e.g., "coi_charge", "expense_charge")
    Custom(String),
}

impl CashFlowCategory {
    /// Parse a category from a string, recognizing standard names.
    pub fn from_str_flexible(s: &str) -> Self {
        match s {
            "PremiumReceived" | "premium_received" | "premium" => Self::PremiumReceived,
            "DeathClaim" | "death_claim" | "death_benefit" => Self::DeathClaim,
            "SurrenderBenefit" | "surrender_benefit" | "surrender" => Self::SurrenderBenefit,
            "MaturityBenefit" | "maturity_benefit" | "maturity" | "endowment" => {
                Self::MaturityBenefit
            }
            "ReserveChange" | "reserve_change" | "reserves" => Self::ReserveChange,
            "RealizedCapitalGainLoss" | "realized_capital_gain_loss" | "realized_gl" => {
                Self::RealizedCapitalGainLoss
            }
            other => Self::Custom(other.to_string()),
        }
    }

    /// Whether this category represents income (premium) vs. outgo (claims, benefits).
    ///
    /// Used by the transaction generator to determine debit/credit direction.
    pub fn is_income(&self) -> bool {
        matches!(self, Self::PremiumReceived)
    }

    /// Name of the ceded-reserve category the coinsurance bridge emits.
    pub const CEDED_RESERVE_CHANGE: &'static str = "ceded_reserve_change";

    /// Whether this category is a movement in a policy reserve rather than a
    /// cash flow.
    ///
    /// A reserve movement never touches cash. It posts between the reserve
    /// liability and the summary-of-operations reserve line — SSAP No. 51R
    /// ¶35, the change in reserves is reflected in operations — so the
    /// transaction generator needs a reserve-expense account for it and
    /// refuses to post it against cash.
    pub fn is_reserve_movement(&self) -> bool {
        matches!(self, Self::ReserveChange)
            || matches!(self, Self::Custom(name) if name == Self::CEDED_RESERVE_CHANGE)
    }

    /// Borrow the canonical display string for this category without allocating.
    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::PremiumReceived => "PremiumReceived",
            Self::DeathClaim => "DeathClaim",
            Self::SurrenderBenefit => "SurrenderBenefit",
            Self::MaturityBenefit => "MaturityBenefit",
            Self::RealizedCapitalGainLoss => "RealizedCapitalGainLoss",
            Self::ReserveChange => "ReserveChange",
            Self::Custom(name) => name.as_str(),
        }
    }
}

impl std::fmt::Display for CashFlowCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ============================================================================
// Lifecycle Events
// ============================================================================

/// A lifecycle event that occurred during a projection period.
///
/// Events are informational/structural — they do not produce accounting
/// transactions (those come from cash flows). Events provide context for
/// audit trails, regulatory reporting, and downstream consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleEvent {
    /// Premium payment is due this period.
    PremiumDue,
    /// Policy anniversary (year boundary, significant for monthly UL projections).
    PolicyAnniversary { policy_year: u32 },
    /// Policy terminated this period.
    PolicyTerminated { reason: TerminationReason },
}

impl std::fmt::Display for LifecycleEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PremiumDue => write!(f, "PremiumDue"),
            Self::PolicyAnniversary { policy_year } => {
                write!(f, "PolicyAnniversary(year={})", policy_year)
            }
            Self::PolicyTerminated { reason } => write!(f, "PolicyTerminated({})", reason),
        }
    }
}

/// Reason a policy was terminated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminationReason {
    /// Lapsed due to non-payment or insufficient account value.
    Lapsed,
    /// Reached end of coverage term.
    Matured,
    /// Fully decremented (all lives have died or lapsed).
    FullyDecremented,
    /// Surrendered by policyholder.
    Surrendered,
}

impl std::fmt::Display for TerminationReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lapsed => write!(f, "Lapsed"),
            Self::Matured => write!(f, "Matured"),
            Self::FullyDecremented => write!(f, "FullyDecremented"),
            Self::Surrendered => write!(f, "Surrendered"),
        }
    }
}

// ============================================================================
// Cash Flow Item and Period
// ============================================================================

/// Direction of a cash flow for transaction generation.
///
/// When set on a `CashFlowItem`, overrides the default direction
/// inferred from `CashFlowCategory::is_income()`. This is essential
/// for reinsurance ceded flows where the direction depends on the
/// treaty mechanics, not the category name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CashFlowDirection {
    /// Cash flowing in (e.g., reinsurance recoveries, ceding commission).
    Income,
    /// Cash flowing out (e.g., ceded premium, YRT premium).
    Outgo,
}

/// A single cash flow item with its category and amount.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CashFlowItem {
    /// The category of this cash flow
    pub category: CashFlowCategory,
    /// Amount (positive for outflows/income)
    pub amount: f64,
    /// Optional override for the DR/CR direction.
    /// When `None`, the transaction generator infers direction from `category.is_income()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<CashFlowDirection>,
    /// What produced this flow, when it is finer than the transaction's own
    /// origin.
    ///
    /// One block-month transaction mixes emitters — the item entries come from
    /// the aggregated policy march, `expenses_paid` from a block adjustment,
    /// realized gains from the asset model — so the emitter cannot live on the
    /// transaction. `None` means "whatever the transaction is", which the
    /// generator fills in from the policy or block it was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitter: Option<Emitter>,
}

impl CashFlowItem {
    /// Say what produced this flow.
    pub fn from_emitter(mut self, emitter: Emitter) -> Self {
        self.emitter = Some(emitter);
        self
    }

    /// Create a new cash flow item (direction inferred from category).
    pub fn new(category: CashFlowCategory, amount: f64) -> Self {
        Self {
            category,
            amount,
            direction: None,
            emitter: None,
        }
    }

    /// Create a cash flow item with an explicit direction.
    pub fn with_direction(
        category: CashFlowCategory,
        amount: f64,
        direction: CashFlowDirection,
    ) -> Self {
        Self {
            category,
            amount,
            direction: Some(direction),
            emitter: None,
        }
    }
}

/// Cash flows for a single projection period.
///
/// This is the universal output format that all products yield from
/// their `advance()` method.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeriodCashFlows {
    /// Period number (1-indexed)
    pub period_number: u32,
    /// Projection date for this period
    pub projection_date: NaiveDate,
    /// Cash flow items for this period
    pub items: Vec<CashFlowItem>,
    /// Lifecycle events that occurred during this period.
    #[serde(default)]
    pub events: Vec<LifecycleEvent>,
}

impl PeriodCashFlows {
    /// Create an empty period.
    pub fn new(period_number: u32, projection_date: NaiveDate) -> Self {
        Self {
            period_number,
            projection_date,
            items: Vec::new(),
            events: Vec::new(),
        }
    }

    /// Add a cash flow item.
    pub fn add(&mut self, category: CashFlowCategory, amount: f64) {
        self.items.push(CashFlowItem::new(category, amount));
    }

    /// Record a lifecycle event for this period.
    pub fn add_event(&mut self, event: LifecycleEvent) {
        self.events.push(event);
    }

    /// Get the total amount for a specific category.
    pub fn amount_for(&self, category: &CashFlowCategory) -> f64 {
        self.items
            .iter()
            .filter(|item| &item.category == category)
            .map(|item| item.amount)
            .sum()
    }

    /// Whether this period has any non-zero cash flows.
    pub fn has_cash_flows(&self) -> bool {
        self.items.iter().any(|item| item.amount.abs() > 1e-10)
    }

    /// Whether any lifecycle events occurred this period.
    pub fn has_events(&self) -> bool {
        !self.events.is_empty()
    }
}

// ============================================================================
// Projection Summary
// ============================================================================

/// Summary statistics from a completed projection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProductProjectionSummary {
    /// Total number of periods projected
    pub total_periods: u32,
    /// Net present value of all cash flows
    pub npv: f64,
    /// Present value of premium income
    pub pv_premiums: f64,
    /// Present value of benefits (death + surrender)
    pub pv_benefits: f64,
    /// Reason for early termination, if any
    pub termination_reason: Option<String>,
    /// Product-specific parameter data
    pub product_params: Option<serde_json::Value>,
}

// ============================================================================
// Core Traits
// ============================================================================

/// A live projection instance that yields periods from a completed projection.
///
/// This is the "live workbook" — it owns its state and advances through time.
/// Products pre-compute the full projection at creation; `advance()` iterates
/// the pre-computed results.
pub trait ProductProjection: Send {
    /// Advance to the next period. Returns `None` when the projection is complete.
    fn advance(&mut self) -> Option<PeriodCashFlows>;

    /// Get summary statistics after the projection is complete (or at any point).
    fn summary(&self) -> ProductProjectionSummary;

    /// Get product-specific detail for the current period.
    /// Returns `None` by default; products can override to provide
    /// additional information (e.g., account values, in-force counts).
    fn period_detail(&self) -> Option<serde_json::Value> {
        None
    }
}

/// A product definition that acts as a factory for projection instances.
///
/// This is the "workbook template" — it's registered in the [`ProductLibrary`]
/// and creates new projection instances from policy inputs and assumptions.
pub trait ProductDefinition: Send + Sync {
    /// Unique product code (e.g., "TERM_20", "WL_20PAY", "UL_BASIC")
    fn product_code(&self) -> &str;

    /// Human-readable product name
    fn product_name(&self) -> &str;

    /// Product description
    fn description(&self) -> &str;

    /// Create a new projection instance from policy inputs and assumptions.
    fn create_projection(
        &self,
        policy: &PolicyInputs,
        assumptions: &dyn AssumptionSet,
        start_date: NaiveDate,
    ) -> ActuarialResult<Box<dyn ProductProjection>>;

    /// Declare the cash flow categories this product produces.
    fn cash_flow_categories(&self) -> Vec<CashFlowCategory>;
}

// ============================================================================
// Policy Inputs (Universal, Product-Agnostic)
// ============================================================================

/// Universal policy input structure.
///
/// Products extract what they need at projection creation time.
/// Product-specific fields go in the `product_params` map.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyInputs {
    /// Unique policy identifier
    pub policy_id: Uuid,
    /// Policy issue date
    pub issue_date: NaiveDate,
    /// Issue age of the insured
    pub issue_age: u32,
    /// Gender of the insured
    pub gender: String,
    /// Risk class
    pub risk_class: String,
    /// Face amount (death benefit)
    pub face_amount: f64,
    /// Annual premium
    pub premium: f64,
    /// Product-specific parameter fields
    pub product_params: HashMap<String, serde_json::Value>,
}

impl PolicyInputs {
    /// Create new policy inputs with required fields.
    pub fn new(
        policy_id: Uuid,
        issue_date: NaiveDate,
        issue_age: u32,
        face_amount: f64,
        premium: f64,
    ) -> Self {
        Self {
            policy_id,
            issue_date,
            issue_age,
            gender: "M".to_string(),
            risk_class: "Standard".to_string(),
            face_amount,
            premium,
            product_params: HashMap::new(),
        }
    }

    /// Set the gender.
    pub fn with_gender(mut self, gender: impl Into<String>) -> Self {
        self.gender = gender.into();
        self
    }

    /// Set the risk class.
    pub fn with_risk_class(mut self, risk_class: impl Into<String>) -> Self {
        self.risk_class = risk_class.into();
        self
    }

    /// Add a product-specific parameter field.
    pub fn with_product_param(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.product_params.insert(key.into(), value);
        self
    }

    /// Get a typed value from the product parameter fields.
    ///
    /// Returns `None` if the key doesn't exist or can't be deserialized.
    pub fn get_product_param<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.product_params
            .get(key)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// Get a typed value from the product parameter fields, or return an error.
    pub fn require_product_param<T: DeserializeOwned>(&self, key: &str) -> ActuarialResult<T> {
        self.product_params
            .get(key)
            .ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "Required field '{}' not found in product_params",
                    key
                ))
            })
            .and_then(|v| {
                serde_json::from_value(v.clone()).map_err(|e| {
                    ActuarialError::MissingData(format!("Field '{}' has wrong type: {}", key, e))
                })
            })
    }
}

// ============================================================================
// Assumption Set (Product-Agnostic)
// ============================================================================

/// Product-agnostic assumption provider.
///
/// Products extract the assumptions they need during projection creation.
/// Different deployments can implement this trait with different data sources.
pub trait AssumptionSet: Send + Sync {
    /// Mortality assumptions (required for life products).
    fn mortality(&self) -> Option<&MortalityAssumptionSet>;

    /// Lapse assumptions (optional).
    fn lapse(&self) -> Option<&LapseTable>;

    /// Annual discount rate for present value calculations.
    fn discount_rate(&self) -> f64;

    /// Credited interest rate (required for UL/VUL products).
    fn credited_rate(&self) -> Option<f64> {
        None
    }

    /// Maximum number of projection periods.
    fn max_periods(&self) -> Option<u32> {
        None
    }

    /// Get a product-specific assumption value.
    fn get_product_param(&self, _key: &str) -> Option<serde_json::Value> {
        None
    }
}

/// Simple implementation of [`AssumptionSet`] for testing and basic usage.
pub struct SimpleAssumptionSet {
    mortality: MortalityAssumptionSet,
    lapse: Option<LapseTable>,
    discount_rate: f64,
    credited_rate: Option<f64>,
    max_periods: Option<u32>,
}

impl SimpleAssumptionSet {
    /// Create a new assumption set with mortality and discount rate.
    pub fn new(mortality: MortalityAssumptionSet, discount_rate: f64) -> Self {
        Self {
            mortality,
            lapse: None,
            discount_rate,
            credited_rate: None,
            max_periods: None,
        }
    }

    /// Add lapse assumptions.
    pub fn with_lapse(mut self, lapse: LapseTable) -> Self {
        self.lapse = Some(lapse);
        self
    }

    /// Set the credited interest rate (for UL products).
    pub fn with_credited_rate(mut self, rate: f64) -> Self {
        self.credited_rate = Some(rate);
        self
    }

    /// Set the maximum number of projection periods.
    pub fn with_max_periods(mut self, periods: u32) -> Self {
        self.max_periods = Some(periods);
        self
    }
}

impl AssumptionSet for SimpleAssumptionSet {
    fn mortality(&self) -> Option<&MortalityAssumptionSet> {
        Some(&self.mortality)
    }

    fn lapse(&self) -> Option<&LapseTable> {
        self.lapse.as_ref()
    }

    fn discount_rate(&self) -> f64 {
        self.discount_rate
    }

    fn credited_rate(&self) -> Option<f64> {
        self.credited_rate
    }

    fn max_periods(&self) -> Option<u32> {
        self.max_periods
    }
}

// ============================================================================
// Product Library (Registry)
// ============================================================================

/// Registry of available product definitions.
///
/// Populated at startup, queried by the projection engine to create
/// Constructor for one product `kind`, registered by whichever crate owns that
/// product's mechanics.
///
/// Takes the product code and its `[products.<CODE>]` declaration, and returns
/// a definition. Errors name the product code so a bad declaration is
/// attributable at load rather than at the first policy that needs it.
pub type ProductKindCtor =
    Box<dyn Fn(&str, &ProductSection) -> ActuarialResult<Arc<dyn ProductDefinition>> + Send + Sync>;

/// The product mechanisms available to configuration.
///
/// Configuration selects among these by name and parameterises them; it cannot
/// define a new one. That is the seam: an instance is data, a mechanism is code.
///
/// Each crate registers the kinds whose mechanics it owns — `actuarial-math`
/// contributes the fixed-engine products here, and a crate that owns another
/// engine registers its own. Nothing has to enumerate products from two engines
/// in one place.
#[derive(Default)]
pub struct ProductKinds {
    ctors: HashMap<String, ProductKindCtor>,
}

impl ProductKinds {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a kind. A duplicate name replaces the earlier registration.
    pub fn register<F>(&mut self, kind: &str, ctor: F)
    where
        F: Fn(&str, &ProductSection) -> ActuarialResult<Arc<dyn ProductDefinition>>
            + Send
            + Sync
            + 'static,
    {
        self.ctors.insert(kind.to_string(), Box::new(ctor));
    }

    /// Registered kind names, sorted — used to make "unknown kind" errors
    /// actionable rather than merely correct.
    pub fn names(&self) -> Vec<&str> {
        let mut n: Vec<&str> = self.ctors.keys().map(String::as_str).collect();
        n.sort_unstable();
        n
    }

    fn build(
        &self,
        code: &str,
        section: &ProductSection,
    ) -> ActuarialResult<Arc<dyn ProductDefinition>> {
        if section.kind.is_empty() {
            return Err(ActuarialError::MissingData(format!(
                "product '{code}' does not declare a `kind`; every product must name its mechanism (one of: {})",
                self.names().join(", ")
            )));
        }
        let ctor = self.ctors.get(&section.kind).ok_or_else(|| {
            ActuarialError::MissingData(format!(
                "product '{code}' declares unknown kind '{}'; registered kinds are: {}",
                section.kind,
                self.names().join(", ")
            ))
        })?;
        ctor(code, section)
    }
}

/// Register the product kinds whose mechanics live in this crate.
///
/// Universal life is deliberately absent: its adapter drives
/// `FlexibleProductEngine` and now lives in `flexible_engine::workbook_ul`, which
/// registers its own kind. A composition root that needs UL calls both
/// (`spec/separate-flexible-crate` design.md hard case 5).
///
/// Both drive the monthly policy-month driver. A product built on another engine is
/// registered by the crate that owns that engine.
pub fn register_kinds(kinds: &mut ProductKinds) {
    term_life::register_kind(kinds);
    whole_life::register_kind(kinds);
    // The variable annuity projects on the block path; its definition exists
    // so a mapping file that declares one still loads here (spec/variable-annuity D-4).
    crate::annuity::template::register_kind(kinds);
    // And the fixed annuity, on the same family (spec/fixed-annuity REQ-301).
    crate::annuity::fixed_template::register_kind(kinds);
    // And RILA / ILVA, on the same deferred-annuity family (spec/rila, issue #158).
    crate::annuity::rila_template::register_kind(kinds);
    // So does ISWL, which projects on the block path too (spec/iswl T-302).
    crate::policy_month::iswl_template::register_kind(kinds);
    crate::policy_month::par_wl_template::register_kind(kinds);
}

/// projection instances. Products are registered by their unique code.
pub struct ProductLibrary {
    products: HashMap<String, Arc<dyn ProductDefinition>>,
    /// Inforce label -> product code, inverted from each section's
    /// `inforce_types` at load. Replaces a hardcoded match in the binary.
    inforce_index: HashMap<String, String>,
}

// `new_without_default` is allowed deliberately. clippy suggests a `Default`
// impl for any `new()`, but a *default set of products* is exactly what this
// module no longer has: which products exist is declared in
// config/product_mappings.toml and assembled by `from_config`. The previous
// `impl Default` registered six hardcoded products and was one of three places
// that had to agree about the product set; it is gone on purpose. An empty
// `default()` would be no better — it reads like the old behavior to anyone
// who remembers it, and silently yields a library that resolves nothing.
#[allow(clippy::new_without_default)]
impl ProductLibrary {
    /// Create an empty product library.
    pub fn new() -> Self {
        Self {
            products: HashMap::new(),
            inforce_index: HashMap::new(),
        }
    }

    /// Register a product definition.
    ///
    /// If a product with the same code already exists, it is replaced.
    pub fn register(&mut self, product: Arc<dyn ProductDefinition>) {
        self.products
            .insert(product.product_code().to_string(), product);
    }

    /// Look up a product by its code.
    pub fn get(&self, product_code: &str) -> Option<&Arc<dyn ProductDefinition>> {
        self.products.get(product_code)
    }

    /// Build a library from a `ProductMappingConfig` and the registered kinds.
    ///
    /// This is the single place the product set is determined. Everything that
    /// can be wrong with a declaration is caught here, with the offending
    /// product code named, rather than at the first policy that needs it:
    /// an unknown or absent `kind`, a missing or ill-typed parameter, an
    /// inforce label claimed by two products, or a category the product emits
    /// with no account mapping.
    pub fn from_config(
        config: &ProductMappingConfig,
        kinds: &ProductKinds,
    ) -> ActuarialResult<Self> {
        if !config.defaults.is_empty() {
            let mut keys: Vec<&str> = config.defaults.keys().map(String::as_str).collect();
            keys.sort_unstable();
            return Err(ActuarialError::MissingData(format!(
                "[defaults] must be empty — account mappings belong to products, not \
                 inherited. Move these into each product that emits them: {}",
                keys.join(", ")
            )));
        }

        let mut library = Self::new();

        // Sorted so errors surface in a stable order regardless of HashMap
        // iteration, which otherwise makes a failing run hard to reproduce.
        let mut codes: Vec<&String> = config.products.keys().collect();
        codes.sort();

        for code in codes {
            let section = &config.products[code];
            let definition = kinds.build(code, section)?;

            for category in definition.cash_flow_categories() {
                let key = category.to_string();
                let has_mapping = section.accounts.contains_key(&key)
                    || ProjectionItem::from_category(&category)
                        .is_some_and(|item| section.accounts.contains_key(item.field_name()));
                if !has_mapping {
                    return Err(ActuarialError::MissingData(format!(
                        "product '{code}' emits category '{key}' but declares no account \
                         for it; add it under [products.{code}.accounts]"
                    )));
                }
            }
            if !section.accounts.contains_key("cash") {
                return Err(ActuarialError::MissingData(format!(
                    "product '{code}' declares no `cash` account under \
                     [products.{code}.accounts]"
                )));
            }
            // A reserve movement posts against the reserve-expense account,
            // never cash (SSAP No. 51R ¶35), so a product that emits one must
            // say where. Caught here rather than at the first posting.
            if definition
                .cash_flow_categories()
                .iter()
                .any(CashFlowCategory::is_reserve_movement)
                && !section.accounts.contains_key("reserve_expense")
            {
                return Err(ActuarialError::MissingData(format!(
                    "product '{code}' emits a reserve change but declares no \
                     `reserve_expense` account under [products.{code}.accounts]"
                )));
            }

            for label in &section.inforce_types {
                if let Some(existing) = library.inforce_index.get(label) {
                    return Err(ActuarialError::MissingData(format!(
                        "inforce label '{label}' is claimed by both '{existing}' and \
                         '{code}'; a label must resolve to exactly one product"
                    )));
                }
                library
                    .inforce_index
                    .insert(label.clone(), code.to_string());
            }

            library.register(definition);
        }

        Ok(library)
    }

    /// Product code for an inforce record's product-type label, or `None` when
    /// no product claims it.
    ///
    /// Returning `None` for an unmapped label preserves the behavior of the
    /// hardcoded table this replaces.
    pub fn code_for_inforce_type(&self, label: &str) -> Option<&str> {
        self.inforce_index.get(label).map(String::as_str)
    }

    /// Get all registered product codes.
    pub fn product_codes(&self) -> Vec<String> {
        self.products.keys().cloned().collect()
    }

    /// Number of registered products.
    pub fn len(&self) -> usize {
        self.products.len()
    }

    /// Whether the library is empty.
    pub fn is_empty(&self) -> bool {
        self.products.is_empty()
    }

    /// Iterate over all registered products.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<dyn ProductDefinition>)> {
        self.products.iter().map(|(k, v)| (k.as_str(), v))
    }
}

// ============================================================================
// Date Helpers
// ============================================================================

/// Add years to a date (handling leap year edge cases).
pub fn add_years_to_date(date: NaiveDate, years: u32) -> NaiveDate {
    let new_year = date.year() + years as i32;
    NaiveDate::from_ymd_opt(new_year, date.month(), date.day()).unwrap_or_else(|| {
        // Handle Feb 29 edge case
        NaiveDate::from_ymd_opt(new_year, date.month(), 28).unwrap_or(date)
    })
}

/// Returns `true` if `year` is a leap year in the proleptic Gregorian calendar.
#[inline]
pub const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Number of calendar days in `(year, month)` (`month` in `1..=12`).
///
/// Pure arithmetic (no `chrono` runtime state), suitable for both calendar
/// calculations and panic-hook timestamp formatting.
#[inline]
pub const fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Add months to a date, clamping to the target month's true last day when the
/// source day does not exist in the target month (e.g. `2025-01-31 + 1 mo ->
/// 2025-02-28`, `2024-01-31 + 1 mo -> 2024-02-29`, `2025-12-31 + 0 mo ->
/// 2025-12-31`).
pub fn add_months_to_date(date: NaiveDate, months: u32) -> NaiveDate {
    date.checked_add_months(chrono::Months::new(months))
        .unwrap_or(date)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cash_flow_category_from_str() {
        assert_eq!(
            CashFlowCategory::from_str_flexible("PremiumReceived"),
            CashFlowCategory::PremiumReceived
        );
        assert_eq!(
            CashFlowCategory::from_str_flexible("premium"),
            CashFlowCategory::PremiumReceived
        );
        assert_eq!(
            CashFlowCategory::from_str_flexible("coi_charge"),
            CashFlowCategory::Custom("coi_charge".to_string())
        );
    }

    #[test]
    fn test_cash_flow_category_is_income() {
        assert!(CashFlowCategory::PremiumReceived.is_income());
        assert!(!CashFlowCategory::DeathClaim.is_income());
        assert!(!CashFlowCategory::SurrenderBenefit.is_income());
        assert!(!CashFlowCategory::Custom("coi_charge".to_string()).is_income());
    }

    #[test]
    fn test_cash_flow_category_display() {
        assert_eq!(
            CashFlowCategory::PremiumReceived.to_string(),
            "PremiumReceived"
        );
        assert_eq!(
            CashFlowCategory::Custom("coi_charge".to_string()).to_string(),
            "coi_charge"
        );
    }

    #[test]
    fn test_period_cash_flows() {
        let date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut period = PeriodCashFlows::new(1, date);
        period.add(CashFlowCategory::PremiumReceived, 1000.0);
        period.add(CashFlowCategory::DeathClaim, 500.0);
        period.add(CashFlowCategory::SurrenderBenefit, 0.0);

        assert_eq!(
            period.amount_for(&CashFlowCategory::PremiumReceived),
            1000.0
        );
        assert_eq!(period.amount_for(&CashFlowCategory::DeathClaim), 500.0);
        assert!(period.has_cash_flows());
    }

    #[test]
    fn test_period_cash_flows_empty() {
        let date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut period = PeriodCashFlows::new(1, date);
        period.add(CashFlowCategory::PremiumReceived, 0.0);
        period.add(CashFlowCategory::DeathClaim, 0.0);

        assert!(!period.has_cash_flows());
    }

    #[test]
    fn test_lifecycle_events_on_period() {
        let date = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let mut period = PeriodCashFlows::new(1, date);
        assert!(!period.has_events());

        period.add_event(LifecycleEvent::PremiumDue);
        period.add_event(LifecycleEvent::PolicyAnniversary { policy_year: 1 });
        assert!(period.has_events());
        assert_eq!(period.events.len(), 2);
        assert!(period.events.contains(&LifecycleEvent::PremiumDue));
        assert!(
            period
                .events
                .contains(&LifecycleEvent::PolicyAnniversary { policy_year: 1 })
        );
    }

    #[test]
    fn test_lifecycle_event_display() {
        assert_eq!(LifecycleEvent::PremiumDue.to_string(), "PremiumDue");
        assert_eq!(
            LifecycleEvent::PolicyAnniversary { policy_year: 5 }.to_string(),
            "PolicyAnniversary(year=5)"
        );
        assert_eq!(
            LifecycleEvent::PolicyTerminated {
                reason: TerminationReason::Matured
            }
            .to_string(),
            "PolicyTerminated(Matured)"
        );
    }

    #[test]
    fn test_termination_reason_display() {
        assert_eq!(TerminationReason::Lapsed.to_string(), "Lapsed");
        assert_eq!(TerminationReason::Matured.to_string(), "Matured");
        assert_eq!(
            TerminationReason::FullyDecremented.to_string(),
            "FullyDecremented"
        );
        assert_eq!(TerminationReason::Surrendered.to_string(), "Surrendered");
    }

    #[test]
    fn test_policy_inputs_builder() {
        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            5_000.0,
        )
        .with_gender("F")
        .with_risk_class("Preferred")
        .with_product_param("term_years", serde_json::json!(20));

        assert_eq!(policy.issue_age, 35);
        assert_eq!(policy.gender, "F");
        assert_eq!(policy.risk_class, "Preferred");
        assert_eq!(policy.get_product_param::<u32>("term_years"), Some(20));
    }

    #[test]
    fn test_policy_inputs_get_product_param_missing() {
        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            5_000.0,
        );

        assert_eq!(policy.get_product_param::<u32>("nonexistent"), None);
    }

    #[test]
    fn test_policy_inputs_require_product_param() {
        let policy = PolicyInputs::new(
            Uuid::new_v4(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            35,
            500_000.0,
            5_000.0,
        )
        .with_product_param("term_years", serde_json::json!(20));

        assert_eq!(
            policy.require_product_param::<u32>("term_years").unwrap(),
            20
        );
        assert!(policy.require_product_param::<u32>("missing").is_err());
    }

    #[test]
    fn test_product_library() {
        let mut library = ProductLibrary::new();
        assert!(library.is_empty());

        library.register(Arc::new(TermLifeDefinition::new("TERM_20", 20)));
        assert_eq!(library.len(), 1);
        assert!(library.get("TERM_20").is_some());
        assert!(library.get("NONEXISTENT").is_none());
    }

    #[test]
    fn test_add_years_to_date() {
        let date = NaiveDate::from_ymd_opt(2024, 6, 15).unwrap();
        assert_eq!(
            add_years_to_date(date, 5),
            NaiveDate::from_ymd_opt(2029, 6, 15).unwrap()
        );
    }

    #[test]
    fn test_add_years_leap_year() {
        let date = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let result = add_years_to_date(date, 1);
        assert_eq!(result, NaiveDate::from_ymd_opt(2025, 2, 28).unwrap());
    }

    #[test]
    fn test_add_months_to_date() {
        let date = NaiveDate::from_ymd_opt(2024, 1, 15).unwrap();
        assert_eq!(
            add_months_to_date(date, 3),
            NaiveDate::from_ymd_opt(2024, 4, 15).unwrap()
        );
        assert_eq!(
            add_months_to_date(date, 14),
            NaiveDate::from_ymd_opt(2025, 3, 15).unwrap()
        );

        // Month-end preservation (must NOT clamp days 29-31 down to 28).
        let dec31 = NaiveDate::from_ymd_opt(2025, 12, 31).unwrap();
        assert_eq!(add_months_to_date(dec31, 0), dec31);
        assert_eq!(
            add_months_to_date(dec31, 1),
            NaiveDate::from_ymd_opt(2026, 1, 31).unwrap()
        );

        // True month-end clamping for shorter months (non-leap vs leap Feb).
        let jan31_2025 = NaiveDate::from_ymd_opt(2025, 1, 31).unwrap();
        assert_eq!(
            add_months_to_date(jan31_2025, 1),
            NaiveDate::from_ymd_opt(2025, 2, 28).unwrap()
        );
        let jan31_2024 = NaiveDate::from_ymd_opt(2024, 1, 31).unwrap();
        assert_eq!(
            add_months_to_date(jan31_2024, 1),
            NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()
        );
    }

    #[test]
    fn test_days_in_month_and_leap_years() {
        assert!(!is_leap_year(1900));
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(2025));

        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2025, 2), 28);
        assert_eq!(days_in_month(1900, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        assert_eq!(days_in_month(2025, 4), 30);
        assert_eq!(days_in_month(2025, 12), 31);
    }

    /// Every product module's `KIND` must actually be registered.
    ///
    /// Registration living beside each definition is what lets a product move
    /// to another crate with its own wiring, but it also makes it possible to
    /// add a module and forget to call its `register_kind`. That would surface
    /// as "unknown kind 'x'" at config load, far from the cause. Asserting the
    /// exact set here fails at the point the module is added instead.
    #[test]
    fn every_product_module_kind_is_registered() {
        let mut kinds = ProductKinds::new();
        register_kinds(&mut kinds);

        // `names()` is sorted.
        assert_eq!(
            kinds.names(),
            vec![
                crate::annuity::fixed_template::KIND,
                crate::policy_month::iswl_template::KIND,
                crate::policy_month::par_wl_template::KIND,
                crate::annuity::rila_template::KIND,
                term_life::KIND,
                crate::annuity::template::KIND,
                whole_life::KIND
            ],
            "the registered kinds do not match the product modules"
        );
    }

    /// The kind names are part of the config file's contract: renaming one
    /// silently invalidates every [products.*] section that uses it.
    #[test]
    fn kind_names_are_the_configured_ones() {
        assert_eq!(term_life::KIND, "term_life");
        assert_eq!(whole_life::KIND, "whole_life");
        assert_eq!(crate::annuity::template::KIND, "variable_annuity");
        assert_eq!(crate::annuity::rila_template::KIND, "rila");
        assert_eq!(crate::policy_month::iswl_template::KIND, "iswl");
        assert_eq!(crate::annuity::fixed_template::KIND, "fixed_annuity");
    }

    #[test]
    fn product_library_from_config_accepts_snake_case_projection_item_keys() {
        let mut kinds = ProductKinds::new();
        register_kinds(&mut kinds);

        let config = ProductMappingConfig::parse(
            r#"
[products.TERM_SNAKE]
kind = "term_life"
[products.TERM_SNAKE.params]
term_years = 10
[products.TERM_SNAKE.accounts]
cash = "00110100"
reserve_expense = "00514050"
PremiumReceived = "10411001"
death_claims = "00516020"
surrender_benefits = "00516530"
ReserveChange = "00214000"
"#,
        )
        .expect("valid TOML");

        let library = ProductLibrary::from_config(&config, &kinds)
            .expect("snake_case death_claims and surrender_benefits satisfy DeathClaim and SurrenderBenefit");
        assert!(library.get("TERM_SNAKE").is_some());

        let missing = ProductMappingConfig::parse(
            r#"
[products.TERM_MISSING]
kind = "term_life"
[products.TERM_MISSING.params]
term_years = 10
[products.TERM_MISSING.accounts]
cash = "00110100"
reserve_expense = "00514050"
PremiumReceived = "10411001"
surrender_benefits = "00516530"
ReserveChange = "00214000"
"#,
        )
        .expect("valid TOML");
        let err = ProductLibrary::from_config(&missing, &kinds)
            .err()
            .expect("missing DeathClaim/death_claims must error");
        assert!(err.to_string().contains("DeathClaim"), "{err}");
    }
}
