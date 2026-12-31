//! Product Configuration (TOML)
//!
//! Load `UniversalLifeProduct` definitions from TOML files. The TOML defines
//! the *product rules* — charges, processing order, guaranteed rates, and
//! constraints on what policy-level inputs are valid. Policy-specific fields
//! (issue age, face amount, premium) are supplied at build time from contract
//! data.
//!
//! # Example TOML
//!
//! ```toml
//! [product]
//! product_id = "UL_2025_Standard"
//! coi_rate_convention = "Compound"
//! guaranteed_interest_rate = 0.04
//!
//! [constraints]
//! issue_age = [18, 80]
//! face_amount = [25_000.0, 10_000_000.0]
//! db_options = ["LevelA", "IncreasingB"]
//! default_db_option = "LevelA"
//! premium_modes = [1, 12]
//! default_premium_mode = 12
//!
//! [[charges]]
//! name = "policy_fee"
//! amount = 120.0
//! frequency = "Annual"
//! basis = "Flat"
//! ```
//!
//! # Usage
//!
//! ```rust,ignore
//! use flexible_engine::product_config::{ProductConfigFile, PolicyInputs};
//!
//! let config = ProductConfigFile::from_file("data/products/ul_standard.toml")?;
//!
//! // Build a product for a specific policy — validates against constraints
//! // and fills defaults for any fields the policy doesn't specify.
//! let product = config.build(PolicyInputs {
//!     issue_age: 35,
//!     face_amount: 500_000.0,
//!     target_premium: 5000.0,
//!     db_option: None,       // uses default_db_option from constraints
//!     premium_mode: None,    // uses default_premium_mode from constraints
//!     characteristics: HashMap::from([
//!         ("gender".into(), "M".into()),
//!         ("risk_class".into(), "NS".into()),
//!     ]),
//! })?;
//! ```

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use actuarial_math::common::RateTableRegistry;
use actuarial_math::error::{ActuarialError, ActuarialResult};

use super::charges::{
    BandedCoiBand, BandedCoiRateBasis, BandedCoiSpec, CoiBand, TieredCoiRateBasis, TieredCoiSpec,
};
use super::{
    Charge, ChargeBasis, ChargeFrequency, CoiRateConvention, CycleStep, DeathBenefitOption,
    FlexibleAssumptions, InnerLoopAccumulator, InnerLoopValuation, NlgType, NoLapseGuaranteeSpec,
    PolicyLoanSpec, ShadowAccountSpec, SurrenderChargeSchedule, UniversalLifeProduct,
    WithdrawalSpec,
};

// ============================================================================
// Policy Inputs (supplied at build time, not in TOML)
// ============================================================================

/// Policy-specific fields that vary per contract.
///
/// These come from the contract/policy data, not the product definition.
/// Fields that are `None` fall back to the product's default (from
/// `[constraints]`). Fields that are `Some` are validated against the
/// product's allowable values.
#[derive(Debug, Clone)]
pub struct PolicyInputs {
    /// Issue age of the insured
    pub issue_age: u32,
    /// Initial face amount
    pub face_amount: f64,
    /// Target premium amount (annual)
    pub target_premium: f64,
    /// Death benefit option. If `None`, uses product default.
    pub db_option: Option<DeathBenefitOption>,
    /// Premium payment mode (1=annual, 4=quarterly, 12=monthly).
    /// If `None`, uses product default.
    pub premium_mode: Option<u32>,
    /// Categorical characteristics for rate table selection.
    ///
    /// Keys match the dimension names in `[[rate_table_mappings]]`
    /// (e.g., `"gender"`, `"risk_class"`).
    /// Policies that don't need categorical lookup can leave this empty.
    pub characteristics: HashMap<String, String>,
}

// ============================================================================
// TOML Schema
// ============================================================================

/// Top-level TOML document.
#[derive(Debug, Clone, Deserialize)]
pub struct ProductConfigFile {
    /// Core product fields.
    pub product: ProductConfig,
    /// Allowable ranges, values, and defaults for policy-level inputs.
    #[serde(default)]
    pub constraints: ConstraintsConfig,
    /// Rate table mappings — maps categorical characteristics to logical
    /// table names. Each entry specifies a table role (e.g., "coi"),
    /// a set of characteristic values to match, and the table name.
    #[serde(default)]
    pub rate_table_mappings: Vec<RateTableMapping>,
    /// Charges (each `[[charges]]` table in the TOML).
    #[serde(default)]
    pub charges: Vec<ChargeConfig>,
    /// Surrender schedule (optional section).
    pub surrender_schedule: Option<SurrenderScheduleConfig>,
    /// Corridor factors by attained age (optional; index 0 = age 0).
    pub corridor_factors: Option<Vec<f64>>,
    /// Logical name of the corridor factors table (alternative to inline
    /// `corridor_factors` array — looked up at runtime from loaded tables).
    pub corridor_factors_table: Option<String>,
    /// Custom cycle step order (optional; defaults to standard UL cycle).
    pub cycle_steps: Option<Vec<CycleStepName>>,
    /// Valuation basis methodologies for inner loop reserves.
    /// Defines *how* to compute reserves — not the assumptions (rates),
    /// which come from external assumption sets keyed by issue quarter.
    #[serde(default)]
    pub valuation_bases: Vec<ValuationBasisConfig>,
    /// Optional versioned valuation rules (`spec/valuation-versioning`, `#628`
    /// Track 3A, `#639` `VAL-01`) governing per-cohort basis/method/edition/bundle
    /// selection across valuation-date, issue-date, and transition-election rules.
    #[serde(default)]
    pub valuation_rules: Vec<actuarial_math::common::ValuationRuleDecl>,
    /// Default geometric tapering configuration for substandard mortality ratings.
    /// Applied to all policies on this product that have a substandard multiple > 1.0,
    /// unless overridden at the policy level.
    pub substandard_tapering: Option<SubstandardTaperingConfig>,
    /// No-lapse guarantee configuration (optional; GUL products typically enable this).
    pub enhanced_no_lapse_guarantee: Option<NoLapseGuaranteeConfig>,
    /// Basic no-lapse guarantee: the Minimum Monthly Premium provision,
    /// at most 60 months.
    #[serde(default)]
    pub basic_no_lapse_guarantee: Option<BasicNoLapseGuaranteeConfig>,
    /// Retired name of `[enhanced_no_lapse_guarantee]`. Parsed only to be
    /// refused: the file format ignores unknown sections, so without this an
    /// old product file would silently lose its guarantee.
    #[serde(default)]
    no_lapse_guarantee: Option<toml::Value>,
    /// Policy loan configuration (optional; most UL products support loans).
    pub policy_loan: Option<PolicyLoanConfig>,
    /// Maturity age (attained age at which the policy matures and AV is paid out).
    /// Defaults to 121 (2001 CSO standard).
    #[serde(default = "default_maturity_age")]
    pub maturity_age: u32,
    /// Withdrawal / partial surrender configuration.
    pub withdrawal: Option<WithdrawalConfig>,
    /// IRC §7702 tax qualification configuration.
    pub tax_qualification: Option<TaxQualificationConfig>,
    /// Tiered (ratcheted) COI band configuration.
    pub tiered_coi: Option<TieredCoiConfig>,
    /// Banded (NAAR-selected) COI configuration. Mutually exclusive with
    /// `tiered_coi` — product build fails if both are set.
    pub banded_coi: Option<BandedCoiConfig>,
    /// VUL separate-account investment-option menu (`[[investment_option]]`).
    /// Empty for non-VUL products. Each option: `class` (asset class name),
    /// `expense` (annual M&E + fund fee), `return` (annual gross return).
    #[serde(default)]
    pub investment_option: Vec<InvestmentOptionConfig>,
    /// VUL separate-account section (`[separate_account]`) — the required default
    /// rate-derived proxy for VUL products (VR-4).
    pub separate_account: Option<SeparateAccountConfig>,
    /// Indexed crediting on the fund-bucket ladder (`[indexed_crediting]`;
    /// spec/iul-indexed-crediting). Its presence makes the product an IUL.
    #[serde(default)]
    pub indexed_crediting: Option<IndexedCreditingConfig>,
    /// Optional explicit VM-20 reserving category override (`term`, `ulsg`, `all_other`)
    /// at root level (can also be set in `[product]`). When omitted, UL products
    /// default to `ulsg` when an NLG / basic NLG / shadow account is configured
    /// and `all_other` otherwise (`REQ-024`).
    #[serde(default)]
    pub vm20_reserving_category: Option<crate::product::Vm20ReservingCategory>,
}

/// One VUL separate-account investment option from the product TOML.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvestmentOptionConfig {
    /// Asset class name (e.g. `"Equity"`, `"FixedIncome"`); parsed via `AssetClass::parse`.
    pub class: String,
    /// Annual M&E + fund-fee expense for this option.
    pub expense: f64,
    /// Annual gross return (deterministic, Slice 1).
    #[serde(rename = "return")]
    pub gross_return: f64,
    /// Optional per-option proxy tenor (months); pairs with `proxy_spread`.
    pub proxy_tenor_months: Option<u32>,
    /// Optional per-option proxy spread (annual, signed); pairs with `proxy_tenor_months`.
    pub proxy_spread: Option<f64>,
}

/// VUL `[separate_account]` section — the product-level default rate-derived
/// proxy (VR-4). Required for VUL products.
/// `[indexed_crediting]` — the product's indexed ladder
/// (spec/iul-indexed-crediting FR-1).
///
/// ```toml
/// [indexed_crediting]
/// holding_rate = 0.025
/// buy_in_delay_months = 1
/// charge_deduction = "pro_rata"
///
/// [[indexed_crediting.strategies]]
/// name = "sp500_cap"
/// index = "SP500"
/// term_months = 12
/// cap = 0.085
/// participation = 1.0
/// floor = 0.0
/// allocation = 0.6
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedCreditingConfig {
    /// Annual declared rate on the fixed holding bucket.
    pub holding_rate: f64,
    /// Months a premium waits in the holding before the sweep (default 1).
    #[serde(default = "default_buy_in_delay_months")]
    pub buy_in_delay_months: u32,
    /// How charges are deducted across buckets (default `pro_rata`).
    #[serde(default)]
    pub charge_deduction: ChargeDeductionName,
    /// The declared strategies; allocations sum to one.
    #[serde(default)]
    pub strategies: Vec<IndexStrategyConfig>,
    /// Strategy index id → scenario asset-class name (PR-2).
    #[serde(default)]
    pub index_map: HashMap<String, String>,
}

fn default_buy_in_delay_months() -> u32 {
    1
}

fn default_participation() -> f64 {
    1.0
}

/// One `[[indexed_crediting.strategies]]` entry.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexStrategyConfig {
    pub name: String,
    /// Index id the return source is keyed by (e.g. `"SP500"`).
    pub index: String,
    /// Segment term; the segment credits once at its end.
    pub term_months: u32,
    /// Maximum credited return over the term.
    pub cap: f64,
    /// Multiplier on the index return (default 1).
    #[serde(default = "default_participation")]
    pub participation: f64,
    /// Minimum credited return over the term (default 0).
    #[serde(default)]
    pub floor: f64,
    /// This strategy's share of every sweep.
    pub allocation: f64,
    /// The base the credit applies to (default the deposit).
    #[serde(default)]
    pub eligible_value: EligibleValueName,
}

/// TOML names for `fund_bucket::ChargeDeductionStrategy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeDeductionName {
    #[default]
    ProRata,
    FixedFirst,
    Fifo,
}

impl From<ChargeDeductionName> for crate::fund_bucket::ChargeDeductionStrategy {
    fn from(n: ChargeDeductionName) -> Self {
        use crate::fund_bucket::ChargeDeductionStrategy as S;
        match n {
            ChargeDeductionName::ProRata => S::ProRata,
            ChargeDeductionName::FixedFirst => S::FixedFirst,
            ChargeDeductionName::Fifo => S::Fifo,
        }
    }
}

/// TOML names for `fund_bucket::EligibleValueMethod`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EligibleValueName {
    #[default]
    Deposit,
    AverageMonthly,
}

impl From<EligibleValueName> for crate::fund_bucket::EligibleValueMethod {
    fn from(n: EligibleValueName) -> Self {
        match n {
            EligibleValueName::Deposit => Self::DepositAmount,
            EligibleValueName::AverageMonthly => Self::AverageMonthly,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeparateAccountConfig {
    /// Default proxy tenor (months) — the risk-free yield read point.
    pub proxy_tenor_months: u32,
    /// Default proxy spread (annual, signed).
    pub proxy_spread: f64,
}

fn default_maturity_age() -> u32 {
    121
}

/// Product-level default for geometric tapering of substandard mortality.
///
/// # Example TOML
///
/// ```toml
/// [substandard_tapering]
/// pivot_age = 80
/// decay_ratio = 0.90
/// ```
#[derive(Debug, Clone, Deserialize)]
pub struct SubstandardTaperingConfig {
    /// Attained age at which the substandard extra starts decaying.
    pub pivot_age: u32,
    /// Geometric decay factor per year past pivot age (0.80–0.95 typical).
    pub decay_ratio: f64,
}

impl SubstandardTaperingConfig {
    /// Convert to the runtime `SubstandardTapering` type.
    pub fn to_tapering(&self) -> actuarial_math::mortality::SubstandardTapering {
        actuarial_math::mortality::SubstandardTapering::new(self.pivot_age, self.decay_ratio)
    }
}
// ============================================================================
// Tiered COI Configuration
// ============================================================================

/// TOML-deserializable rate basis for one tiered COI band.
///
/// # TOML Examples
///
/// ```toml
/// # Multiply the base (table-derived) rate by 1.25 for this band
/// kind = "MultiplyBaseRate"
/// rate_multiplier = 1.25
///
/// # Use an explicit monthly per-$1,000 rate
/// kind = "AbsoluteMonthlyPer1000"
/// rate = 0.50
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(tag = "kind")]
pub enum TieredCoiRateBasisConfig {
    /// Band rate = `context.coi_rate * rate_multiplier`.
    #[default]
    MultiplyBaseRate,
    /// Band rate is an explicit monthly per-$1,000 value.
    AbsoluteMonthlyPer1000 { rate: f64 },
}

/// TOML configuration for one band in a tiered COI schedule.
///
/// # TOML Example
///
/// ```toml
/// [[tiered_coi.bands]]
/// upper_naar = 100_000.0
/// rate_multiplier = 1.00
///
/// [[tiered_coi.bands]]
/// upper_naar = 500_000.0
/// rate_multiplier = 1.25
///
/// [[tiered_coi.bands]]
/// # no upper_naar → open-ended top band
/// rate_multiplier = 1.75
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CoiBandConfig {
    /// Exclusive upper boundary (absolute NAAR dollars). Omit for the top band.
    pub upper_naar: Option<f64>,
    /// Multiplier applied to the base COI rate (ignored for AbsoluteMonthlyPer1000).
    #[serde(default = "default_rate_multiplier")]
    pub rate_multiplier: f64,
    /// Rate basis for this band. Defaults to `MultiplyBaseRate`.
    #[serde(default, flatten)]
    pub rate_basis: TieredCoiRateBasisConfig,
}

fn default_rate_multiplier() -> f64 {
    1.0
}

/// TOML configuration for the tiered COI schedule.
///
/// # TOML Example
///
/// ```toml
/// [tiered_coi]
/// [[tiered_coi.bands]]
/// upper_naar = 100_000.0
/// rate_multiplier = 1.00
/// [[tiered_coi.bands]]
/// # open-ended top band
/// rate_multiplier = 1.50
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TieredCoiConfig {
    /// Band definitions, ordered low → high. Last must be open-ended.
    pub bands: Vec<CoiBandConfig>,
}

impl TieredCoiConfig {
    /// Convert to the runtime `TieredCoiSpec`.
    pub fn to_spec(&self) -> TieredCoiSpec {
        TieredCoiSpec {
            bands: self
                .bands
                .iter()
                .map(|b| CoiBand {
                    upper_naar: b.upper_naar,
                    rate_multiplier: b.rate_multiplier,
                    rate_basis: match b.rate_basis {
                        TieredCoiRateBasisConfig::MultiplyBaseRate => {
                            TieredCoiRateBasis::MultiplyBaseRate
                        }
                        TieredCoiRateBasisConfig::AbsoluteMonthlyPer1000 { rate } => {
                            TieredCoiRateBasis::AbsoluteMonthlyPer1000 { rate }
                        }
                    },
                })
                .collect(),
        }
    }
}

// ============================================================================
// Banded (NAAR-selected) COI Configuration
// ============================================================================

/// How a per-band rate is determined in a banded COI schedule.
///
/// # TOML Examples
///
/// ```toml
/// # Pin this band to its own rate table (the primary use case)
/// kind = "RateTable"
/// table_name = "coi_rates_small_face"
///
/// # Multiply the product's default COI rate
/// kind = "MultiplyBaseRate"
///
/// # Use an explicit monthly per-$1,000 rate
/// kind = "AbsoluteMonthlyPer1000"
/// rate = 0.25
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(tag = "kind")]
pub enum BandedCoiRateBasisConfig {
    /// Band pulls its rate from its own named COI table.
    RateTable { table_name: String },
    /// Band rate = `context.coi_rate * rate_multiplier`.
    #[default]
    MultiplyBaseRate,
    /// Band rate is an explicit monthly per-$1,000 value.
    AbsoluteMonthlyPer1000 { rate: f64 },
}

/// TOML configuration for one band in a banded COI schedule.
///
/// # TOML Example
///
/// ```toml
/// [[banded_coi.bands]]
/// upper_naar = 50_000.0
/// kind = "RateTable"
/// table_name = "coi_a_rates"
///
/// [[banded_coi.bands]]
/// # no upper_naar → open-ended top band
/// kind = "RateTable"
/// table_name = "coi_b_rates"
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BandedCoiBandConfig {
    /// Exclusive upper boundary (absolute NAAR dollars). Omit for the top band.
    pub upper_naar: Option<f64>,
    /// Multiplier applied to the base COI rate when `kind = "MultiplyBaseRate"`.
    /// Ignored for other rate bases. Defaults to 1.0.
    #[serde(default = "default_rate_multiplier")]
    pub rate_multiplier: f64,
    /// Rate basis for this band. Defaults to `MultiplyBaseRate`.
    #[serde(default, flatten)]
    pub rate_basis: BandedCoiRateBasisConfig,
}

/// TOML configuration for the banded COI schedule.
///
/// # TOML Example
///
/// ```toml
/// [banded_coi]
/// [[banded_coi.bands]]
/// upper_naar = 50_000.0
/// kind = "RateTable"
/// table_name = "coi_a_rates"
///
/// [[banded_coi.bands]]
/// # open-ended top band
/// kind = "RateTable"
/// table_name = "coi_b_rates"
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BandedCoiConfig {
    /// Band definitions, ordered low → high. Last must be open-ended.
    pub bands: Vec<BandedCoiBandConfig>,
}

impl BandedCoiConfig {
    /// Convert to the runtime `BandedCoiSpec`.
    pub fn to_spec(&self) -> BandedCoiSpec {
        BandedCoiSpec {
            bands: self
                .bands
                .iter()
                .map(|b| BandedCoiBand {
                    upper_naar: b.upper_naar,
                    rate_multiplier: b.rate_multiplier,
                    rate_basis: match &b.rate_basis {
                        BandedCoiRateBasisConfig::RateTable { table_name } => {
                            BandedCoiRateBasis::RateTable {
                                table_name: table_name.clone(),
                            }
                        }
                        BandedCoiRateBasisConfig::MultiplyBaseRate => {
                            BandedCoiRateBasis::MultiplyBaseRate
                        }
                        BandedCoiRateBasisConfig::AbsoluteMonthlyPer1000 { rate } => {
                            BandedCoiRateBasis::AbsoluteMonthlyPer1000 { rate: *rate }
                        }
                    },
                })
                .collect(),
        }
    }
}

// ============================================================================
// No-Lapse Guarantee Configuration
// ============================================================================

/// When to evaluate the NLG premium funding test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
pub enum NlgTestFrequency {
    /// Evaluate every month.
    #[default]
    Monthly,
    /// Evaluate only on premium payment dates.
    PremiumDate,
}

/// NLG mechanism type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
pub enum NlgTypeConfig {
    /// Cumulative premium vs. required schedule.
    #[default]
    PremiumFunding,
    /// Parallel shadow account(s) with own charges/rates.
    ShadowAccount,
    /// Premium funding for early years, then shadow account.
    Hybrid,
}

/// A single shadow account definition within `[[enhanced_no_lapse_guarantee.shadow_accounts]]`.
///
/// The shadow account is a parallel account value that receives the same
/// premiums as the main account but uses its own charges, COI table, and
/// duration-graded credited rate. The NLG test is: shadow AV >= 0.
///
/// # Example TOML
///
/// ```toml
/// [[enhanced_no_lapse_guarantee.shadow_accounts]]
/// name = "primary"
/// coi_table_role = "shadow_coi"
/// credited_rate_schedule = [0.03, 0.03, 0.035, 0.04]
/// grace_period_months = 0
///
/// [[enhanced_no_lapse_guarantee.shadow_accounts.charges]]
/// name = "shadow_policy_fee"
/// amount = 60.0
/// frequency = "Annual"
/// basis = "Flat"
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShadowAccountConfig {
    /// Human-readable name (e.g., "primary", "secondary").
    pub name: String,
    /// Shadow-specific charges (same schema as top-level `[[charges]]`).
    #[serde(default)]
    pub charges: Vec<ChargeConfig>,
    /// Rate table mapping role for the shadow COI table.
    /// Resolved via `[[rate_table_mappings]]` with `role = <this value>`.
    pub coi_table_role: String,
    /// COI rate convention override for this shadow account.
    /// If omitted, uses the product's convention.
    #[serde(default)]
    pub coi_rate_convention: Option<CoiRateConvention>,
    /// Duration-graded annual credited rates (index 0 = policy year 1).
    /// For years beyond the vector length, the last entry is used.
    pub credited_rate_schedule: Vec<f64>,
    /// Number of months the shadow AV can remain negative before NLG fails.
    /// 0 = fail immediately (standard behavior).
    #[serde(default)]
    pub grace_period_months: u32,
}

/// Continuation Guarantee (CG) bucket system configuration.
///
/// A coordinated 3-bucket shadow account where premium routing and charge
/// deduction follow an industry-standard waterfall pattern:
///
/// - **CG1** (base): receives initial premium and year-1 additional premiums
/// - **CG2** (ongoing): receives premiums after year 1 when CG is healthy
/// - **CG3** (penalty): receives premiums when CG ≤ 0 (underfunding)
///
/// Charges are deducted CG3 → CG2 → CG1, with CG3 going negative last.
/// Two COI tables: Table A (by policy year) when CG3 = 0, Table B (by
/// attained age) when CG3 ≠ 0.
///
/// # Example TOML
///
/// ```toml
/// [enhanced_no_lapse_guarantee.cg_buckets]
/// cg1_interest_rate = 0.0649
/// cg2_interest_rate = 0.0651
/// cg3_interest_rate = 0.02
/// monthly_admin_fee = 20.0
/// monthly_expense_charge = 20.0
/// expense_charge_duration_years = 10
/// premium_expense_pct_to_target = 0.065
/// premium_expense_pct_over_target = 0.30
/// db_discount_factor = 1.002466
/// coi_table_a_role = "cg_coi_table_a"
/// coi_table_b_role = "cg_coi_table_b"
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CgBucketConfig {
    /// Annual interest rate for CG1 (base bucket).
    pub cg1_interest_rate: f64,
    /// Annual interest rate for CG2 (ongoing bucket).
    pub cg2_interest_rate: f64,
    /// Annual interest rate for CG3 (penalty bucket).
    pub cg3_interest_rate: f64,
    /// Monthly administration fee (flat dollar amount).
    #[serde(default)]
    pub monthly_admin_fee: f64,
    /// Monthly expense charge (flat dollar amount, duration-limited).
    #[serde(default)]
    pub monthly_expense_charge: f64,
    /// Number of policy years the monthly expense charge applies.
    #[serde(default = "default_expense_duration")]
    pub expense_charge_duration_years: u32,
    /// Premium expense charge percentage for premiums ≤ target.
    #[serde(default)]
    pub premium_expense_pct_to_target: f64,
    /// Premium expense charge percentage for premiums > target.
    #[serde(default)]
    pub premium_expense_pct_over_target: f64,
    /// Death benefit discount factor for CG NAAR calculation.
    #[serde(default = "default_db_discount")]
    pub db_discount_factor: f64,
    /// Annual policy fee (flat dollar) deducted via the CG waterfall once per
    /// policy year. Defaults to 0.0 (no annual fee).
    #[serde(default)]
    pub annual_charge: f64,
    /// Month within the policy year (1..=12) at which the annual fee fires.
    /// Defaults to 1 (start of each policy year).
    #[serde(default = "default_annual_charge_month")]
    pub annual_charge_month: u32,
    /// Rate table role for COI Table A (by policy year — used when CG3 = 0).
    pub coi_table_a_role: String,
    /// Rate table role for COI Table B (by attained age — used when CG3 ≠ 0).
    pub coi_table_b_role: String,
}

fn default_expense_duration() -> u32 {
    10
}

fn default_db_discount() -> f64 {
    1.0
}

fn default_annual_charge_month() -> u32 {
    1
}

/// No-lapse guarantee configuration from `[enhanced_no_lapse_guarantee]`.
///
/// Supports three NLG mechanisms:
/// - **PremiumFunding**: Cumulative premiums vs. required schedule (simple GUL).
/// - **ShadowAccount**: Parallel account value(s) with own charges/rates.
/// - **Hybrid**: Premium funding for early years, then shadow account.
///
/// # Example TOML (premium funding)
///
/// ```toml
/// [enhanced_no_lapse_guarantee]
/// enabled = true
/// nlg_type = "PremiumFunding"
/// schedule_table = "nlg_required_premium_gul_2025"
/// guarantee_period = "to_maturity"
/// ```
///
/// # Example TOML (shadow account)
///
/// ```toml
/// [enhanced_no_lapse_guarantee]
/// enabled = true
/// nlg_type = "ShadowAccount"
/// guarantee_period = { months = 240 }
///
/// [[enhanced_no_lapse_guarantee.shadow_accounts]]
/// name = "primary"
/// coi_table_role = "shadow_coi"
/// credited_rate_schedule = [0.03, 0.03, 0.035, 0.04]
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NoLapseGuaranteeConfig {
    /// Whether NLG is active for this product.
    pub enabled: bool,
    /// NLG mechanism type.
    #[serde(default)]
    pub nlg_type: NlgTypeConfig,
    /// If false, once the NLG test fails it can never restore (permanent latch).
    #[serde(default)]
    pub catch_up_allowed: bool,
    /// When to evaluate the premium funding test (PremiumFunding/Hybrid only).
    #[serde(default)]
    pub test_frequency: NlgTestFrequency,
    /// Whether to accumulate premiums with interest (PremiumFunding/Hybrid only).
    #[serde(default)]
    pub accumulate_with_interest: bool,
    /// Annual accumulation rate (PremiumFunding/Hybrid only).
    #[serde(default)]
    pub accumulation_rate: f64,
    /// Schedule table name (required for PremiumFunding/Hybrid).
    #[serde(default)]
    pub schedule_table: Option<String>,
    /// Shadow account definitions (required for ShadowAccount/Hybrid).
    #[serde(default)]
    pub shadow_accounts: Vec<ShadowAccountConfig>,
    /// For Hybrid: number of early policy years using premium funding.
    #[serde(default)]
    pub hybrid_early_years: Option<u32>,
    /// CG bucket system configuration (alternative to flat shadow accounts).
    /// When present, uses the 3-bucket CG pattern instead of independent shadow accounts.
    #[serde(default)]
    pub cg_buckets: Option<CgBucketConfig>,
    /// How long the guarantee lasts. Required: a long guarantee is not
    /// necessarily a lifetime one (actuary, 2026-09-28), so the product
    /// states `"to_maturity"` or `{ months = N }` rather than inheriting
    /// either by omission.
    pub guarantee_period: GuaranteePeriod,
}

/// `[basic_no_lapse_guarantee]`: the standard-UL Minimum Monthly Premium
/// provision. The Minimum Monthly Premium is policy data (printed on each
/// policy's schedule and carried on the inforce); the optional rate table
/// is the fallback for a policy that states none.
///
/// ```toml
/// [basic_no_lapse_guarantee]
/// period_months = 60
/// minimum_monthly_premium_table = "ul_standard_mmp"  # per $1,000 by Issue_Age
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BasicNoLapseGuaranteeConfig {
    /// Months from issue, 1..=60. Longer is a secondary guarantee.
    pub period_months: u32,
    #[serde(default)]
    pub minimum_monthly_premium_table: Option<String>,
}

/// The length of a guarantee, from issue.
///
/// ```toml
/// guarantee_period = "to_maturity"
/// guarantee_period = { months = 240 }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuaranteePeriod {
    ToMaturity,
    Months(u32),
}

impl GuaranteePeriod {
    /// Months from issue, or `None` for to maturity.
    pub fn months(self) -> Option<u32> {
        match self {
            Self::ToMaturity => None,
            Self::Months(m) => Some(m),
        }
    }
}

// ============================================================================
// Policy Loan Configuration
// ============================================================================

/// How loan interest is charged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
pub enum LoanInterestConvention {
    /// Interest due in advance at loan inception / anniversary.
    /// Unpaid interest is added to the loan balance immediately.
    #[default]
    Advance,
    /// Interest accrues and is due at anniversary.
    Arrears,
}

/// Policy loan configuration from `[policy_loan]`.
///
/// Defines the product-level loan mechanics. The loan utilization rate
/// (what % of AV is loaned) comes from assumptions, not from the product.
///
/// # Example TOML
///
/// ```toml
/// [policy_loan]
/// loan_interest_rate = 0.06
/// loan_credited_rate = 0.04
/// interest_convention = "Advance"
/// preferred_loan_after_year = 10
/// preferred_loan_interest_rate = 0.04
/// preferred_loan_credited_rate = 0.0375
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PolicyLoanConfig {
    /// Annual interest rate charged on the loan balance.
    pub loan_interest_rate: f64,
    /// Annual interest rate credited to the loaned portion of AV.
    pub loan_credited_rate: f64,
    /// How loan interest is charged (advance or arrears).
    #[serde(default)]
    pub interest_convention: LoanInterestConvention,
    /// Policy year after which preferred loans are available (0 = never).
    #[serde(default)]
    pub preferred_loan_after_year: u32,
    /// Annual interest rate on preferred loans (lower than standard).
    #[serde(default)]
    pub preferred_loan_interest_rate: f64,
    /// Annual interest rate credited on AV backing preferred loans.
    #[serde(default)]
    pub preferred_loan_credited_rate: f64,
}

// ============================================================================
// Withdrawal / Partial Surrender Configuration
// ============================================================================

/// Withdrawal configuration from `[withdrawal]`.
///
/// Defines the product-level withdrawal rules. The withdrawal rate
/// (what % of eligible amount to withdraw per year) comes from assumptions.
///
/// # Example TOML
///
/// ```toml
/// [withdrawal]
/// free_withdrawal_pct = 0.10
/// fee_per_withdrawal = 25.0
/// available_after_year = 1
/// min_remaining_face = 25000.0
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WithdrawalConfig {
    /// Free withdrawal percentage of (AV - loans) per policy year, no surrender charge.
    /// Typically 10% (0.10).
    #[serde(default = "default_free_pct")]
    pub free_withdrawal_pct: f64,
    /// Fee per withdrawal transaction (flat dollar amount).
    #[serde(default)]
    pub fee_per_withdrawal: f64,
    /// Policy year after which withdrawals are available (0 = immediately).
    #[serde(default = "default_available_after")]
    pub available_after_year: u32,
    /// Minimum face amount that must remain after withdrawal.
    #[serde(default)]
    pub min_remaining_face: f64,
}

fn default_free_pct() -> f64 {
    0.10
}

fn default_available_after() -> u32 {
    1
}

/// IRC §7702 tax qualification configuration from `[tax_qualification]`.
///
/// # Example TOML (CVAT)
///
/// ```toml
/// [tax_qualification]
/// enabled = true
/// test = "CVAT"
/// cvat_nsp_table = "cvat_nsp_2001cso"
/// statutory_interest_rate = 0.04
/// ```
///
/// # Example TOML (GPT)
///
/// ```toml
/// [tax_qualification]
/// enabled = true
/// test = "GPT"
/// gpt_gsp_table = "gpt_gsp_2001cso"
/// gpt_glp_table = "gpt_glp_2001cso"
/// statutory_interest_rate = 0.04
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TaxQualificationConfig {
    /// Whether 7702 testing is active for this product.
    pub enabled: bool,
    /// Which test: "GPT" or "CVAT".
    pub test: String,
    /// CVAT: rate table name for NSP per $1,000 by attained age.
    pub cvat_nsp_table: Option<String>,
    /// GPT: rate table name for Guideline Single Premium per $1,000 by issue age.
    pub gpt_gsp_table: Option<String>,
    /// GPT: rate table name for Guideline Level Premium per $1,000 by issue age.
    pub gpt_glp_table: Option<String>,
    /// Statutory interest rate used in pre-computing the tables (informational).
    #[serde(default = "default_statutory_rate")]
    pub statutory_interest_rate: f64,
    /// Mortality basis label (informational; rates baked into tables).
    #[serde(default = "default_mortality_basis")]
    pub mortality_basis: String,
}

fn default_statutory_rate() -> f64 {
    0.04
}

fn default_mortality_basis() -> String {
    "2001_CSO".to_string()
}

/// Core product fields in `[product]`.
#[derive(Debug, Clone, Deserialize)]
pub struct ProductConfig {
    /// Unique product identifier (e.g., "UL_2025_Standard")
    pub product_id: String,
    /// Which `[products.<CODE>]` section of `config/product_mappings.toml`
    /// owns this product's ledger accounts — its **accounting home**.
    ///
    /// The bridge between two registries that had none. A product file is
    /// found by its FILE STEM (`ul_standard.toml`, matching the inforce
    /// `product_id` column), while the mapping config is keyed by an abstract
    /// code (`UL_BASIC`); `product_id` above is a third name again
    /// (`UL_2025_Standard`). Nothing connected them, which is why
    /// `coi_charge = "G44450"` sits configured and inert: the ALM ledger path
    /// could not tell which section applied to a block.
    ///
    /// Optional. A product that names none falls back to the global
    /// `[alm.accounts]` map, which is what every product did before.
    #[serde(default)]
    pub product_code: Option<String>,
    /// How to convert annual COI rates to monthly
    #[serde(default)]
    pub coi_rate_convention: CoiRateConvention,
    /// Guaranteed minimum interest rate (annual)
    #[serde(default = "default_guaranteed_rate")]
    pub guaranteed_interest_rate: f64,
    /// Custom cycle step order (can also be specified at root level)
    #[serde(default)]
    pub cycle_steps: Option<Vec<CycleStepName>>,
    /// Optional explicit VM-20 reserving category override (`term`, `ulsg`, `all_other`).
    #[serde(default)]
    pub vm20_reserving_category: Option<crate::product::Vm20ReservingCategory>,
}

fn default_guaranteed_rate() -> f64 {
    0.04
}

// ============================================================================
// Rate Table Mappings
// ============================================================================

/// Maps a combination of categorical characteristics to a logical table name.
///
/// # Example TOML
///
/// ```toml
/// [[rate_table_mappings]]
/// role = "coi"
/// gender = "M"
/// risk_class = "NS"
/// table = "coi_male_ns"
///
/// [[rate_table_mappings]]
/// role = "coi"
/// gender = "M"
/// risk_class = "SM"
/// table = "coi_male_sm"
///
/// [[rate_table_mappings]]
/// role = "unit_load"
/// table = "unit_load_standard"    # no characteristics → applies to all
/// ```
///
/// The `role` identifies what the table is used for (e.g., "coi",
/// "unit_load", "lapse"). All other string fields besides `role` and
/// `table` are treated as characteristic dimensions to match against
/// `PolicyInputs.characteristics`.
/// Which projection basis a rate table mapping applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
pub enum TableBasis {
    /// Applies to both current and guaranteed projections (default).
    #[default]
    Both,
    /// Applies only to current (non-guaranteed) projections.
    Current,
    /// Applies only to guaranteed projections.
    Guaranteed,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RateTableMapping {
    /// What the table is used for (e.g., "coi", "unit_load", "lapse").
    pub role: String,
    /// Logical table name (resolved at runtime from loaded tables).
    pub table: String,
    /// Which projection basis this mapping applies to. Defaults to `Both`.
    #[serde(default)]
    pub basis: TableBasis,
    /// Characteristic values to match. Keys are dimension names
    /// (e.g., "gender", "risk_class"), values are the required match.
    #[serde(flatten)]
    pub match_on: HashMap<String, String>,
}

// ============================================================================
// Constraints (allowable values and defaults)
// ============================================================================

/// Product-level constraints on policy inputs.
///
/// Defines what values are allowable and what defaults apply when a
/// policy doesn't specify a value.
///
/// # Example TOML
///
/// ```toml
/// [constraints]
/// issue_age = [18, 80]
/// face_amount = [25_000.0, 10_000_000.0]
/// db_options = ["LevelA", "IncreasingB"]
/// default_db_option = "LevelA"
/// premium_modes = [1, 12]
/// default_premium_mode = 12
/// ```
#[derive(Debug, Clone, Deserialize)]
pub struct ConstraintsConfig {
    /// Allowable issue age range `[min, max]`.
    #[serde(default = "default_issue_age_range")]
    pub issue_age: [u32; 2],

    /// Allowable face amount range `[min, max]`.
    #[serde(default = "default_face_amount_range")]
    pub face_amount: [f64; 2],

    /// Allowable death benefit options.
    #[serde(default = "default_db_options")]
    pub db_options: Vec<DeathBenefitOption>,

    /// Default death benefit option (used when policy doesn't specify).
    #[serde(default)]
    pub default_db_option: DeathBenefitOption,

    /// Allowable premium modes (e.g., `[1, 12]` for annual and monthly).
    #[serde(default = "default_premium_modes")]
    pub premium_modes: Vec<u32>,

    /// Default premium mode (used when policy doesn't specify).
    #[serde(default = "default_premium_mode")]
    pub default_premium_mode: u32,
}

impl Default for ConstraintsConfig {
    fn default() -> Self {
        Self {
            issue_age: default_issue_age_range(),
            face_amount: default_face_amount_range(),
            db_options: default_db_options(),
            default_db_option: DeathBenefitOption::default(),
            premium_modes: default_premium_modes(),
            default_premium_mode: default_premium_mode(),
        }
    }
}

impl ConstraintsConfig {
    /// Validate policy inputs against the product constraints.
    pub fn validate(&self, policy: &PolicyInputs) -> ActuarialResult<()> {
        let product_id = ""; // caller provides context via error message
        let _ = product_id;

        // Issue age
        if policy.issue_age < self.issue_age[0] || policy.issue_age > self.issue_age[1] {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Issue age {} is outside allowable range [{}, {}]",
                policy.issue_age, self.issue_age[0], self.issue_age[1]
            )));
        }

        // Face amount
        if policy.face_amount < self.face_amount[0] || policy.face_amount > self.face_amount[1] {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Face amount {:.2} is outside allowable range [{:.2}, {:.2}]",
                policy.face_amount, self.face_amount[0], self.face_amount[1]
            )));
        }

        // Death benefit option
        if let Some(db) = policy.db_option
            && !self.db_options.contains(&db)
        {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Death benefit option {:?} is not allowed for this product (allowed: {:?})",
                db, self.db_options
            )));
        }

        // Premium mode
        if let Some(mode) = policy.premium_mode
            && !self.premium_modes.contains(&mode)
        {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Premium mode {} is not allowed for this product (allowed: {:?})",
                mode, self.premium_modes
            )));
        }

        Ok(())
    }
}

fn default_issue_age_range() -> [u32; 2] {
    [0, 120]
}

fn default_face_amount_range() -> [f64; 2] {
    [0.0, f64::MAX]
}

fn default_db_options() -> Vec<DeathBenefitOption> {
    vec![
        DeathBenefitOption::LevelA,
        DeathBenefitOption::IncreasingB,
        DeathBenefitOption::ReturnOfPremiumC,
    ]
}

fn default_premium_modes() -> Vec<u32> {
    vec![1, 2, 4, 12]
}

fn default_premium_mode() -> u32 {
    12
}

/// A single `[[charges]]` entry.
///
/// Each charge has a current amount and optionally a separate guaranteed
/// amount. If `guaranteed_amount` is omitted, guaranteed = current.
/// Same logic for `guaranteed_schedule` vs `schedule`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChargeConfig {
    pub name: String,
    /// Current (non-guaranteed) charge amount.
    pub amount: f64,
    /// Guaranteed maximum charge amount. If omitted, guaranteed = current.
    pub guaranteed_amount: Option<f64>,
    #[serde(default)]
    pub frequency: ChargeFrequency,
    #[serde(default)]
    pub basis: ChargeBasis,
    /// Current per-policy-year schedule (index 0 = year 1).
    #[serde(default)]
    pub schedule: Option<Vec<f64>>,
    /// Guaranteed per-policy-year schedule. If omitted, uses current schedule.
    #[serde(default)]
    pub guaranteed_schedule: Option<Vec<f64>>,
}

/// `[surrender_schedule]` section.
#[derive(Debug, Clone, Deserialize)]
pub struct SurrenderScheduleConfig {
    pub charges: Vec<f64>,
    #[serde(default = "default_true")]
    pub is_percentage: bool,
}

fn default_true() -> bool {
    true
}

// ============================================================================
// Valuation Basis (reserve methodology per basis, stable per product)
// ============================================================================

/// Reserve formula — how to compute the reserve scalar from inner loop PVs.
///
/// The methodology is product-level and doesn't change across issue cohorts.
/// The *assumptions* fed into the inner loop (discount rate, mortality table)
/// come from external assumption sets keyed by issue quarter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReserveFormula {
    /// `max(PV benefits - PV premiums, floor)` — standard CRVM-style.
    /// When `premium_treatment = "paid_up"`, PV premiums = 0. Default.
    #[default]
    PvBenefitsMinusPvPremiums,
    /// `max(PV benefits - PV premiums - account_value, floor)` — no-lapse guarantee style.
    PvBenefitsMinusPvPremiumsMinusAv,
    /// `max(PV charges - PV premiums, floor)` — deficiency reserve style.
    PvChargesMinusPvPremiums,
}

impl ReserveFormula {
    /// Evaluate the formula against an inner loop accumulator.
    ///
    /// The two benefit formulas add the PV of company expense when the basis
    /// includes it (#231, actuary, 2026-11-02). With no expense rows, or
    /// excluded, the term is zero and the result is bit-identical to the
    /// formula without it. Charges against premiums carries none.
    pub fn evaluate(&self, acc: &InnerLoopAccumulator, company_expense: CompanyExpense) -> f64 {
        let expenses = match company_expense {
            CompanyExpense::Include => acc.pv_expenses,
            CompanyExpense::Exclude => 0.0,
        };
        match self {
            Self::PvBenefitsMinusPvPremiums => acc.pv_benefits + expenses - acc.pv_premiums,
            Self::PvBenefitsMinusPvPremiumsMinusAv => {
                // A negative final AV offsets nothing (PolicyState::fund).
                acc.pv_benefits + expenses - acc.pv_premiums - acc.final_account_value.max(0.0)
            }
            Self::PvChargesMinusPvPremiums => acc.pv_charges - acc.pv_premiums,
        }
    }
}

/// Whether a valuation basis's reserve takes its bundle's company expense
/// (`[expenses]` rows), set per basis as `company_expense` (#231, actuary,
/// 2026-11-02). Both are legitimate; unstated means `Include`.
///
/// Distinct from a recipe's `expense_allowance`, which is the *prescribed*
/// CRVM allowance. Formula reserves (NPR, the CRVM net-premium solve) read no
/// company expense whatever this says (DEC-201, DEC-204).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CompanyExpense {
    #[default]
    Include,
    Exclude,
}

/// How the inner loop treats future premiums.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PremiumTreatment {
    /// Continue premiums at the outer loop level (default).
    #[default]
    Continue,
    /// No future premiums (paid-up). Sets `premium_per_payment = 0.0`.
    PaidUp,
    /// Override premium to a specific amount per payment.
    /// Use `premium_override` field on `ValuationBasisConfig`.
    Override,
}

/// Which projection basis the inner loop uses for charges and rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InnerLoopBasis {
    /// Use guaranteed charges and rates.
    #[default]
    Guaranteed,
    /// Use current (non-guaranteed) charges and rates.
    Current,
}

/// A single `[[valuation_bases]]` entry in the product TOML.
///
/// Defines the *methodology* for computing reserves on a given basis.
/// Stable per product — does not vary by issue cohort. The assumptions
/// (discount rate, mortality table version) are supplied at runtime from
/// external assumption sets.
///
/// # Example TOML
///
/// ```toml
/// [[valuation_bases]]
/// name = "statutory"
/// reserve_formula = "pv_benefits_minus_pv_premiums"
/// premium_treatment = "paid_up"
/// projection_basis = "guaranteed"
/// floor_at_zero = true
///
/// [[valuation_bases]]
/// name = "best_estimate"
/// reserve_formula = "pv_benefits_minus_pv_premiums"
/// premium_treatment = "continue"
/// projection_basis = "current"
/// floor_at_zero = false
///
/// [[valuation_bases]]
/// name = "guaranteed_gpv"
/// reserve_formula = "pv_benefits_minus_pv_premiums_minus_av"
/// premium_treatment = "continue"
/// projection_basis = "guaranteed"
/// floor_at_zero = true
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ValuationBasisConfig {
    /// Basis name (e.g., "statutory", "best_estimate", "guaranteed_gpv").
    /// Used as the key in `MonthlyPeriod.reserves`.
    pub name: String,
    /// Named method in the valuation-method library that supplies the
    /// methodology for this basis (reserve formula + premium treatment +
    /// projection basis + floor rule). When set, the library is looked up
    /// at product build time via `hydrate_with_library` and fills the four
    /// inline methodology fields below. Mutually exclusive with inline
    /// methodology fields — set one or the other.
    pub method: Option<String>,
    /// Optional explicit edition of `method` in [`crate::valuation_method::ValuationMethodLibrary`]
    /// (`spec/valuation-versioning`, `#639` `VAL-01`). `None` selects the single
    /// unversioned (`edition: None`) library entry.
    #[serde(default)]
    pub edition: Option<String>,
    /// Bundle id of the assumption set this basis resolves against,
    /// matched against an `AssumptionBundle.bundle_id` under
    /// `data/assumptions/use-cases/`. Lets one product draw different
    /// bases from different bundles (e.g. statutory from one, best
    /// estimate from another) and gives audit a direct product → method +
    /// bundle map. Required on every computed and binding-only basis.
    pub assumption_set: Option<String>,
    /// Tax multiplier — if set, this basis is derived from another basis
    /// by multiplying its reserve by this factor. No inner loop is run.
    /// The `derived_from` field specifies which basis to multiply.
    pub tax_multiplier: Option<f64>,
    /// Name of the basis to derive from (required when `tax_multiplier` is set).
    pub derived_from: Option<String>,
    /// Whether this basis's reserve takes its bundle's company expense. Read
    /// through [`Self::company_expense`]; unstated is `Include`. Refused on a
    /// derived or binding-only basis, which computes no reserve of its own.
    #[serde(default)]
    pub company_expense: Option<CompanyExpense>,
    /// Internal flag set by `hydrate_with_library` once any `method`
    /// reference has been resolved. Prevents double-hydration and lets
    /// downstream code distinguish hydrated bases for diagnostics.
    #[serde(skip)]
    pub hydrated: bool,
    /// **Phase 9.9** — Slot-shaped recipe — the canonical methodology
    /// for this basis. Populated by `hydrate_with_library` from the
    /// library entry's recipe. `None` for derived (tax) bases, which
    /// don't run an inner loop. Engine + assumption-resolution code
    /// reads everything via `*_resolved()` accessors that consult this
    /// field.
    #[serde(skip)]
    pub recipe: Option<crate::reserve_recipe::ReserveRecipe>,
}

impl ValuationBasisConfig {
    /// Returns `true` if this basis is derived from another (e.g., tax = 92.5% of stat).
    pub fn is_derived(&self) -> bool {
        self.tax_multiplier.is_some()
    }

    /// Whether this basis's reserve takes company expense (unstated: include).
    pub fn company_expense(&self) -> CompanyExpense {
        self.company_expense.unwrap_or_default()
    }

    /// Returns `true` if this basis is a **binding-only** entry — it
    /// has an `assumption_set` (so other bases' recipes can look it up
    /// by name) but no `method` of its own and no `derived_from` /
    /// `tax_multiplier`.
    ///
    /// Used for aux-basis bindings introduced by the
    /// assumption-bundle restructure: the recipe declares
    /// `deficiency.assumption_set = "alt_min_1980_cso"`, and the product
    /// TOML carries an `[[valuation_bases]]` entry with
    /// `name = "alt_min_1980_cso"`, `assumption_set = "..."` and
    /// nothing else. The engine doesn't compute this basis as a primary
    /// reserve; it only resolves the name → bundle binding when other
    /// bases' recipes need it.
    pub fn is_binding_only(&self) -> bool {
        self.method.is_none()
            && self.tax_multiplier.is_none()
            && self.derived_from.is_none()
            && self.assumption_set.is_some()
    }

    // ── Phase 9.9: recipe-derived accessors ───────────────────────────
    //
    // After Phase 9.9, `self.recipe` is the sole methodology source on
    // a basis (the four legacy mirror fields were removed). These
    // accessors derive the engine's fast-path inputs from the recipe;
    // they panic when called on a non-hydrated basis (a programmer
    // error — `hydrate_with_library` must run first).

    /// **Phase 9.10** — Resolve the reserve formula from the recipe.
    /// Returns `None` for derived bases (tax) which don't run an
    /// inner loop. Panics if called pre-hydration (recipe is required
    /// for non-derived bases).
    pub fn reserve_formula_resolved(&self) -> Option<ReserveFormula> {
        if self.is_derived() {
            return None;
        }
        Some(self.expect_recipe().reserve_formula)
    }

    /// **Phase 9.10** — Resolve the projection basis from the recipe.
    pub fn projection_basis_resolved(&self) -> InnerLoopBasis {
        self.expect_recipe().projection_basis
    }

    /// **Phase 9.10** — Resolve the premium treatment from the recipe's
    /// `valuation_premium` slot. Non-Phase-0 variants (TwoTierAlphaBeta
    /// etc.) map to `Continue` since the engine's identity-bypass fast
    /// path doesn't fire for those recipes (the dispatcher routes them).
    pub fn premium_treatment_resolved(&self) -> PremiumTreatment {
        use crate::reserve_recipe::ValuationPremiumSpec;
        match &self.expect_recipe().valuation_premium {
            ValuationPremiumSpec::Continue => PremiumTreatment::Continue,
            ValuationPremiumSpec::PaidUp => PremiumTreatment::PaidUp,
            ValuationPremiumSpec::Override { .. } => PremiumTreatment::Override,
            _ => PremiumTreatment::Continue,
        }
    }

    /// **Phase 9.10** — Resolve the premium override from the recipe's
    /// `valuation_premium` slot. Returns `Some(amount)` only when the
    /// recipe's valuation_premium is `Override { amount }`.
    pub fn premium_override_resolved(&self) -> Option<f64> {
        use crate::reserve_recipe::ValuationPremiumSpec;
        match &self.expect_recipe().valuation_premium {
            ValuationPremiumSpec::Override { amount } => Some(*amount),
            _ => None,
        }
    }

    /// **Phase 9.10** — Resolve the floor-at-zero flag from the recipe's
    /// `floors` stack.
    pub fn floor_at_zero_resolved(&self) -> bool {
        use crate::reserve_recipe::FloorKind;
        self.expect_recipe()
            .floors
            .stack
            .iter()
            .any(|f| matches!(f, FloorKind::Zero))
    }

    /// Internal: panic if the basis hasn't been hydrated. Calling the
    /// resolved-accessors pre-hydration is a programmer error.
    fn expect_recipe(&self) -> &crate::reserve_recipe::ReserveRecipe {
        self.recipe.as_ref().unwrap_or_else(|| {
            panic!(
                "Valuation basis '{}' has no recipe — call \
                 ProductConfigFile::hydrate_with_library() before reading \
                 the recipe-derived accessors.",
                self.name
            )
        })
    }

    /// Returns the assumption-set (bundle id) name this basis resolves
    /// against, or `""` when the basis carries none. Post-Step-6 every
    /// computed and binding-only basis declares an explicit
    /// `assumption_set`; an empty return resolves to no bundle and
    /// surfaces a clear downstream error. The returned string is the key
    /// passed to [`ValuationAssumptionRegistry::resolve_basis`].
    pub fn assumption_set_name(&self) -> &str {
        self.assumption_set.as_deref().unwrap_or("")
    }

    /// Build an `InnerLoopValuation` from this config and externally-supplied assumptions.
    ///
    /// The assumptions (discount rate, mortality, lapse) come from the assumption set
    /// for the policy's issue quarter — not from this config. This method pairs the
    /// product-level methodology with those runtime assumptions.
    ///
    /// Returns `None` for derived bases (tax) — those are computed post-hoc from
    /// the basis they reference.
    pub fn to_inner_loop_valuation<'a>(
        &self,
        mut assumptions: FlexibleAssumptions<'a>,
    ) -> Option<InnerLoopValuation<'a>> {
        if self.is_derived() {
            return None;
        }

        // #231: an excluded basis carries no company expense rows, so no path
        // books any for it — the cash-flow method included. Its closure also
        // ignores `pv_expenses`, because a carry path rebuilds the accumulator
        // from the outer basis's periods, which carry that basis's expense.
        let company_expense = self.company_expense();
        if company_expense == CompanyExpense::Exclude {
            assumptions.expenses = None;
        }

        // Phase 9.9 — read everything from the recipe (with legacy
        // fallback for pre-hydration call sites).
        let formula = self.reserve_formula_resolved()?;
        let premium_per_payment = match self.premium_treatment_resolved() {
            PremiumTreatment::Continue => None,
            PremiumTreatment::PaidUp => Some(0.0),
            PremiumTreatment::Override => Some(self.premium_override_resolved().unwrap_or(0.0)),
        };

        Some(InnerLoopValuation {
            basis_name: self.name.clone(),
            assumptions,
            reserve_fn: Arc::new(move |acc| formula.evaluate(acc, company_expense)),
            premium_per_payment,
            floor_at_zero: self.floor_at_zero_resolved(),
            // Phase 9.5 — propagate the basis's hydrated recipe so the engine
            // can route non-identity recipes through the dispatcher. Identity
            // recipes (Phase 0 — every legacy basis) take the existing fast
            // path.
            recipe: self.recipe.clone(),
            // Phase 9.6 — caller attaches prescribed / alt-min /
            // scenario-registry context via the builder methods on
            // InnerLoopValuation when the basis's recipe needs them.
            // Defaulting to None here keeps the existing call sites
            // backward-compatible; recipes that need a particular
            // field error clearly inside the dispatcher.
            prescribed_assumptions: None,
            alt_min_assumptions: None,
            scenario_registry: None,
        })
    }
}

/// Cycle step names as strings for TOML readability.
///
/// Maps 1:1 to `CycleStep` variants.
#[derive(Debug, Clone, Deserialize)]
pub enum CycleStepName {
    EnforceTaxLimits,
    ApplyPremium,
    EvaluateNoLapseGuarantee,
    CalculateDeathBenefit,
    CalculateNAAR,
    DeductCOI,
    DeductExpenseCharges,
    DeductSurrenderCharges,
    CreditInterest,
    ApplyMortality,
    ApplyLapse,
    ApplyOtherDecrements,
    MaintainPolicyLoan,
    ProcessWithdrawal,
    CalculateSurrenderValue,
    Evaluate7702,
    RecordEndOfPeriod,
}

impl From<CycleStepName> for CycleStep {
    fn from(name: CycleStepName) -> Self {
        match name {
            CycleStepName::EnforceTaxLimits => CycleStep::EnforceTaxLimits,
            CycleStepName::ApplyPremium => CycleStep::ApplyPremium,
            CycleStepName::EvaluateNoLapseGuarantee => CycleStep::EvaluateNoLapseGuarantee,
            CycleStepName::CalculateDeathBenefit => CycleStep::CalculateDeathBenefit,
            CycleStepName::CalculateNAAR => CycleStep::CalculateNAAR,
            CycleStepName::DeductCOI => CycleStep::DeductCOI,
            CycleStepName::DeductExpenseCharges => CycleStep::DeductExpenseCharges,
            CycleStepName::DeductSurrenderCharges => CycleStep::DeductSurrenderCharges,
            CycleStepName::CreditInterest => CycleStep::CreditInterest,
            CycleStepName::ApplyMortality => CycleStep::ApplyMortality,
            CycleStepName::ApplyLapse => CycleStep::ApplyLapse,
            CycleStepName::ApplyOtherDecrements => CycleStep::ApplyOtherDecrements,
            CycleStepName::MaintainPolicyLoan => CycleStep::MaintainPolicyLoan,
            CycleStepName::ProcessWithdrawal => CycleStep::ProcessWithdrawal,
            CycleStepName::CalculateSurrenderValue => CycleStep::CalculateSurrenderValue,
            CycleStepName::Evaluate7702 => CycleStep::Evaluate7702,
            CycleStepName::RecordEndOfPeriod => CycleStep::RecordEndOfPeriod,
        }
    }
}

// ============================================================================
// Conversion: TOML config + PolicyInputs → UniversalLifeProduct
// ============================================================================

/// Canonical post-TCJA IRC §807(d) tax reserve formula:
/// `min(statutory, max(multiplier · statutory, net_surrender_value))`.
///
/// Matches `insurance_core::alm::derived_reserve::us_tax_reserve` identically
/// so standalone `ProductConfigFile` and ALM block projections cannot diverge.
#[inline]
pub fn irc_807_tax_reserve(statutory: f64, multiplier: f64, net_surrender_value: f64) -> f64 {
    (statutory * multiplier)
        .max(net_surrender_value)
        .min(statutory)
}

impl ProductConfigFile {
    /// Parse a TOML string into a product config.
    pub fn from_toml(toml_str: &str) -> ActuarialResult<Self> {
        let config: Self = toml::from_str(toml_str).map_err(|e| {
            ActuarialError::FlexibleProduct(format!("Failed to parse product TOML: {}", e))
        })?;
        if config.no_lapse_guarantee.is_some() {
            return Err(ActuarialError::FlexibleProduct(
                "[no_lapse_guarantee] was renamed [enhanced_no_lapse_guarantee] \
                 (the ≤ 60-month minimum-premium provision is \
                 [basic_no_lapse_guarantee])"
                    .to_string(),
            ));
        }
        config.validate_valuation_bases()?;
        Ok(config)
    }

    /// Validate that valuation basis definitions are internally consistent.
    fn validate_valuation_bases(&self) -> ActuarialResult<()> {
        let names: Vec<&str> = self
            .valuation_bases
            .iter()
            .map(|b| b.name.as_str())
            .collect();

        // Check for duplicate names
        for (i, name) in names.iter().enumerate() {
            if names[..i].contains(name) {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "Duplicate valuation basis name: '{}'",
                    name
                )));
            }
        }

        if !self.valuation_rules.is_empty() {
            actuarial_math::common::validate_product_valuation_rules(
                &self.product.product_id,
                &self.valuation_rules,
                false,
            )
            .map_err(ActuarialError::FlexibleProduct)?;
            for rule in &self.valuation_rules {
                if let Some(ref ce) = rule.company_expense
                    && !matches!(ce.as_str(), "include" | "exclude")
                {
                    return Err(ActuarialError::FlexibleProduct(format!(
                        "product '{}' valuation_rule '{}': invalid company_expense '{}' \
                         (expected 'include' or 'exclude')",
                        self.product.product_id, rule.rule_id, ce
                    )));
                }
                if rule.company_expense.is_some() && rule.method.is_none() {
                    return Err(ActuarialError::FlexibleProduct(format!(
                        "product '{}' valuation_rule '{}' states `company_expense`, \
                         but specifies no `method`; remove `company_expense` or declare `method`",
                        self.product.product_id, rule.rule_id
                    )));
                }
            }
        }

        // Check that derived bases reference an existing non-derived basis
        for basis in &self.valuation_bases {
            if let Some(ref source) = basis.derived_from {
                let source_basis = self.valuation_bases.iter().find(|b| b.name == *source);
                let has_rule_source = self.valuation_rules.iter().any(|r| r.basis == *source);
                match source_basis {
                    None if !has_rule_source => {
                        return Err(ActuarialError::FlexibleProduct(format!(
                            "Valuation basis '{}' derives from '{}', which does not exist",
                            basis.name, source
                        )));
                    }
                    Some(src) if src.is_derived() => {
                        return Err(ActuarialError::FlexibleProduct(format!(
                            "Valuation basis '{}' derives from '{}', which is itself derived. \
                             Derived bases must reference a non-derived basis.",
                            basis.name, source
                        )));
                    }
                    _ => {}
                }
            }

            // **Phase 9.10** — Non-derived, non-binding-only bases must
            // reference a library `method`. Inline legacy methodology
            // fields were removed from `ValuationBasisConfig`; a
            // basis's methodology lives entirely in the recipe attached
            // via `hydrate_with_library`.
            //
            // Step 2 of the assumption-bundle rollout adds a third
            // legitimate shape: **binding-only** entries that name a
            // basis (so other bases' recipes can look it up by name)
            // and bind it to an `assumption_set`, but compute nothing
            // themselves. The `alt_min_1980_cso` entry on
            // `ul_standard.toml` is the canonical example.
            if !basis.is_derived() && !basis.is_binding_only() && basis.method.is_none() {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "Valuation basis '{}' requires a library `method` reference \
                     (only derived bases or binding-only aux entries can omit it)",
                    basis.name
                )));
            }
            if basis.company_expense.is_some() && (basis.is_derived() || basis.is_binding_only()) {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "Valuation basis '{}' states `company_expense`, but it computes no \
                     reserve of its own (derived or binding-only); remove it",
                    basis.name
                )));
            }
        }

        Ok(())
    }

    /// Resolve every `[[valuation_bases]]` entry that names a library
    /// `method`, populating its inline methodology fields from the library.
    /// Idempotent — safe to call more than once. Derived bases are skipped.
    ///
    /// Returns an error if any `method` name is missing from the library.
    /// Callers that ship products with only inline methodology may skip
    /// this step (or pass an `empty()` library) as long as no basis sets
    /// `method`.
    pub fn hydrate_with_library(
        &mut self,
        library: &crate::valuation_method::ValuationMethodLibrary,
    ) -> ActuarialResult<()> {
        for basis in &mut self.valuation_bases {
            if basis.hydrated || basis.is_derived() {
                continue;
            }
            let Some(method_name) = basis.method.clone() else {
                continue;
            };
            let entry = library
                .resolve(&method_name, basis.edition.as_deref())
                .map_err(|e| {
                    ActuarialError::FlexibleProduct(format!(
                        "Valuation basis '{}' references method '{}': {e}",
                        basis.name, method_name,
                    ))
                })?;
            // Phase 9.9 — only the recipe is the canonical source; the
            // basis's legacy mirror fields stay at default and are no
            // longer consulted by the engine path (every reader uses
            // the *_resolved() accessors, which read from the recipe).
            basis.recipe = Some(entry.as_recipe());
            basis.hydrated = true;
        }
        for rule in &self.valuation_rules {
            if let Some(ref method_name) = rule.method {
                library
                    .resolve(method_name, Some(rule.edition.as_str()))
                    .map_err(|e| {
                        ActuarialError::FlexibleProduct(format!(
                            "Valuation rule '{}' (basis '{}') references method '{}' edition '{}': {e}",
                            rule.rule_id, rule.basis, method_name, rule.edition
                        ))
                    })?;
            }
        }
        // **Phase 9.10** — The inline-legacy-fields fallback path
        // was removed. Every non-derived basis must reference a
        // library method; the parser-time validation above enforces
        // it.
        Ok(())
    }

    /// Strict check run at the top of `build*` paths — rejects bases that
    /// still name an unresolved `method` (the caller forgot to hydrate with
    /// a library) or are missing methodology after any hydration.
    fn ensure_ready_to_build(&self) -> ActuarialResult<()> {
        for basis in &self.valuation_bases {
            if basis.is_derived() || basis.is_binding_only() {
                continue;
            }
            if let Some(ref method_name) = basis.method
                && !basis.hydrated
            {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "Valuation basis '{}' references method '{}' but the product config was \
                         built without a method library. Call `hydrate_with_library` before `build`.",
                    basis.name, method_name,
                )));
            }
            // Phase 9.9 — recipe is the canonical methodology source.
            if basis.recipe.is_none() {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "Valuation basis '{}' is missing a recipe after hydration",
                    basis.name
                )));
            }
        }
        Ok(())
    }

    /// Apply derived bases (e.g., tax = 92.81% of statutory) to a reserves map
    /// without a cash-surrender-value floor.
    ///
    /// Prefer [`Self::apply_derived_reserves_with_csv`] whenever net surrender
    /// value is available so IRC §807(d)'s CSV floor and statutory cap
    /// (`min(stat, max(multiplier · stat, NSV))`) are applied consistently with
    /// ALM (`insurance_core::alm::derived_reserve::us_tax_reserve`).
    pub fn apply_derived_reserves(&self, reserves: &mut HashMap<String, f64>) {
        self.apply_derived_reserves_with_csv(reserves, None);
    }

    /// Apply derived bases to a reserves map, honoring IRC §807(d)
    /// (`min(source, max(multiplier · source, net_surrender_value))`) when
    /// `net_surrender_value` is `Some(nsv)`.
    pub fn apply_derived_reserves_with_csv(
        &self,
        reserves: &mut HashMap<String, f64>,
        net_surrender_value: Option<f64>,
    ) {
        for basis in &self.valuation_bases {
            if let (Some(multiplier), Some(source)) = (basis.tax_multiplier, &basis.derived_from)
                && let Some(&source_reserve) = reserves.get(source.as_str())
            {
                let value = match net_surrender_value {
                    Some(nsv) => irc_807_tax_reserve(source_reserve, multiplier, nsv),
                    None => source_reserve * multiplier,
                };
                reserves.insert(basis.name.clone(), value);
            }
        }
    }

    /// Returns the valuation bases that need inner-loop computation —
    /// excludes both derived bases (tax = mult × stat) and binding-only
    /// aux entries (e.g. `alt_min_1980_cso`, which only exists so other
    /// bases' recipes can look up its assumption_set by name).
    pub fn inner_loop_bases(&self) -> impl Iterator<Item = &ValuationBasisConfig> {
        self.valuation_bases
            .iter()
            .filter(|b| !b.is_derived() && !b.is_binding_only())
    }

    /// Returns the derived valuation bases (computed post-hoc from other bases).
    pub fn derived_bases(&self) -> impl Iterator<Item = &ValuationBasisConfig> {
        self.valuation_bases.iter().filter(|b| b.is_derived())
    }

    /// Load a product config from a TOML file.
    pub fn from_file(path: impl AsRef<Path>) -> ActuarialResult<Self> {
        let contents = std::fs::read_to_string(path.as_ref()).map_err(|e| {
            ActuarialError::FlexibleProduct(format!(
                "Failed to read product file '{}': {}",
                path.as_ref().display(),
                e
            ))
        })?;
        Self::from_toml(&contents)
    }

    /// Build a `UniversalLifeProduct` by combining the product config with
    /// policy-specific inputs.
    ///
    /// Validates policy inputs against the product's `[constraints]` and
    /// fills in defaults for any fields the policy doesn't specify.
    pub fn build(&self, policy: PolicyInputs) -> ActuarialResult<UniversalLifeProduct> {
        let p = &self.product;
        let c = &self.constraints;

        // Every non-derived valuation basis must have methodology resolved.
        // Callers that reference `[[valuation_bases]].method` names must call
        // `hydrate_with_library` first.
        self.ensure_ready_to_build()?;

        // Validate policy inputs against product constraints
        c.validate(&policy)?;

        // Resolve defaults
        let db_option = policy.db_option.unwrap_or(c.default_db_option);
        let premium_mode = policy.premium_mode.unwrap_or(c.default_premium_mode);

        // Convert charges (current + guaranteed)
        let charges: Vec<Charge> = self
            .charges
            .iter()
            .map(|ch| {
                let mut charge = Charge::new(ch.name.clone(), ch.amount)
                    .with_frequency(ch.frequency)
                    .with_basis(ch.basis)
                    .with_guaranteed_amount(ch.guaranteed_amount.unwrap_or(ch.amount));
                if let Some(ref sched) = ch.schedule {
                    charge = charge.with_schedule(sched.clone());
                }
                if let Some(ref sched) = ch.guaranteed_schedule {
                    charge = charge.with_guaranteed_schedule(sched.clone());
                }
                charge
            })
            .collect();

        // Convert surrender schedule
        let surrender_schedule = if let Some(ref ss) = self.surrender_schedule {
            if ss.is_percentage {
                SurrenderChargeSchedule::percentage(ss.charges.clone())
            } else {
                SurrenderChargeSchedule::flat(ss.charges.clone())
            }
        } else {
            SurrenderChargeSchedule::default()
        };

        // Convert cycle steps (product-level takes priority over root-level)
        let enhanced_nlg = self
            .enhanced_no_lapse_guarantee
            .as_ref()
            .is_some_and(|n| n.enabled);
        let cycle_steps = if let Some(steps) = p.cycle_steps.as_ref().or(self.cycle_steps.as_ref())
        {
            let steps: Vec<CycleStep> = steps.iter().cloned().map(CycleStep::from).collect();
            // A declared guarantee whose cycle never tests it is inert: it
            // would never engage, silently.
            if enhanced_nlg && !steps.contains(&CycleStep::EvaluateNoLapseGuarantee) {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "product '{}': [enhanced_no_lapse_guarantee] is enabled but cycle_steps \
                     has no EvaluateNoLapseGuarantee step",
                    self.product.product_id
                )));
            }
            if self.withdrawal.is_some() && !steps.contains(&CycleStep::ProcessWithdrawal) {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "product '{}': [withdrawal] is declared but cycle_steps has no \
                     ProcessWithdrawal step",
                    self.product.product_id
                )));
            }
            steps
        } else {
            // The standard cycle with optional guarantee test after premium
            // and optional withdrawal after CreditInterest.
            let mut steps = CycleStep::standard_ul_cycle();
            if enhanced_nlg {
                let at = steps
                    .iter()
                    .position(|s| *s == CycleStep::ApplyPremium)
                    .expect("the standard cycle applies premium")
                    + 1;
                steps.insert(at, CycleStep::EvaluateNoLapseGuarantee);
            }
            if self.withdrawal.is_some() {
                let at = steps
                    .iter()
                    .position(|s| *s == CycleStep::CreditInterest)
                    .expect("the standard cycle credits interest")
                    + 1;
                steps.insert(at, CycleStep::ProcessWithdrawal);
            }
            steps
        };

        // Corridor factors
        let corridor_factors: Vec<f64> = self
            .corridor_factors
            .clone()
            .unwrap_or_else(|| vec![2.5; 122]);

        // Resolve rate table mappings against policy characteristics.
        // Produces separate current and guaranteed maps.
        let (resolved_current, resolved_guaranteed) =
            self.resolve_tables(&policy.characteristics)?;

        // For backward compat, set coi_table_name from resolved current "coi" role
        let coi_table_name = resolved_current.get("coi").cloned().unwrap_or_default();

        let mut product = UniversalLifeProduct::new(
            p.product_id.clone(),
            policy.issue_age,
            policy.face_amount,
            policy.target_premium,
        )
        .with_db_option(db_option)
        .with_coi_rate_convention(p.coi_rate_convention)
        .with_guaranteed_rate(p.guaranteed_interest_rate)
        .with_premium_mode(premium_mode)
        .with_coi_table(coi_table_name)
        .with_charges(charges)
        .with_surrender_schedule(surrender_schedule)
        .with_corridor_factors(corridor_factors)
        .with_cycle_steps(cycle_steps);

        product.resolved_tables_current = resolved_current;
        product.resolved_tables_guaranteed = resolved_guaranteed;
        product.characteristics = policy.characteristics;

        // Wire the basic guarantee (Minimum Monthly Premium provision).
        if let Some(ref basic) = self.basic_no_lapse_guarantee {
            use crate::nlg::MAX_BASIC_NLG_MONTHS;
            if basic.period_months == 0 || basic.period_months > MAX_BASIC_NLG_MONTHS {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "product '{}': [basic_no_lapse_guarantee] period_months = {} is outside \
                     1..={MAX_BASIC_NLG_MONTHS}; a longer guarantee is a secondary guarantee \
                     and belongs in [enhanced_no_lapse_guarantee]",
                    self.product.product_id, basic.period_months
                )));
            }
            if let Some(ref table) = basic.minimum_monthly_premium_table {
                for resolved in [
                    &mut product.resolved_tables_current,
                    &mut product.resolved_tables_guaranteed,
                ] {
                    resolved.insert("basic_nlg_mmp".to_string(), table.clone());
                }
            }
            product.basic_nlg = Some(crate::nlg::BasicNoLapseGuaranteeSpec {
                period_months: basic.period_months,
                rate_table_name: basic.minimum_monthly_premium_table.clone(),
            });
        }

        // Wire NLG configuration
        if let Some(ref nlg_config) = self.enhanced_no_lapse_guarantee
            && nlg_config.enabled
        {
            if nlg_config.guarantee_period == GuaranteePeriod::Months(0) {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "product '{}': [enhanced_no_lapse_guarantee] guarantee_period of 0 months; \
                     disable the guarantee instead",
                    self.product.product_id
                )));
            }
            let accumulation_rate_monthly = if nlg_config.accumulate_with_interest {
                actuarial_math::common::det_math::compound_monthly_rate(
                    nlg_config.accumulation_rate,
                )
            } else {
                0.0
            };

            let nlg_type = match nlg_config.nlg_type {
                NlgTypeConfig::PremiumFunding => NlgType::PremiumFunding,
                NlgTypeConfig::ShadowAccount => NlgType::ShadowAccount,
                NlgTypeConfig::Hybrid => NlgType::Hybrid {
                    early_years: nlg_config.hybrid_early_years.unwrap_or(5),
                },
            };

            // Enforce the shadow-account cap so the engine can rely on a
            // fixed-size stack array for per-shadow resolved COI rates.
            use super::nlg::MAX_SHADOW_ACCOUNTS;
            if nlg_config.shadow_accounts.len() > MAX_SHADOW_ACCOUNTS {
                return Err(ActuarialError::validation(format!(
                    "enhanced_no_lapse_guarantee.shadow_accounts: at most {} shadow accounts \
                         supported (got {}); raise MAX_SHADOW_ACCOUNTS if a product \
                         legitimately needs more",
                    MAX_SHADOW_ACCOUNTS,
                    nlg_config.shadow_accounts.len(),
                )));
            }

            // Convert shadow account configs to runtime specs
            let shadow_accounts: Vec<ShadowAccountSpec> = nlg_config
                .shadow_accounts
                .iter()
                .map(|sa| {
                    let charges = sa
                        .charges
                        .iter()
                        .map(|ch| {
                            let mut charge = Charge::new(ch.name.clone(), ch.amount)
                                .with_frequency(ch.frequency)
                                .with_basis(ch.basis)
                                .with_guaranteed_amount(ch.guaranteed_amount.unwrap_or(ch.amount));
                            if let Some(ref sched) = ch.schedule {
                                charge = charge.with_schedule(sched.clone());
                            }
                            if let Some(ref sched) = ch.guaranteed_schedule {
                                charge = charge.with_guaranteed_schedule(sched.clone());
                            }
                            charge
                        })
                        .collect();

                    ShadowAccountSpec {
                        name: sa.name.clone(),
                        charges,
                        coi_table_name: sa.coi_table_role.clone(),
                        coi_rate_convention: sa
                            .coi_rate_convention
                            .unwrap_or(p.coi_rate_convention),
                        credited_rate_schedule: sa.credited_rate_schedule.clone(),
                        grace_period_months: sa.grace_period_months,
                    }
                })
                .collect();

            // Register shadow COI table roles for resolution
            for sa in &shadow_accounts {
                product
                    .resolved_tables_current
                    .insert(sa.coi_table_name.clone(), sa.coi_table_name.clone());
                product
                    .resolved_tables_guaranteed
                    .insert(sa.coi_table_name.clone(), sa.coi_table_name.clone());
            }

            // Convert CG bucket config if present
            let cg_buckets = nlg_config.cg_buckets.as_ref().map(|cg| {
                // Register CG COI table roles
                product
                    .resolved_tables_current
                    .insert(cg.coi_table_a_role.clone(), cg.coi_table_a_role.clone());
                product
                    .resolved_tables_guaranteed
                    .insert(cg.coi_table_a_role.clone(), cg.coi_table_a_role.clone());
                product
                    .resolved_tables_current
                    .insert(cg.coi_table_b_role.clone(), cg.coi_table_b_role.clone());
                product
                    .resolved_tables_guaranteed
                    .insert(cg.coi_table_b_role.clone(), cg.coi_table_b_role.clone());

                super::CgBucketSpec {
                    cg1_rate_monthly: actuarial_math::common::det_math::compound_monthly_rate(
                        cg.cg1_interest_rate,
                    ),
                    cg2_rate_monthly: actuarial_math::common::det_math::compound_monthly_rate(
                        cg.cg2_interest_rate,
                    ),
                    cg3_rate_monthly: actuarial_math::common::det_math::compound_monthly_rate(
                        cg.cg3_interest_rate,
                    ),
                    monthly_admin_fee: cg.monthly_admin_fee,
                    monthly_expense_charge: cg.monthly_expense_charge,
                    expense_charge_duration_years: cg.expense_charge_duration_years,
                    premium_expense_pct_to_target: cg.premium_expense_pct_to_target,
                    premium_expense_pct_over_target: cg.premium_expense_pct_over_target,
                    db_discount_factor: cg.db_discount_factor,
                    annual_charge: cg.annual_charge,
                    annual_charge_month: cg.annual_charge_month,
                    coi_table_a_name: cg.coi_table_a_role.clone(),
                    coi_table_b_name: cg.coi_table_b_role.clone(),
                }
            });

            product.nlg = Some(NoLapseGuaranteeSpec {
                enabled: true,
                catch_up_allowed: nlg_config.catch_up_allowed,
                test_frequency: nlg_config.test_frequency,
                accumulate_with_interest: nlg_config.accumulate_with_interest,
                accumulation_rate_monthly,
                schedule_table_name: nlg_config.schedule_table.clone().unwrap_or_default(),
                nlg_type,
                shadow_accounts,
                cg_buckets,
                guarantee_months: nlg_config.guarantee_period.months(),
            });

            // Add the schedule table to resolved tables if present
            if let Some(ref table) = nlg_config.schedule_table {
                product
                    .resolved_tables_current
                    .insert("nlg_schedule".to_string(), table.clone());
                product
                    .resolved_tables_guaranteed
                    .insert("nlg_schedule".to_string(), table.clone());
            }
        }

        // Wire policy loan configuration
        if let Some(ref loan_config) = self.policy_loan {
            product.loan_spec = Some(PolicyLoanSpec {
                loan_interest_rate_monthly: actuarial_math::common::det_math::compound_monthly_rate(
                    loan_config.loan_interest_rate,
                ),
                loan_credited_rate_monthly: actuarial_math::common::det_math::compound_monthly_rate(
                    loan_config.loan_credited_rate,
                ),
                interest_convention: loan_config.interest_convention,
                preferred_loan_after_year: loan_config.preferred_loan_after_year,
                preferred_interest_rate_monthly:
                    actuarial_math::common::det_math::compound_monthly_rate(
                        loan_config.preferred_loan_interest_rate,
                    ),
                preferred_credited_rate_monthly:
                    actuarial_math::common::det_math::compound_monthly_rate(
                        loan_config.preferred_loan_credited_rate,
                    ),
            });
        }
        check_loan_step(
            &self.product.product_id,
            &product.cycle_steps,
            product.loan_spec.is_some(),
        )?;

        product.maturity_age = self.maturity_age;

        // Wire withdrawal configuration
        if let Some(ref wd) = self.withdrawal {
            product.withdrawal_spec = Some(WithdrawalSpec {
                free_withdrawal_pct: wd.free_withdrawal_pct,
                fee_per_withdrawal: wd.fee_per_withdrawal,
                available_after_year: wd.available_after_year,
                min_remaining_face: wd.min_remaining_face,
            });
        }

        // Wire 7702 tax qualification
        if let Some(ref tq_config) = self.tax_qualification
            && tq_config.enabled
        {
            use super::tax7702::{TaxQualificationSpec, TaxQualificationTest};

            let test = match tq_config.test.as_str() {
                "GPT" | "gpt" => TaxQualificationTest::GPT,
                "CVAT" | "cvat" => TaxQualificationTest::CVAT,
                other => {
                    return Err(ActuarialError::validation(format!(
                        "Unknown 7702 test type: '{}' (expected GPT or CVAT)",
                        other
                    )));
                }
            };

            // Register rate table roles for resolution on both bases
            for (role, opt_table) in [
                ("cvat_nsp", &tq_config.cvat_nsp_table),
                ("gpt_gsp", &tq_config.gpt_gsp_table),
                ("gpt_glp", &tq_config.gpt_glp_table),
            ] {
                if let Some(table) = opt_table {
                    product
                        .resolved_tables_current
                        .insert(role.to_string(), table.clone());
                    product
                        .resolved_tables_guaranteed
                        .insert(role.to_string(), table.clone());
                }
            }

            product.tax_qualification = Some(TaxQualificationSpec {
                test,
                statutory_interest_rate: tq_config.statutory_interest_rate,
                mortality_basis: tq_config.mortality_basis.clone(),
            });
        }

        // Wire tiered COI configuration
        if let Some(ref tc_config) = self.tiered_coi {
            let spec = tc_config.to_spec();
            // has_base_rate_table: true if the resolved current map has a "coi" entry
            let has_table = product.resolved_tables_current.contains_key("coi")
                || !product.coi_table_name.is_empty();
            spec.validate(has_table)
                .map_err(ActuarialError::validation)?;
            product.tiered_coi = Some(spec);
        }

        // Wire banded COI configuration. Mutually exclusive with tiered_coi —
        // they are semantically incompatible (marginal bracket vs. select-one).
        if let Some(ref bc_config) = self.banded_coi {
            if self.tiered_coi.is_some() {
                return Err(ActuarialError::validation(
                    "tiered_coi and banded_coi are mutually exclusive; configure at most one",
                ));
            }
            let spec = bc_config.to_spec();
            let has_table = product.resolved_tables_current.contains_key("coi")
                || !product.coi_table_name.is_empty();
            spec.validate(has_table)
                .map_err(ActuarialError::validation)?;

            // Register each band's RateTable role so the registry resolver
            // can hand back a real `&RateTable` for that name at projection time.
            // The role key equals the table_name (identity mapping), mirroring
            // how shadow COI and CG COI tables are registered.
            for band in &spec.bands {
                if let BandedCoiRateBasis::RateTable { table_name } = &band.rate_basis {
                    product
                        .resolved_tables_current
                        .insert(table_name.clone(), table_name.clone());
                    product
                        .resolved_tables_guaranteed
                        .insert(table_name.clone(), table_name.clone());
                }
            }

            product.banded_coi = Some(spec);
        }

        // VUL separate-account investment-option menu.
        if !self.investment_option.is_empty() {
            use crate::product::VulProxy;
            let parse_proxy =
                |tenor: Option<u32>, spread: Option<f64>, ctx: &str| match (tenor, spread) {
                    (Some(tenor_months), Some(spread)) => Ok(Some(VulProxy {
                        tenor_months,
                        spread,
                    })),
                    (None, None) => Ok(None),
                    _ => Err(ActuarialError::FlexibleProduct(format!(
                        "{ctx}: proxy_tenor_months and proxy_spread must be set together"
                    ))),
                };

            let mut options = Vec::with_capacity(self.investment_option.len());
            for opt in &self.investment_option {
                let asset_class = crate::AssetClass::parse(&opt.class).ok_or_else(|| {
                    ActuarialError::FlexibleProduct(format!(
                        "investment_option: unknown asset class '{}'",
                        opt.class
                    ))
                })?;
                let proxy = parse_proxy(
                    opt.proxy_tenor_months,
                    opt.proxy_spread,
                    &format!("investment_option {}", opt.class),
                )?;
                options.push(crate::product::VulSeparateAccountOption::new(
                    asset_class,
                    opt.expense,
                    opt.gross_return,
                    proxy,
                ));
            }
            product.separate_account_options = options;

            // VR-4: a VUL product MUST declare a default rate-derived proxy.
            let default_proxy = self.separate_account.as_ref().map(|sa| VulProxy {
                tenor_months: sa.proxy_tenor_months,
                spread: sa.proxy_spread,
            });
            product.vul_default_proxy = Some(default_proxy.ok_or_else(|| {
                ActuarialError::FlexibleProduct(
                    "VUL product with investment_option(s) requires a [separate_account] \
                     default proxy (proxy_tenor_months + proxy_spread)"
                        .to_string(),
                )
            })?);
        }

        // spec/iul-indexed-crediting FR-1: the indexed ladder.
        if let Some(ic) = &self.indexed_crediting {
            if !product.separate_account_options.is_empty() {
                return Err(ActuarialError::FlexibleProduct(
                    "[indexed_crediting] and [[investment_option]] on one product: an IUL \
                     credits on the fund-bucket ladder, a VUL on the separate account"
                        .into(),
                ));
            }
            if ic.strategies.is_empty() {
                return Err(ActuarialError::FlexibleProduct(
                    "[indexed_crediting] declares no [[indexed_crediting.strategies]]".into(),
                ));
            }
            let total: f64 = ic.strategies.iter().map(|st| st.allocation).sum();
            if (total - 1.0).abs() > 1e-9 {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "[indexed_crediting] strategy allocations sum to {total}, not 1"
                )));
            }
            for st in &ic.strategies {
                if st.floor > st.cap {
                    return Err(ActuarialError::FlexibleProduct(format!(
                        "indexed strategy '{}': floor {} above cap {}",
                        st.name, st.floor, st.cap
                    )));
                }
                if st.participation <= 0.0 || st.term_months == 0 || st.allocation < 0.0 {
                    return Err(ActuarialError::FlexibleProduct(format!(
                        "indexed strategy '{}': participation must be positive, term_months \
                         non-zero and allocation non-negative",
                        st.name
                    )));
                }
            }
            product.indexed_crediting = Some(crate::product::IndexedCrediting {
                holding_rate_annual: ic.holding_rate,
                buy_in_delay_months: ic.buy_in_delay_months,
                charge_strategy: ic.charge_deduction.into(),
                strategies: ic
                    .strategies
                    .iter()
                    .map(|st| {
                        (
                            crate::fund_bucket::IndexSegmentConfig {
                                term_months: st.term_months,
                                cap: st.cap,
                                par_rate: st.participation,
                                floor: st.floor,
                                index_id: st.index.clone(),
                                buy_in_delay_months: ic.buy_in_delay_months,
                                eligible_value_method: st.eligible_value.into(),
                            },
                            st.allocation,
                        )
                    })
                    .collect(),
                index_map: ic.index_map.clone(),
            });
        }

        // Resolve VM-20 reserving category (`REQ-024`): explicit override wins;
        // otherwise UL products with any NLG schedule, basic NLG MMP, or shadow
        // account default to `Ulsg`, and `AllOther` otherwise.
        let default_vm20_category =
            if product.nlg.as_ref().is_some_and(|n| n.enabled) || product.basic_nlg.is_some() {
                crate::product::Vm20ReservingCategory::Ulsg
            } else {
                crate::product::Vm20ReservingCategory::AllOther
            };
        if let Some(explicit_cat) = p.vm20_reserving_category.or(self.vm20_reserving_category) {
            product.vm20_reserving_category = explicit_cat;
            product.vm20_category_overridden = true;
        } else {
            product.vm20_reserving_category = default_vm20_category;
        }

        // `spec/ul-driver` REQ-203: validate the step list after all optional
        // specs (tax_qualification, withdrawal_spec, loans, NLG) are wired.
        crate::cycle::resolve(&product).map_err(ActuarialError::FlexibleProduct)?;

        Ok(product)
    }

    /// Build a product and resolve rate tables from a registry.
    ///
    /// This is the preferred entry point when you have a `RateTableRegistry`
    /// loaded from CSV files. It does everything `build()` does, plus:
    ///
    /// - **Corridor factors**: If `corridor_factors_table` is set, loads the
    ///   table from the registry and populates the product's corridor factors
    ///   vector (indexed by attained age).
    ///
    /// The product's `resolved_tables_current` and `resolved_tables_guaranteed`
    /// maps contain registry keys (file stems) that can be passed to
    /// `RateTableRegistry::resolve_for_product()` to get actual `&RateTable`
    /// references at projection time.
    pub fn build_with_registry(
        &self,
        policy: PolicyInputs,
        registry: &RateTableRegistry,
    ) -> ActuarialResult<UniversalLifeProduct> {
        let mut product = self.build(policy)?;

        // Resolve corridor factors from registry if a table reference is specified
        if let Some(ref table_name) = self.corridor_factors_table {
            let table = registry.resolve_single(table_name).map_err(|_| {
                ActuarialError::FlexibleProduct(format!(
                    "corridor_factors_table '{}' not found in registry",
                    table_name
                ))
            })?;

            // Build corridor factors vector indexed by attained age.
            // The table's first dimension should be attained age.
            let dims = table.dimensions();
            if dims.is_empty() {
                return Err(ActuarialError::FlexibleProduct(format!(
                    "corridor_factors_table '{}' has no dimensions",
                    table_name
                )));
            }

            let age_dim = &dims[0];
            let max_age = age_dim.max as usize;
            let mut factors = vec![0.0_f64; max_age + 1];
            for age in age_dim.min..=age_dim.max {
                if let Some(val) = table.get(&[age]) {
                    factors[age as usize] = val;
                }
            }
            product.corridor_factors = Arc::from(factors);
        }

        Ok(product)
    }

    /// Resolve rate table mappings against policy characteristics.
    ///
    /// Produces two maps: one for current and one for guaranteed projection
    /// basis. Mappings with `basis = "Both"` (the default) appear in both.
    /// For roles that only have `Both` mappings, current and guaranteed
    /// resolve to the same table. Guaranteed roles with no explicit
    /// guaranteed mapping fall back to the current mapping.
    fn resolve_tables(
        &self,
        characteristics: &HashMap<String, String>,
    ) -> ActuarialResult<(HashMap<String, String>, HashMap<String, String>)> {
        let mut current = HashMap::new();
        let mut guaranteed = HashMap::new();

        // For each mapping, check if characteristics match and insert into
        // the appropriate map(s). First match per (role, basis) wins.
        for mapping in &self.rate_table_mappings {
            let matches = mapping.match_on.iter().all(|(key, value)| {
                characteristics
                    .get(key)
                    .map(|v| v == value)
                    .unwrap_or(false)
            });

            if !matches {
                continue;
            }

            match mapping.basis {
                TableBasis::Both => {
                    current
                        .entry(mapping.role.clone())
                        .or_insert_with(|| mapping.table.clone());
                    guaranteed
                        .entry(mapping.role.clone())
                        .or_insert_with(|| mapping.table.clone());
                }
                TableBasis::Current => {
                    current
                        .entry(mapping.role.clone())
                        .or_insert_with(|| mapping.table.clone());
                }
                TableBasis::Guaranteed => {
                    guaranteed
                        .entry(mapping.role.clone())
                        .or_insert_with(|| mapping.table.clone());
                }
            }
        }

        // Guaranteed falls back to current for roles without explicit guaranteed mapping
        for (role, table) in &current {
            guaranteed
                .entry(role.clone())
                .or_insert_with(|| table.clone());
        }

        // Check that all roles have been resolved in the current map
        let all_roles: std::collections::HashSet<&str> = self
            .rate_table_mappings
            .iter()
            .map(|m| m.role.as_str())
            .collect();

        let unresolved: Vec<&str> = all_roles
            .iter()
            .filter(|role| !current.contains_key(**role))
            .copied()
            .collect();

        if !unresolved.is_empty() {
            return Err(ActuarialError::FlexibleProduct(format!(
                "No matching rate table for role(s): {} (characteristics: {:?})",
                unresolved.join(", "),
                characteristics
            )));
        }

        // Also add corridor_factors_table if specified
        if let Some(ref table) = self.corridor_factors_table {
            current.insert("corridor_factors".to_string(), table.clone());
            guaranteed.insert("corridor_factors".to_string(), table.clone());
        }

        Ok((current, guaranteed))
    }
}

// ============================================================================
// Tests
// ============================================================================

/// The loan step's place in the cycle (`spec/ul-loans` REQ-205, REQ-206). A
/// `[policy_loan]` that no `MaintainPolicyLoan` step maintains would open a
/// loan that never accrues. The step must come immediately after
/// `CreditInterest`: then a lapse settles the loan as it stood before the
/// month's interest in the UL, IUL and VUL cycles, and a death after it, in
/// every cycle, GUL's included, whose `ApplyLapse` follows `CreditInterest`.
fn check_loan_step(
    product_id: &str,
    steps: &[CycleStep],
    offers_loans: bool,
) -> ActuarialResult<()> {
    let at = steps
        .iter()
        .position(|s| *s == CycleStep::MaintainPolicyLoan);
    match at {
        None if offers_loans => Err(ActuarialError::FlexibleProduct(format!(
            "product '{product_id}': [policy_loan] is declared but cycle_steps has no \
             MaintainPolicyLoan step, so the loan would never be maintained"
        ))),
        Some(i) if i == 0 || steps[i - 1] != CycleStep::CreditInterest => {
            Err(ActuarialError::FlexibleProduct(format!(
                "product '{product_id}': MaintainPolicyLoan is step {} of cycle_steps; it must \
                 come immediately after CreditInterest",
                i + 1
            )))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::ProjectionBasis;
    use super::*;

    /// Load the shared valuation-method library from the workspace root so
    /// tests that read `../data/products/*.toml` (which now reference named
    /// methods) can resolve those references. Returns an empty library when
    /// the directory is missing (tests skip in that case anyway).
    fn workspace_method_library() -> crate::valuation_method::ValuationMethodLibrary {
        let path = std::path::Path::new("../data/valuation-methods");
        if path.is_dir() {
            crate::valuation_method::ValuationMethodLibrary::from_directory(path)
                .expect("workspace method library should load cleanly")
        } else {
            crate::valuation_method::ValuationMethodLibrary::empty()
        }
    }

    const SAMPLE_TOML: &str = r#"
[product]
product_id = "UL_2025_Standard"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04

[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12

[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"

[[charges]]
name = "premium_load"
amount = 0.06
frequency = "PerPremium"
basis = "PercentOfPremium"

[[charges]]
name = "unit_load"
amount = 0.40
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.60, 0.55, 0.50, 0.45, 0.40]

[surrender_schedule]
is_percentage = true
charges = [0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]
"#;

    fn sample_policy() -> PolicyInputs {
        PolicyInputs {
            issue_age: 35,
            face_amount: 500_000.0,
            target_premium: 5000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        }
    }

    #[test]
    fn test_parse_product_toml() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        assert_eq!(config.product.product_id, "UL_2025_Standard");
        assert_eq!(config.charges.len(), 3);
        assert!(config.surrender_schedule.is_some());
        assert_eq!(config.constraints.issue_age, [18, 80]);
        assert_eq!(config.constraints.default_premium_mode, 12);
    }

    #[test]
    fn test_build_product_from_toml() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        let product = config.build(sample_policy()).unwrap();

        // Product-level fields from TOML
        assert_eq!(product.product_id, "UL_2025_Standard");
        assert_eq!(product.coi_rate_convention, CoiRateConvention::Compound);
        assert_eq!(product.guaranteed_interest_rate, 0.04);

        // Defaults from constraints
        assert_eq!(product.db_option, DeathBenefitOption::LevelA);
        assert_eq!(product.premium_mode, 12);

        // Policy-level fields from PolicyInputs
        assert_eq!(product.issue_age, 35);
        assert_eq!(product.face_amount, 500_000.0);
        assert_eq!(product.target_premium, 5000.0);

        // Charges
        assert_eq!(product.charges.len(), 3);
        assert_eq!(product.charges[0].name, "policy_fee");
        assert_eq!(product.charges[0].amount, 120.0);
        assert_eq!(product.charges[0].frequency, ChargeFrequency::Annual);
        assert_eq!(product.charges[0].basis, ChargeBasis::Flat);

        assert_eq!(product.charges[1].name, "premium_load");
        assert_eq!(product.charges[1].basis, ChargeBasis::PercentOfPremium);

        assert_eq!(product.charges[2].name, "unit_load");
        assert!(product.charges[2].schedule.is_some());
        assert_eq!(product.charges[2].schedule.as_ref().unwrap().len(), 5);

        // Surrender schedule
        let sv = product
            .surrender_schedule
            .calculate_surrender_value(1, 100_000.0);
        assert_eq!(sv, 90_000.0);

        // Default cycle steps
        assert_eq!(product.cycle_steps, CycleStep::standard_ul_cycle());
    }

    #[test]
    fn test_defaults_applied_when_policy_omits() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();

        // Policy specifies nothing optional → gets defaults
        let product = config.build(sample_policy()).unwrap();
        assert_eq!(product.db_option, DeathBenefitOption::LevelA);
        assert_eq!(product.premium_mode, 12);
    }

    #[test]
    fn test_policy_overrides_defaults() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();

        let product = config
            .build(PolicyInputs {
                issue_age: 40,
                face_amount: 500_000.0,
                target_premium: 5000.0,
                db_option: Some(DeathBenefitOption::IncreasingB),
                premium_mode: Some(1),
                characteristics: HashMap::new(),
            })
            .unwrap();

        assert_eq!(product.db_option, DeathBenefitOption::IncreasingB);
        assert_eq!(product.premium_mode, 1);
    }

    #[test]
    fn test_config_reusable_across_policies() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();

        let young = config
            .build(PolicyInputs {
                issue_age: 25,
                face_amount: 250_000.0,
                target_premium: 2000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        let old = config
            .build(PolicyInputs {
                issue_age: 55,
                face_amount: 1_000_000.0,
                target_premium: 12000.0,
                db_option: Some(DeathBenefitOption::IncreasingB),
                premium_mode: Some(1),
                characteristics: HashMap::new(),
            })
            .unwrap();

        // Same product rules
        assert_eq!(young.product_id, old.product_id);
        assert_eq!(young.charges.len(), old.charges.len());
        assert_eq!(young.coi_rate_convention, old.coi_rate_convention);

        // Different policy data
        assert_eq!(young.issue_age, 25);
        assert_eq!(old.issue_age, 55);
        assert_eq!(young.face_amount, 250_000.0);
        assert_eq!(old.face_amount, 1_000_000.0);

        // Defaults vs overrides
        assert_eq!(young.db_option, DeathBenefitOption::LevelA);
        assert_eq!(old.db_option, DeathBenefitOption::IncreasingB);
        assert_eq!(young.premium_mode, 12);
        assert_eq!(old.premium_mode, 1);
    }

    // ── Constraint validation tests ─────────────────────────────────

    #[test]
    fn test_issue_age_too_young() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        let result = config.build(PolicyInputs {
            issue_age: 10, // min is 18
            face_amount: 100_000.0,
            target_premium: 1000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        });
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Issue age 10"), "Got: {}", err);
        assert!(err.contains("[18, 80]"), "Got: {}", err);
    }

    #[test]
    fn test_issue_age_too_old() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        let result = config.build(PolicyInputs {
            issue_age: 85, // max is 80
            face_amount: 100_000.0,
            target_premium: 1000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        });
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Issue age 85"));
    }

    #[test]
    fn test_face_amount_below_minimum() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        let result = config.build(PolicyInputs {
            issue_age: 35,
            face_amount: 10_000.0, // min is 25,000
            target_premium: 1000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        });
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Face amount"));
    }

    #[test]
    fn test_face_amount_above_maximum() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        let result = config.build(PolicyInputs {
            issue_age: 35,
            face_amount: 50_000_000.0, // max is 10M
            target_premium: 1000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::new(),
        });
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Face amount"));
    }

    #[test]
    fn test_disallowed_db_option() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        // SAMPLE_TOML allows LevelA and IncreasingB, not ReturnOfPremiumC
        let result = config.build(PolicyInputs {
            issue_age: 35,
            face_amount: 100_000.0,
            target_premium: 1000.0,
            db_option: Some(DeathBenefitOption::ReturnOfPremiumC),
            premium_mode: None,
            characteristics: HashMap::new(),
        });
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Death benefit option")
        );
    }

    #[test]
    fn test_disallowed_premium_mode() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        // SAMPLE_TOML allows [1, 12], not 4 (quarterly)
        let result = config.build(PolicyInputs {
            issue_age: 35,
            face_amount: 100_000.0,
            target_premium: 1000.0,
            db_option: None,
            premium_mode: Some(4),
            characteristics: HashMap::new(),
        });
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Premium mode 4"));
    }

    #[test]
    fn test_boundary_values_pass() {
        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();

        // Exactly at min issue age
        config
            .build(PolicyInputs {
                issue_age: 18,
                face_amount: 25_000.0,
                target_premium: 500.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        // Exactly at max issue age
        config
            .build(PolicyInputs {
                issue_age: 80,
                face_amount: 10_000_000.0,
                target_premium: 100_000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();
    }

    // ── Remaining tests ─────────────────────────────────────────────

    #[test]
    fn test_minimal_toml_no_constraints() {
        let toml = r#"
[product]
product_id = "UL_Minimal"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();

        // No constraints section → wide-open defaults
        assert_eq!(config.constraints.issue_age, [0, 120]);

        let product = config
            .build(PolicyInputs {
                issue_age: 40,
                face_amount: 100_000.0,
                target_premium: 2000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        assert_eq!(product.product_id, "UL_Minimal");
        assert_eq!(product.issue_age, 40);
        assert_eq!(product.db_option, DeathBenefitOption::default());
        assert_eq!(product.coi_rate_convention, CoiRateConvention::default());
        assert!(product.charges.is_empty());
        assert_eq!(product.cycle_steps, CycleStep::standard_ul_cycle());
    }

    #[test]
    fn test_custom_cycle_steps() {
        let toml = r#"
[product]
product_id = "VUL_Custom"

cycle_steps = [
    "ApplyPremium",
    "DeductExpenseCharges",
    "CreditInterest",
    "CalculateDeathBenefit",
    "CalculateNAAR",
    "DeductCOI",
    "ApplyMortality",
    "ApplyLapse",
    "CalculateSurrenderValue",
    "RecordEndOfPeriod",
]
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 45,
                face_amount: 1_000_000.0,
                target_premium: 15000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        // Interest before COI (VUL-style)
        let interest_pos = product
            .cycle_steps
            .iter()
            .position(|&s| s == CycleStep::CreditInterest)
            .unwrap();
        let coi_pos = product
            .cycle_steps
            .iter()
            .position(|&s| s == CycleStep::DeductCOI)
            .unwrap();
        assert!(interest_pos < coi_pos);
    }

    #[test]
    fn test_db_option_from_constraint_default() {
        let toml = r#"
[product]
product_id = "UL_OptionB_Default"

[constraints]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "IncreasingB"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();

        // Policy omits db_option → gets IncreasingB from default
        let product = config
            .build(PolicyInputs {
                issue_age: 30,
                face_amount: 250_000.0,
                target_premium: 3000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();
        assert_eq!(product.db_option, DeathBenefitOption::IncreasingB);

        // Policy explicitly requests LevelA → allowed
        let product2 = config
            .build(PolicyInputs {
                issue_age: 30,
                face_amount: 250_000.0,
                target_premium: 3000.0,
                db_option: Some(DeathBenefitOption::LevelA),
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();
        assert_eq!(product2.db_option, DeathBenefitOption::LevelA);
    }

    #[test]
    fn test_all_coi_conventions_from_toml() {
        for (name, expected) in [
            ("SimpleDivide", CoiRateConvention::SimpleDivide),
            ("Compound", CoiRateConvention::Compound),
            ("UnearnedSimple", CoiRateConvention::UnearnedSimple),
            ("UnearnedCompound", CoiRateConvention::UnearnedCompound),
            ("Monthly", CoiRateConvention::Monthly),
        ] {
            let toml = format!(
                r#"
[product]
product_id = "TEST"
coi_rate_convention = "{}"
"#,
                name
            );
            let config = ProductConfigFile::from_toml(&toml).unwrap();
            let product = config
                .build(PolicyInputs {
                    issue_age: 35,
                    face_amount: 100_000.0,
                    target_premium: 1000.0,
                    db_option: None,
                    premium_mode: None,
                    characteristics: HashMap::new(),
                })
                .unwrap();
            assert_eq!(product.coi_rate_convention, expected, "Failed for {}", name);
        }
    }

    #[test]
    fn test_flat_surrender_schedule() {
        let toml = r#"
[product]
product_id = "TEST"

[surrender_schedule]
is_percentage = false
charges = [5000.0, 4000.0, 3000.0, 2000.0, 1000.0]
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();
        let charge = product.surrender_schedule.get_charge(1, 100_000.0);
        assert_eq!(charge, 5000.0);
    }

    #[test]
    fn test_invalid_toml_gives_clear_error() {
        let result = ProductConfigFile::from_toml("not valid toml {{{{");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Failed to parse product TOML"), "Got: {}", err);
    }

    #[test]
    fn test_missing_product_id() {
        let toml = r#"
[product]
# missing product_id
"#;
        let result = ProductConfigFile::from_toml(toml);
        assert!(result.is_err());
    }

    #[test]
    fn test_percent_of_av_charge() {
        let toml = r#"
[product]
product_id = "TEST"

[[charges]]
name = "m_and_e"
amount = 0.000625
frequency = "Monthly"
basis = "PercentOfAV"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();
        assert_eq!(product.charges.len(), 1);
        assert_eq!(product.charges[0].basis, ChargeBasis::PercentOfAV);
    }

    #[test]
    fn test_roundtrip_with_engine() {
        use super::super::{FlexibleAssumptions, FlexibleProductEngine};
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };

        let config = ProductConfigFile::from_toml(SAMPLE_TOML).unwrap();
        let product = config.build(sample_policy()).unwrap();

        // Build minimal mortality for projection
        let mut rates = Vec::new();
        for _issue_age in 20..=85 {
            for policy_year in 1..=50 {
                let base_rate = 0.001 * (1.05_f64).powi(policy_year);
                rates.push(base_rate.min(1.0));
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 50, 0);
        let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        let mortality = MortalityAssumptionSet::new(precomputed);

        let assumptions = FlexibleAssumptions::new(&mortality, 0.04).with_max_months(24);
        let engine = FlexibleProductEngine::new();

        let projection = engine.project_ul(&product, &assumptions, 5000.0).unwrap();
        assert_eq!(projection.num_months(), 24);
        assert_eq!(projection.product_id, "UL_2025_Standard");
    }

    // ── Rate table mapping tests ──────────────────────────────────────

    const TOML_WITH_MAPPINGS: &str = r#"
[product]
product_id = "UL_Mapped"

[[rate_table_mappings]]
role = "coi"
table = "COI_Table_A"
gender = "M"
risk_class = "NS"

[[rate_table_mappings]]
role = "coi"
table = "COI_Table_B"
gender = "M"
risk_class = "SM"

[[rate_table_mappings]]
role = "coi"
table = "COI_Table_C"
gender = "F"
risk_class = "NS"

[[rate_table_mappings]]
role = "coi"
table = "COI_Table_D"
gender = "F"
risk_class = "SM"

[[rate_table_mappings]]
role = "unit_load"
table = "Unit_Load_Standard"
"#;

    #[test]
    fn test_rate_table_mapping_basic() {
        let config = ProductConfigFile::from_toml(TOML_WITH_MAPPINGS).unwrap();

        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("gender".to_string(), "M".to_string()),
                    ("risk_class".to_string(), "NS".to_string()),
                ]),
            })
            .unwrap();

        assert_eq!(
            product.resolved_tables_current.get("coi"),
            Some(&"COI_Table_A".to_string())
        );
        assert_eq!(
            product.resolved_tables_current.get("unit_load"),
            Some(&"Unit_Load_Standard".to_string())
        );
    }

    #[test]
    fn test_rate_table_mapping_second_match() {
        let config = ProductConfigFile::from_toml(TOML_WITH_MAPPINGS).unwrap();

        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("gender".to_string(), "F".to_string()),
                    ("risk_class".to_string(), "SM".to_string()),
                ]),
            })
            .unwrap();

        assert_eq!(
            product.resolved_tables_current.get("coi"),
            Some(&"COI_Table_D".to_string())
        );
    }

    #[test]
    fn test_rate_table_mapping_wildcard() {
        // unit_load has no match_on characteristics — matches any policy
        let config = ProductConfigFile::from_toml(TOML_WITH_MAPPINGS).unwrap();

        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("gender".to_string(), "M".to_string()),
                    ("risk_class".to_string(), "NS".to_string()),
                ]),
            })
            .unwrap();

        assert_eq!(
            product.resolved_tables_current.get("unit_load"),
            Some(&"Unit_Load_Standard".to_string())
        );
    }

    #[test]
    fn test_rate_table_mapping_unresolved_role_errors() {
        let config = ProductConfigFile::from_toml(TOML_WITH_MAPPINGS).unwrap();

        // Policy with characteristics that don't match any COI mapping
        let result = config.build(PolicyInputs {
            issue_age: 35,
            face_amount: 100_000.0,
            target_premium: 1000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::from([
                ("gender".to_string(), "X".to_string()),
                ("risk_class".to_string(), "NS".to_string()),
            ]),
        });

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("coi"),
            "Error should mention unresolved role: {err}"
        );
    }

    #[test]
    fn test_rate_table_mapping_first_match_wins() {
        // When multiple mappings match, the first one wins
        let toml = r#"
[product]
product_id = "TEST"

[[rate_table_mappings]]
role = "coi"
table = "First_Match"
gender = "M"

[[rate_table_mappings]]
role = "coi"
table = "Second_Match"
gender = "M"
risk_class = "NS"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();

        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("gender".to_string(), "M".to_string()),
                    ("risk_class".to_string(), "NS".to_string()),
                ]),
            })
            .unwrap();

        // First mapping matches (gender=M), so it wins even though second also matches
        assert_eq!(
            product.resolved_tables_current.get("coi"),
            Some(&"First_Match".to_string())
        );
    }

    #[test]
    fn test_rate_table_mapping_coi_sets_coi_table_name() {
        let config = ProductConfigFile::from_toml(TOML_WITH_MAPPINGS).unwrap();

        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("gender".to_string(), "F".to_string()),
                    ("risk_class".to_string(), "NS".to_string()),
                ]),
            })
            .unwrap();

        // "coi" role should also populate coi_table_name on the product
        assert_eq!(product.coi_table_name, "COI_Table_C");
    }

    #[test]
    fn test_no_rate_table_mappings() {
        // When no mappings defined, resolved_tables should be empty
        let toml = r#"
[product]
product_id = "TEST"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();

        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        assert!(product.resolved_tables_current.is_empty());
    }

    #[test]
    fn test_corridor_factors_table_in_resolved() {
        let toml = r#"
corridor_factors_table = "CVAT_Corridor_2025"

[product]
product_id = "TEST"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();

        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        assert_eq!(
            product.resolved_tables_current.get("corridor_factors"),
            Some(&"CVAT_Corridor_2025".to_string())
        );
    }

    /// workbook-reserve-validation: `ul_reserve_demo.toml` is a mechanics
    /// clone of `ul_standard.toml` carrying only extra valuation bases (the
    /// vm20 bases need dispatch context only the golden reserve run wires,
    /// so they must not ride the shared product — every declared
    /// method-bearing basis is eagerly resolved/computed by batch
    /// consumers). This pins the clone against drift: every top-level TOML
    /// key except `valuation_bases` must be IDENTICAL, and the demo's
    /// valuation_bases must start with ul_standard's entries verbatim.
    /// `ul_maturity_demo.toml` is `ul_reserve_demo.toml` with `maturity_age = 95`
    /// and nothing else changed — the product whose paths actually reach
    /// maturity inside a testable horizon. Pins both halves: every other
    /// top-level key identical, and the maturity age at the sanctioned floor.
    #[test]
    #[ignore = "requires internal data dir via RIPS_DATA_DIR"]
    fn maturity_demo_product_is_ul_reserve_demo_at_95() {
        let data_dir = std::path::PathBuf::from(
            std::env::var("RIPS_DATA_DIR").expect("set RIPS_DATA_DIR to run internal demo check"),
        );
        let demo_path = data_dir.join("products/ul_reserve_demo.toml");
        let mat_path = data_dir.join("products/ul_maturity_demo.toml");
        let demo_val: toml::Value =
            toml::from_str(&std::fs::read_to_string(&demo_path).unwrap()).unwrap();
        let mat_val: toml::Value =
            toml::from_str(&std::fs::read_to_string(&mat_path).unwrap()).unwrap();
        let demo_table = demo_val.as_table().unwrap();
        let mat_table = mat_val.as_table().unwrap();

        assert_eq!(
            mat_table["maturity_age"].as_integer(),
            Some(95),
            "ul_maturity_demo must mature at 95 — the earliest sanctioned UL maturity age"
        );
        assert!(
            !demo_table.contains_key("maturity_age"),
            "ul_reserve_demo must keep the 121 default (it is the audit golden's product)"
        );
        let keys: std::collections::BTreeSet<&String> =
            demo_table.keys().chain(mat_table.keys()).collect();
        for key in keys {
            if key == "maturity_age" {
                continue;
            }
            assert_eq!(
                product_table_without_id(&demo_val, key),
                product_table_without_id(&mat_val, key),
                "ul_maturity_demo.toml drifted from ul_reserve_demo.toml at top-level key `{key}` — \
                 only maturity_age and product_id may differ"
            );
        }
        // And it builds through the same loader as every other product.
        let cfg = ProductConfigFile::from_file(mat_path).expect("ul_maturity_demo loads");
        assert_eq!(cfg.maturity_age, 95);
    }

    /// A product file's top-level table with `[product].product_id` stripped.
    ///
    /// The two drift guards below assert that the demo products are *mechanics*
    /// clones of their parents. They used to compare the `[product]` table
    /// wholesale, which forced the clones to share a `product_id` too — and
    /// `assumption-bundles` Step 6 made `product_id` the assumption-group key,
    /// so three files sharing one id put two distinct groups under one key and
    /// made `/assumptions/UL_2025_Standard` ambiguous
    /// (spec/assumption-bundles FINDING-2).
    ///
    /// Identity is now the one thing a clone must NOT share. Mechanics parity
    /// is still asserted in full.
    fn product_table_without_id(value: &toml::Value, key: &str) -> Option<toml::Value> {
        let entry = value.as_table()?.get(key)?;
        if key != "product" {
            return Some(entry.clone());
        }
        let mut table = entry.as_table()?.clone();
        table.remove("product_id");
        Some(toml::Value::Table(table))
    }

    #[test]
    #[ignore = "requires internal data dir via RIPS_DATA_DIR"]
    fn reserve_demo_product_is_a_mechanics_clone_of_ul_standard() {
        let data_dir = std::path::PathBuf::from(
            std::env::var("RIPS_DATA_DIR").expect("set RIPS_DATA_DIR to run internal demo check"),
        );
        let std_path = data_dir.join("products/ul_standard.toml");
        let demo_path = data_dir.join("products/ul_reserve_demo.toml");
        let std_val: toml::Value =
            toml::from_str(&std::fs::read_to_string(&std_path).unwrap()).unwrap();
        let demo_val: toml::Value =
            toml::from_str(&std::fs::read_to_string(&demo_path).unwrap()).unwrap();
        let std_table = std_val.as_table().unwrap();
        let demo_table = demo_val.as_table().unwrap();

        let keys: std::collections::BTreeSet<&String> =
            std_table.keys().chain(demo_table.keys()).collect();
        for key in keys {
            if key == "valuation_bases" {
                continue;
            }
            assert_eq!(
                product_table_without_id(&std_val, key),
                product_table_without_id(&demo_val, key),
                "ul_reserve_demo.toml drifted from ul_standard.toml at top-level key `{key}` — \
                 the demo product must be a mechanics clone (only valuation_bases and \
                 product_id may differ)"
            );
        }

        let std_bases = std_table["valuation_bases"].as_array().unwrap();
        let demo_bases = demo_table["valuation_bases"].as_array().unwrap();
        assert!(
            demo_bases.len() > std_bases.len(),
            "demo product should carry EXTRA bases"
        );
        // By name: the demo's statutory reserve is `statutory_model_reg` (the
        // name it had beside the retired `ul_crvm_basic` basis, 2026-09-29),
        // identical to ul_standard's `statutory` but for the name; `tax`
        // derives from it. Every other shared basis stays verbatim.
        let by_name = |bases: &[toml::Value], name: &str| -> Option<toml::value::Table> {
            bases
                .iter()
                .filter_map(|v| v.as_table())
                .find(|t| t.get("name").and_then(|n| n.as_str()) == Some(name))
                .cloned()
        };
        for b in std_bases {
            let std_basis = b.as_table().unwrap().clone();
            let name = std_basis.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let (demo_name, differs) = match name {
                "statutory" => ("statutory_model_reg", "name"),
                "tax" => ("tax", "derived_from"),
                other => (other, ""),
            };
            let demo_basis = by_name(demo_bases, demo_name).unwrap_or_else(|| {
                panic!("ul_reserve_demo lacks `{demo_name}` (ul_standard's `{name}`)")
            });
            for key in std_basis.keys().chain(demo_basis.keys()) {
                if key == differs {
                    continue;
                }
                assert_eq!(
                    std_basis.get(key),
                    demo_basis.get(key),
                    "basis key `{key}` drifted between ul_standard `{name}` and \
                     ul_reserve_demo `{demo_name}`"
                );
            }
        }
        assert_eq!(
            by_name(demo_bases, "tax").and_then(|t| t.get("derived_from").cloned()),
            Some(toml::Value::String("statutory_model_reg".into())),
            "the demo's tax derives from its statutory reserve"
        );
    }

    #[test]
    fn test_load_sample_ul_standard_toml() {
        let path = crate::test_fixtures::products_dir().join("ul_standard.toml");
        let mut config = ProductConfigFile::from_file(&path).unwrap();
        config
            .hydrate_with_library(&workspace_method_library())
            .unwrap();
        assert_eq!(config.product.product_id, "UL_2025_Standard");
        assert_eq!(config.charges.len(), 3);
        assert_eq!(config.rate_table_mappings.len(), 2); // 1 COI (all classes) + 1 unit_load

        // Build with characteristics that match a COI mapping
        // Note: keys must match TOML dimension names (capitalized to match CSV headers)
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 500_000.0,
                target_premium: 5000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("Gender".to_string(), "M".to_string()),
                    ("Risk_Class".to_string(), "NS".to_string()),
                ]),
            })
            .unwrap();

        // COI tables use registry key (file stem) — same for both bases
        assert_eq!(product.coi_table_name, "coi");
        assert_eq!(
            product.resolved_table("coi", ProjectionBasis::Guaranteed),
            Some("coi")
        );
        // Unit load uses registry key
        assert_eq!(
            product.resolved_tables_current.get("unit_load"),
            Some(&"unit_load".to_string())
        );
        // Corridor factors table reference is stored in resolved tables
        assert_eq!(
            product.resolved_tables_current.get("corridor_factors"),
            Some(&"corridor_factors".to_string())
        );
        // Charges carry guaranteed amounts
        let premium_load = product
            .charges
            .iter()
            .find(|c| c.name == "premium_load")
            .unwrap();
        assert_eq!(premium_load.amount, 0.05);
        assert_eq!(premium_load.guaranteed_amount, 0.06);
    }

    /// `spec/ul-driver` REQ-203: every starter and synthetic UL product TOML
    /// builds, so its `cycle_steps` resolves to a named cycle.
    #[test]
    fn every_shipped_product_resolves_to_a_named_cycle() {
        let lib = workspace_method_library();
        let mut built = 0;
        for dir in [
            crate::test_fixtures::starter_data_dir().join("products"),
            crate::test_fixtures::products_dir(),
        ] {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_none_or(|e| e != "toml") {
                    continue;
                }
                let mut config = ProductConfigFile::from_file(&path).unwrap();
                config.hydrate_with_library(&lib).unwrap();
                // Inside the product's own constraints; only the cycle is tested.
                let c = &config.constraints;
                let product = config
                    .build(PolicyInputs {
                        issue_age: 40u32.clamp(c.issue_age[0], c.issue_age[1]),
                        face_amount: 250_000f64.clamp(c.face_amount[0], c.face_amount[1]),
                        target_premium: 3_000.0,
                        db_option: None,
                        premium_mode: None,
                        characteristics: HashMap::from([
                            ("Gender".to_string(), "M".to_string()),
                            ("Risk_Class".to_string(), "NS".to_string()),
                        ]),
                    })
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                crate::cycle::resolve(&product).unwrap();
                built += 1;
            }
        }
        assert!(built >= 7, "only {built} products found");
    }

    #[test]
    fn test_load_sample_vul_custom_toml() {
        let path = crate::test_fixtures::products_dir().join("vul_custom.toml");
        let mut config = ProductConfigFile::from_file(&path).unwrap();
        // VUL now declares valuation_bases referencing named methods, so
        // build() must run after hydrate_with_library.
        config
            .hydrate_with_library(&workspace_method_library())
            .unwrap();
        assert_eq!(config.product.product_id, "VUL_2025_Growth");
        assert_eq!(config.charges.len(), 4);
        assert_eq!(config.rate_table_mappings.len(), 1); // 1 COI mapping covers all classes
        assert!(config.cycle_steps.is_some());

        let product = config
            .build(PolicyInputs {
                issue_age: 40,
                face_amount: 500_000.0,
                target_premium: 10000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("Gender".to_string(), "F".to_string()),
                    ("Risk_Class".to_string(), "SM".to_string()),
                ]),
            })
            .unwrap();

        assert_eq!(product.coi_table_name, "coi");
        assert_eq!(product.db_option, DeathBenefitOption::IncreasingB);
        assert_eq!(product.premium_mode, 1);

        // VA-2: the separate-account investment-option menu loads, and net
        // returns fold in the per-option expense multiplicatively
        // (`(1+gross)/(1+expense)−1`, period-consistent with the inner loop).
        use crate::AssetClass;
        use crate::product::vul_net_rate;
        assert_eq!(product.separate_account_options.len(), 3);
        let net = product.net_returns_by_class();
        assert!((net[&AssetClass::Equity] - vul_net_rate(0.08, 0.0125)).abs() < 1e-12);
        assert!((net[&AssetClass::FixedIncome] - vul_net_rate(0.04, 0.0075)).abs() < 1e-12);
        assert!((net[&AssetClass::MoneyMarket] - vul_net_rate(0.02, 0.0050)).abs() < 1e-12);

        // VR-4: the default proxy loads; the Equity option overrides it.
        assert_eq!(
            product.vul_default_proxy,
            Some(crate::product::VulProxy {
                tenor_months: 120,
                spread: 0.025
            })
        );
        assert_eq!(
            product.proxy_for_class(AssetClass::Equity),
            Some(crate::product::VulProxy {
                tenor_months: 120,
                spread: 0.045
            })
        );
        // FixedIncome has no per-option proxy ⇒ falls back to the default.
        assert_eq!(
            product.proxy_for_class(AssetClass::FixedIncome),
            product.vul_default_proxy
        );
    }

    #[test]
    fn vul_product_without_default_proxy_errors() {
        // VR-4: a VUL product (investment options) MUST declare a [separate_account]
        // default proxy.
        let path = crate::test_fixtures::products_dir().join("vul_custom.toml");
        let mut config = ProductConfigFile::from_file(&path).unwrap();
        config
            .hydrate_with_library(&workspace_method_library())
            .unwrap();
        config.separate_account = None; // drop the required default proxy
        let result = config.build(PolicyInputs {
            issue_age: 40,
            face_amount: 500_000.0,
            target_premium: 10000.0,
            db_option: None,
            premium_mode: None,
            characteristics: HashMap::from([
                ("Gender".to_string(), "F".to_string()),
                ("Risk_Class".to_string(), "SM".to_string()),
            ]),
        });
        let err = result.expect_err("VUL without default proxy must error");
        assert!(
            format!("{err}").contains("default proxy"),
            "error should name the missing default proxy: {err}"
        );
    }

    #[test]
    fn test_vul_custom_valuation_bases_resolve_against_library() {
        let path = crate::test_fixtures::products_dir().join("vul_custom.toml");
        let mut config = ProductConfigFile::from_file(&path).unwrap();
        // Four computed reserves: statutory, tax (derived), best_estimate,
        // guaranteed_gpv. Step 3 of the assumption-bundle rollout adds
        // two binding-only entries (vm20_dr, alt_min_1980_cso) for forward
        // compatibility; those don't compute their own reserve.
        let computed_count = config
            .valuation_bases
            .iter()
            .filter(|b| !b.is_binding_only())
            .count();
        assert_eq!(
            computed_count, 4,
            "VUL custom should declare 4 computed valuation bases \
             (statutory, tax, best_estimate, guaranteed_gpv); binding-only \
             entries don't count"
        );

        let names: Vec<&str> = config
            .valuation_bases
            .iter()
            .map(|b| b.name.as_str())
            .collect();
        assert!(names.contains(&"statutory"));
        assert!(names.contains(&"tax"));
        assert!(names.contains(&"best_estimate"));
        assert!(names.contains(&"guaranteed_gpv"));

        // Statutory must point at vul_carvm_no_deficiency, the
        // VUL-specific library entry. The assumption_set now resolves
        // to the per-basis bundle id introduced by Step 3.
        let statutory = config
            .valuation_bases
            .iter()
            .find(|b| b.name == "statutory")
            .unwrap();
        assert_eq!(statutory.method.as_deref(), Some("vul_carvm_no_deficiency"));
        assert_eq!(
            statutory.assumption_set.as_deref(),
            Some("vul_custom_statutory_2025Q1")
        );

        // Tax derives from statutory and carries the multiplier.
        let tax = config
            .valuation_bases
            .iter()
            .find(|b| b.name == "tax")
            .unwrap();
        assert_eq!(tax.derived_from.as_deref(), Some("statutory"));
        assert!(tax.tax_multiplier.is_some());

        // Hydrating with the workspace library must resolve every named
        // method on every basis (no missing recipe references).
        config
            .hydrate_with_library(&workspace_method_library())
            .expect(
                "VUL valuation bases should hydrate cleanly against the workspace method library",
            );

        // Assumption registry must surface a `vul_custom` group with
        // entries for the bases the product TOML references.
        let registry = crate::test_fixtures::assumption_registry();
        // Pick an issue date inside the vul_custom bundle's effective range.
        let issue_date = chrono::NaiveDate::from_ymd_opt(2025, 6, 1).unwrap();
        // Bases referenced by the product TOML (statutory, best_estimate,
        // guaranteed_gpv). `tax` is derived and doesn't need its own
        // entry; alt_min_1980_cso is for future overlay variants.
        //
        // Post-Step-6, `resolve_basis` keys on the per-basis **bundle id**
        // (the `assumption_set`), not the old group name — so resolve each
        // basis through its product-side `[[valuation_bases]].assumption_set`
        // binding (e.g. `vul_custom_statutory_2025Q1`).
        for basis_name in ["statutory", "best_estimate", "guaranteed_gpv"] {
            let bundle_id = config
                .valuation_bases
                .iter()
                .find(|b| b.name == basis_name)
                .and_then(|b| b.assumption_set.as_deref())
                .unwrap_or_else(|| {
                    panic!("vul_custom basis '{basis_name}' must bind an assumption_set")
                });
            assert!(
                registry.resolve_bundle(bundle_id, issue_date).is_some(),
                "vul_custom bundle '{bundle_id}' (basis '{basis_name}') should resolve"
            );
        }
    }

    // ── Current vs Guaranteed tests ───────────────────────────────────

    #[test]
    fn test_guaranteed_amount_defaults_to_current() {
        let toml = r#"
[product]
product_id = "TEST"

[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        // guaranteed_amount should equal current amount when not specified
        assert_eq!(product.charges[0].amount, 120.0);
        assert_eq!(product.charges[0].guaranteed_amount, 120.0);
    }

    #[test]
    fn test_guaranteed_amount_override() {
        let toml = r#"
[product]
product_id = "TEST"

[[charges]]
name = "unit_load"
amount = 0.25
guaranteed_amount = 0.40
frequency = "Monthly"
basis = "PerThousand"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        assert_eq!(product.charges[0].amount, 0.25);
        assert_eq!(product.charges[0].guaranteed_amount, 0.40);

        // Current basis: 0.25 * 100 = 25.0
        let current =
            product.charges[0].calculate(1, 1, 0.0, 100_000.0, 0.0, ProjectionBasis::Current);
        assert!((current - 25.0).abs() < 0.01);

        // Guaranteed basis: 0.40 * 100 = 40.0
        let guaranteed =
            product.charges[0].calculate(1, 1, 0.0, 100_000.0, 0.0, ProjectionBasis::Guaranteed);
        assert!((guaranteed - 40.0).abs() < 0.01);
    }

    #[test]
    fn test_guaranteed_schedule_override() {
        let toml = r#"
[product]
product_id = "TEST"

[[charges]]
name = "unit_load"
amount = 0.25
guaranteed_amount = 0.40
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.35, 0.30, 0.25]
guaranteed_schedule = [0.60, 0.55, 0.50, 0.45, 0.40]
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        // Year 1: current schedule = 0.35, guaranteed schedule = 0.60
        let current_y1 =
            product.charges[0].calculate(1, 1, 0.0, 100_000.0, 0.0, ProjectionBasis::Current);
        assert!((current_y1 - 35.0).abs() < 0.01); // 0.35 * 100

        let gtd_y1 =
            product.charges[0].calculate(1, 1, 0.0, 100_000.0, 0.0, ProjectionBasis::Guaranteed);
        assert!((gtd_y1 - 60.0).abs() < 0.01); // 0.60 * 100

        // Year 5: current schedule exhausted → falls back to amount (0.25)
        // guaranteed schedule has entry (0.40)
        let current_y5 =
            product.charges[0].calculate(49, 5, 0.0, 100_000.0, 0.0, ProjectionBasis::Current);
        assert!((current_y5 - 25.0).abs() < 0.01); // 0.25 * 100

        let gtd_y5 =
            product.charges[0].calculate(49, 5, 0.0, 100_000.0, 0.0, ProjectionBasis::Guaranteed);
        assert!((gtd_y5 - 40.0).abs() < 0.01); // 0.40 * 100
    }

    #[test]
    fn test_guaranteed_schedule_falls_back_to_current_schedule() {
        // When guaranteed_schedule is omitted but schedule is present,
        // guaranteed basis uses the current schedule with guaranteed_amount
        // as the fallback for years beyond the schedule.
        let toml = r#"
[product]
product_id = "TEST"

[[charges]]
name = "unit_load"
amount = 0.25
guaranteed_amount = 0.40
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.35, 0.30, 0.25]
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap();

        // Year 1: both use schedule[0] = 0.35
        let gtd_y1 =
            product.charges[0].calculate(1, 1, 0.0, 100_000.0, 0.0, ProjectionBasis::Guaranteed);
        assert!((gtd_y1 - 35.0).abs() < 0.01);

        // Year 5: schedule exhausted → guaranteed uses guaranteed_amount (0.40)
        let gtd_y5 =
            product.charges[0].calculate(49, 5, 0.0, 100_000.0, 0.0, ProjectionBasis::Guaranteed);
        assert!((gtd_y5 - 40.0).abs() < 0.01); // 0.40 * 100 (not 0.25)
    }

    #[test]
    fn test_rate_table_mapping_basis_split() {
        let toml = r#"
[product]
product_id = "TEST"

[[rate_table_mappings]]
role = "coi"
basis = "Current"
table = "COI_Current_M_NS"
gender = "M"
risk_class = "NS"

[[rate_table_mappings]]
role = "coi"
basis = "Guaranteed"
table = "COI_Guaranteed_M_NS"
gender = "M"
risk_class = "NS"

[[rate_table_mappings]]
role = "unit_load"
table = "Unit_Load_Standard"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("gender".to_string(), "M".to_string()),
                    ("risk_class".to_string(), "NS".to_string()),
                ]),
            })
            .unwrap();

        // COI has separate current/guaranteed tables
        assert_eq!(
            product.resolved_tables_current.get("coi"),
            Some(&"COI_Current_M_NS".to_string())
        );
        assert_eq!(
            product.resolved_tables_guaranteed.get("coi"),
            Some(&"COI_Guaranteed_M_NS".to_string())
        );

        // unit_load is "Both" (default) → same in both maps
        assert_eq!(
            product.resolved_tables_current.get("unit_load"),
            Some(&"Unit_Load_Standard".to_string())
        );
        assert_eq!(
            product.resolved_tables_guaranteed.get("unit_load"),
            Some(&"Unit_Load_Standard".to_string())
        );

        // resolved_table() helper works with ProjectionBasis
        assert_eq!(
            product.resolved_table("coi", ProjectionBasis::Current),
            Some("COI_Current_M_NS")
        );
        assert_eq!(
            product.resolved_table("coi", ProjectionBasis::Guaranteed),
            Some("COI_Guaranteed_M_NS")
        );
    }

    #[test]
    fn test_guaranteed_fallback_to_current_table() {
        // When only a "Both" or "Current" mapping exists for a role,
        // guaranteed falls back to the current table.
        let toml = r#"
[product]
product_id = "TEST"

[[rate_table_mappings]]
role = "coi"
table = "COI_Same_For_Both"
gender = "M"
risk_class = "NS"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let product = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("gender".to_string(), "M".to_string()),
                    ("risk_class".to_string(), "NS".to_string()),
                ]),
            })
            .unwrap();

        assert_eq!(
            product.resolved_table("coi", ProjectionBasis::Current),
            Some("COI_Same_For_Both")
        );
        assert_eq!(
            product.resolved_table("coi", ProjectionBasis::Guaranteed),
            Some("COI_Same_For_Both")
        );
    }

    // ── Registry integration tests ────────────────────────────────────

    #[test]
    fn test_build_with_registry_corridor_factors() {
        let path = crate::test_fixtures::products_dir().join("ul_standard.toml");
        let registry = crate::test_fixtures::rate_table_registry();
        let mut config = ProductConfigFile::from_file(&path).unwrap();
        config
            .hydrate_with_library(&workspace_method_library())
            .unwrap();

        // Verify that the config has corridor_factors_table set
        assert_eq!(
            config.corridor_factors_table.as_deref(),
            Some("corridor_factors")
        );

        let product = config
            .build_with_registry(
                PolicyInputs {
                    issue_age: 35,
                    face_amount: 500_000.0,
                    target_premium: 5000.0,
                    db_option: None,
                    premium_mode: None,
                    characteristics: HashMap::from([
                        ("Gender".to_string(), "M".to_string()),
                        ("Risk_Class".to_string(), "NS".to_string()),
                    ]),
                },
                &registry,
            )
            .unwrap();

        // Corridor factors should be loaded from CSV, not the default 2.5
        // The CSV has factors by attained age; at young ages they should be > 1
        assert!(
            product.corridor_factors.len() > 100,
            "Should have corridor factors for many ages"
        );
        // Check a specific age — corridor factors are typically > 1.0
        let factor_at_45 = product.corridor_factors[45];
        assert!(
            factor_at_45 > 1.0 && factor_at_45 < 10.0,
            "Corridor factor at age 45 = {} — expected between 1.0 and 10.0",
            factor_at_45
        );
        // Factor at age 0 should be very high or 0 depending on the CSV
        // (DEFRA corridor factors typically start from age 0 or age 40)
    }

    #[test]
    fn test_build_with_registry_preserves_characteristics() {
        let path = crate::test_fixtures::products_dir().join("ul_standard.toml");
        let registry = crate::test_fixtures::rate_table_registry();
        let mut config = ProductConfigFile::from_file(&path).unwrap();
        config
            .hydrate_with_library(&workspace_method_library())
            .unwrap();

        let product = config
            .build_with_registry(
                PolicyInputs {
                    issue_age: 35,
                    face_amount: 500_000.0,
                    target_premium: 5000.0,
                    db_option: None,
                    premium_mode: None,
                    characteristics: HashMap::from([
                        ("Gender".to_string(), "M".to_string()),
                        ("Risk_Class".to_string(), "NS".to_string()),
                    ]),
                },
                &registry,
            )
            .unwrap();

        assert_eq!(
            product.characteristics.get("Gender"),
            Some(&"M".to_string())
        );
        assert_eq!(
            product.characteristics.get("Risk_Class"),
            Some(&"NS".to_string())
        );
    }

    #[test]
    fn test_build_with_registry_no_corridor_table() {
        use actuarial_math::common::RateTableRegistry;

        // A config without corridor_factors_table should use inline defaults
        let toml = r#"
[product]
product_id = "TEST"

[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let registry = RateTableRegistry::new();

        let product = config
            .build_with_registry(
                PolicyInputs {
                    issue_age: 35,
                    face_amount: 100_000.0,
                    target_premium: 1000.0,
                    db_option: None,
                    premium_mode: None,
                    characteristics: HashMap::new(),
                },
                &registry,
            )
            .unwrap();

        // Should get default corridor factors (all 2.5)
        assert_eq!(product.corridor_factors.len(), 122);
        assert!((product.corridor_factors[45] - 2.5).abs() < 1e-10);
    }

    #[test]
    fn test_resolve_with_characteristics_coi() {
        let registry = crate::test_fixtures::rate_table_registry();

        // Resolve COI table for M/NS
        let characteristics = HashMap::from([
            ("Gender".to_string(), "M".to_string()),
            ("Risk_Class".to_string(), "NS".to_string()),
        ]);
        let table = registry
            .resolve_with_characteristics("coi", &characteristics)
            .unwrap();

        // Should be a 2D table (Issue_Age × Policy_Year)
        assert_eq!(table.dimensions().len(), 2);
        let rate = table.get(&[35, 1]).unwrap();
        assert!(rate > 0.0, "COI rate should be positive");
    }

    #[test]
    fn test_resolve_with_characteristics_missing_dimension() {
        let registry = crate::test_fixtures::rate_table_registry();

        // Missing Risk_Class — should error with helpful message
        let characteristics = HashMap::from([("Gender".to_string(), "M".to_string())]);
        let err = registry
            .resolve_with_characteristics("coi", &characteristics)
            .unwrap_err();
        let msg = format!("{}", err);
        assert!(
            msg.contains("Risk_Class"),
            "Error should mention missing dimension: {}",
            msg
        );
    }

    #[test]
    fn test_end_to_end_product_to_registry_coi_lookup() {
        let path = crate::test_fixtures::products_dir().join("ul_standard.toml");
        let registry = crate::test_fixtures::rate_table_registry();
        let mut config = ProductConfigFile::from_file(&path).unwrap();
        config
            .hydrate_with_library(&workspace_method_library())
            .unwrap();

        let product = config
            .build_with_registry(
                PolicyInputs {
                    issue_age: 35,
                    face_amount: 500_000.0,
                    target_premium: 5000.0,
                    db_option: None,
                    premium_mode: None,
                    characteristics: HashMap::from([
                        ("Gender".to_string(), "M".to_string()),
                        ("Risk_Class".to_string(), "NS".to_string()),
                    ]),
                },
                &registry,
            )
            .unwrap();

        // Get the COI table name from the product
        let coi_name = product
            .resolved_table("coi", ProjectionBasis::Current)
            .unwrap();
        assert_eq!(coi_name, "coi");

        // Resolve the actual table using the product's stored characteristics
        // (these match the CSV categorical column headers)
        let table = registry
            .resolve_with_characteristics(coi_name, &product.characteristics)
            .unwrap();

        // Look up a COI rate
        let rate = table.get(&[35, 1]).unwrap();
        assert!(
            rate > 0.0 && rate < 1.0,
            "COI rate = {} — expected 0..1",
            rate
        );
    }

    // ── Valuation basis tests ────────────────────────────────────

    // **Phase 9.10** — Product TOML uses library method references
    // (the only supported shape post-9.10; inline legacy fields on
    // [[valuation_bases]] are no longer accepted by the parser since
    // those fields were removed from ValuationBasisConfig).
    const VALUATION_TOML: &str = r#"
[product]
product_id = "UL_2025_Standard"
guaranteed_interest_rate = 0.04

[[valuation_bases]]
name = "statutory"
method = "stat_method"

[[valuation_bases]]
name = "tax"
tax_multiplier = 0.925
derived_from = "statutory"

[[valuation_bases]]
name = "best_estimate"
method = "best_est_method"

[[valuation_bases]]
name = "guaranteed_gpv"
method = "nlg_method"
"#;

    /// Hydrate a VALUATION_TOML config against the inline test library
    /// so the recipe-derived accessors have a populated recipe.
    fn parse_and_hydrate_valuation_toml() -> ProductConfigFile {
        let mut config = ProductConfigFile::from_toml(VALUATION_TOML).unwrap();
        config.hydrate_with_library(&library_for_tests()).unwrap();
        config
    }

    #[test]
    fn test_parse_valuation_bases() {
        let config = parse_and_hydrate_valuation_toml();
        assert_eq!(config.valuation_bases.len(), 4);

        let stat = &config.valuation_bases[0];
        assert_eq!(stat.name, "statutory");
        assert_eq!(
            stat.reserve_formula_resolved(),
            Some(ReserveFormula::PvBenefitsMinusPvPremiums)
        );
        assert_eq!(stat.premium_treatment_resolved(), PremiumTreatment::PaidUp);
        assert!(stat.floor_at_zero_resolved());
        assert!(!stat.is_derived());

        let tax = &config.valuation_bases[1];
        assert!(tax.is_derived());
        assert_eq!(tax.tax_multiplier, Some(0.925));
        assert_eq!(tax.derived_from.as_deref(), Some("statutory"));

        let be = &config.valuation_bases[2];
        assert!(!be.floor_at_zero_resolved());
        assert_eq!(be.premium_treatment_resolved(), PremiumTreatment::Continue);

        let nlg = &config.valuation_bases[3];
        assert_eq!(
            nlg.reserve_formula_resolved(),
            Some(ReserveFormula::PvBenefitsMinusPvPremiumsMinusAv)
        );
    }

    #[test]
    fn test_inner_loop_bases_excludes_derived() {
        let config = parse_and_hydrate_valuation_toml();

        let inner_names: Vec<&str> = config.inner_loop_bases().map(|b| b.name.as_str()).collect();
        assert_eq!(
            inner_names,
            vec!["statutory", "best_estimate", "guaranteed_gpv"]
        );

        let derived_names: Vec<&str> = config.derived_bases().map(|b| b.name.as_str()).collect();
        assert_eq!(derived_names, vec!["tax"]);
    }

    #[test]
    fn test_apply_derived_reserves() {
        let config = parse_and_hydrate_valuation_toml();

        let mut reserves = HashMap::new();
        reserves.insert("statutory".to_string(), 10_000.0);
        reserves.insert("best_estimate".to_string(), -5_000.0);

        config.apply_derived_reserves(&mut reserves);

        assert_eq!(reserves.get("tax"), Some(&9_250.0));
        assert_eq!(reserves.len(), 3); // statutory, best_estimate, tax

        // IRC §807(d) CSV floor wins when NSV lies between mult * stat and stat.
        config.apply_derived_reserves_with_csv(&mut reserves, Some(9_600.0));
        assert_eq!(reserves.get("tax"), Some(&9_600.0));

        // Statutory cap binds when NSV exceeds statutory reserve.
        config.apply_derived_reserves_with_csv(&mut reserves, Some(10_500.0));
        assert_eq!(reserves.get("tax"), Some(&10_000.0));
    }

    #[test]
    fn test_reserve_formula_evaluate() {
        let acc = InnerLoopAccumulator {
            pv_benefits: 50_000.0,
            pv_premiums: 30_000.0,
            pv_charges: 20_000.0,
            pv_expenses: 4_000.0,
            final_account_value: 15_000.0,
            final_surrender_value: 14_000.0,
            months_projected: 120,
        };
        let (inc, exc) = (CompanyExpense::Include, CompanyExpense::Exclude);

        assert_eq!(
            ReserveFormula::PvBenefitsMinusPvPremiums.evaluate(&acc, inc),
            24_000.0 // 50k + 4k - 30k
        );
        assert_eq!(
            ReserveFormula::PvBenefitsMinusPvPremiums.evaluate(&acc, exc),
            20_000.0
        );
        assert_eq!(
            ReserveFormula::PvBenefitsMinusPvPremiumsMinusAv.evaluate(&acc, inc),
            9_000.0 // 50k + 4k - 30k - 15k
        );
        assert_eq!(
            ReserveFormula::PvBenefitsMinusPvPremiumsMinusAv.evaluate(&acc, exc),
            5_000.0
        );
        // Charges against premiums carries no company expense either way.
        for ce in [inc, exc] {
            assert_eq!(
                ReserveFormula::PvChargesMinusPvPremiums.evaluate(&acc, ce),
                -10_000.0 // 20k - 30k
            );
        }
    }

    /// #231 (actuary, 2026-11-02): a basis that says nothing includes its
    /// bundle's company expense.
    #[test]
    fn company_expense_defaults_to_include() {
        let config = parse_and_hydrate_valuation_toml();
        for basis in &config.valuation_bases {
            assert_eq!(
                basis.company_expense(),
                CompanyExpense::Include,
                "{}",
                basis.name
            );
        }
        let toml = VALUATION_TOML.replacen(
            "method = \"best_est_method\"",
            "method = \"best_est_method\"\ncompany_expense = \"exclude\"",
            1,
        );
        let config = ProductConfigFile::from_toml(&toml).unwrap();
        let be = config
            .valuation_bases
            .iter()
            .find(|b| b.name == "best_estimate")
            .unwrap();
        assert_eq!(be.company_expense(), CompanyExpense::Exclude);
    }

    /// A derived (tax) or binding-only basis computes no reserve of its own,
    /// so a `company_expense` on it would say nothing; it is refused.
    #[test]
    fn company_expense_is_refused_on_a_basis_that_computes_no_reserve() {
        for extra in [
            "name = \"tax2\"\ntax_multiplier = 0.9\nderived_from = \"statutory\"\ncompany_expense = \"exclude\"",
            "name = \"alt_min\"\nassumption_set = \"alt_min_1980_cso\"\ncompany_expense = \"include\"",
        ] {
            let toml = format!("{VALUATION_TOML}\n[[valuation_bases]]\n{extra}\n");
            let err = ProductConfigFile::from_toml(&toml).unwrap_err().to_string();
            assert!(err.contains("company_expense"), "{err}");
        }
    }

    #[test]
    fn test_duplicate_basis_name_rejected() {
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "statutory"
method = "stat_method"

[[valuation_bases]]
name = "statutory"
method = "best_est_method"
"#;
        let err = ProductConfigFile::from_toml(toml).unwrap_err();
        assert!(
            err.to_string().contains("Duplicate"),
            "Expected duplicate error, got: {}",
            err
        );
    }

    #[test]
    fn test_derived_from_nonexistent_rejected() {
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "tax"
tax_multiplier = 0.925
derived_from = "statutory"
"#;
        let err = ProductConfigFile::from_toml(toml).unwrap_err();
        assert!(
            err.to_string().contains("does not exist"),
            "Expected missing source error, got: {}",
            err
        );
    }

    #[test]
    fn test_derived_from_derived_rejected() {
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "statutory"
method = "stat_method"

[[valuation_bases]]
name = "tax"
tax_multiplier = 0.925
derived_from = "statutory"

[[valuation_bases]]
name = "tax_alt"
tax_multiplier = 0.85
derived_from = "tax"
"#;
        let err = ProductConfigFile::from_toml(toml).unwrap_err();
        assert!(
            err.to_string().contains("itself derived"),
            "Expected chain error, got: {}",
            err
        );
    }

    #[test]
    fn test_no_valuation_bases_is_valid() {
        let toml = r#"
[product]
product_id = "simple"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        assert!(config.valuation_bases.is_empty());
    }

    #[test]
    fn test_substandard_tapering_from_toml() {
        let toml = r#"
[product]
product_id = "UL_with_tapering"

[substandard_tapering]
pivot_age = 80
decay_ratio = 0.90
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let tapering = config.substandard_tapering.unwrap();
        assert_eq!(tapering.pivot_age, 80);
        assert!((tapering.decay_ratio - 0.90).abs() < 1e-10);

        // Convert to runtime type
        let rt = tapering.to_tapering();
        // At age 85: 1 + (1.25 * 0.90^5)
        let m = rt.effective_multiple(2.25, 85);
        assert!((m - 1.738).abs() < 0.01);
    }

    #[test]
    fn test_substandard_tapering_optional() {
        let toml = r#"
[product]
product_id = "UL_no_tapering"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        assert!(config.substandard_tapering.is_none());
    }

    // ── Three-file shape: method library hydration ────────────────────
    //
    // These tests cover the product-TOML side of the three-file split —
    // product references a named method + assumption_set, library hydrates
    // the inline methodology fields, and a parity check confirms that the
    // hydrated basis is byte-for-byte equivalent to an inline-authored one.

    // **Phase 9.10** — recipe-only library entries. The pre-9.10 TOML
    // shape used inline legacy fields (reserve_formula / premium_treatment
    // / projection_basis / floor_at_zero) on each [[methods]] entry; the
    // recipe-only shape moves all four into the [methods.recipe] block.
    const LIBRARY_TOML: &str = r#"
[[methods]]
name = "stat_method"
[methods.recipe]
reserve_formula = "pv_benefits_minus_pv_premiums"
projection_basis = "guaranteed"
[methods.recipe.valuation_premium]
kind = "paid_up"
[methods.recipe.floors]
stack = [{ kind = "zero" }]

[[methods]]
name = "best_est_method"
[methods.recipe]
reserve_formula = "pv_benefits_minus_pv_premiums"
projection_basis = "current"
[methods.recipe.valuation_premium]
kind = "continue"

[[methods]]
name = "nlg_method"
[methods.recipe]
reserve_formula = "pv_benefits_minus_pv_premiums_minus_av"
projection_basis = "guaranteed"
[methods.recipe.valuation_premium]
kind = "continue"
[methods.recipe.floors]
stack = [{ kind = "zero" }]
"#;

    fn library_for_tests() -> crate::valuation_method::ValuationMethodLibrary {
        crate::valuation_method::ValuationMethodLibrary::from_toml(LIBRARY_TOML).unwrap()
    }

    #[test]
    fn hydrate_fills_methodology_fields_from_library() {
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "statutory"
method = "stat_method"
assumption_set = "acme_2026"
"#;
        let mut config = ProductConfigFile::from_toml(toml).unwrap();
        config.hydrate_with_library(&library_for_tests()).unwrap();

        let basis = &config.valuation_bases[0];
        // Phase 9.9 — read from the recipe-derived accessors. Pre-9.9
        // this test verified the legacy mirror fields were copied
        // verbatim from the library entry; post-9.9 the accessors are
        // the canonical read path and the legacy mirrors stay at
        // default (engine ignores them).
        assert_eq!(
            basis.reserve_formula_resolved(),
            Some(ReserveFormula::PvBenefitsMinusPvPremiums)
        );
        assert_eq!(basis.premium_treatment_resolved(), PremiumTreatment::PaidUp);
        assert_eq!(
            basis.projection_basis_resolved(),
            InnerLoopBasis::Guaranteed
        );
        assert!(basis.floor_at_zero_resolved());
        assert!(basis.hydrated);
        assert_eq!(basis.assumption_set.as_deref(), Some("acme_2026"));
    }

    #[test]
    fn hydrate_errors_on_unknown_method() {
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "statutory"
method = "nonexistent_method"
"#;
        let mut config = ProductConfigFile::from_toml(toml).unwrap();
        let err = config
            .hydrate_with_library(&library_for_tests())
            .unwrap_err();
        assert!(err.to_string().contains("nonexistent_method"));
    }

    /// **Phase 9.10** — Inline legacy fields on `[[valuation_bases]]`
    /// were removed from the struct. Authoring `reserve_formula = ...`
    /// inline now produces an unknown-field parse error rather than a
    /// "method-XOR-inline" semantic error. The test pins that the
    /// parser surfaces the extraneous field clearly.
    #[test]
    fn parse_rejects_inline_legacy_fields() {
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "statutory"
method = "stat_method"
reserve_formula = "pv_benefits_minus_pv_premiums"
"#;
        let err = ProductConfigFile::from_toml(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("reserve_formula") || msg.contains("unknown field"),
            "expected unknown-field error for inline reserve_formula; got: {msg}"
        );
    }

    #[test]
    fn parse_rejects_non_derived_basis_without_method() {
        // **Phase 9.10** — A non-derived basis must reference a
        // library `method`. The validation fires at parse time
        // (validate_valuation_bases is called from from_toml).
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "statutory"
"#;
        let err = ProductConfigFile::from_toml(toml).unwrap_err();
        assert!(
            err.to_string().contains("library `method` reference"),
            "expected method-required error; got: {}",
            err
        );
    }

    #[test]
    fn build_errors_when_method_not_hydrated() {
        let toml = r#"
[product]
product_id = "test"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04

[[valuation_bases]]
name = "statutory"
method = "stat_method"
"#;
        let config = ProductConfigFile::from_toml(toml).unwrap();
        let err = config
            .build(PolicyInputs {
                issue_age: 35,
                face_amount: 100_000.0,
                target_premium: 1_000.0,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::new(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("hydrate_with_library"));
    }

    #[test]
    fn hydrate_is_idempotent() {
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "statutory"
method = "stat_method"
"#;
        let mut config = ProductConfigFile::from_toml(toml).unwrap();
        config.hydrate_with_library(&library_for_tests()).unwrap();
        let before = config.valuation_bases[0].reserve_formula_resolved();
        config.hydrate_with_library(&library_for_tests()).unwrap();
        assert_eq!(before, config.valuation_bases[0].reserve_formula_resolved());
    }

    // **Phase 9.10** — `hydrated_basis_matches_inline_equivalent` was
    // removed. It pinned that inline authoring (legacy fields directly
    // on `[[valuation_bases]]`) produced the same recipe view as library
    // authoring (`method = "..."`). Phase 9.10 removed inline authoring;
    // library references are the only supported shape, so the
    // comparison no longer has two authoring paths to compare.

    #[test]
    fn derived_bases_ignore_method_library() {
        // Tax-derived basis has neither method nor reserve_formula — just the
        // multiplier. Hydration should skip it cleanly even with an empty lib.
        let toml = r#"
[product]
product_id = "test"

[[valuation_bases]]
name = "statutory"
method = "stat_method"

[[valuation_bases]]
name = "tax"
tax_multiplier = 0.925
derived_from = "statutory"
"#;
        let mut config = ProductConfigFile::from_toml(toml).unwrap();
        config.hydrate_with_library(&library_for_tests()).unwrap();

        let tax = &config.valuation_bases[1];
        assert!(tax.is_derived());
        assert_eq!(tax.reserve_formula_resolved(), None);
        assert!(!tax.hydrated);
    }

    // ── Phase 0 recipe-boundary golden tests ────────────────────────────────
    //
    // These tests pin the legacy ↔ recipe bridge: every method in the real
    // workspace library must produce a Phase 0 identity recipe whose legacy
    // projection matches the hydrated basis fields exactly. This is the
    // lemma that lets future phases (Alpha/Beta solver, r-ratio, deficiency,
    // CSV/tabular floors, DPA) extend slots without disturbing the existing
    // paid-up / continue / NLG reserve calculations.

    /// Phase 9.8 — confirms the three recipe-only library entries
    /// preserve their distinctive reserve_formula and projection_basis.
    #[test]
    fn phase98_recipe_only_library_entries_carry_correct_reserve_formula() {
        let lib = workspace_method_library();
        if lib.is_empty() {
            return;
        }

        // stat_pv_paid_up_guaranteed_floored — paid-up + guaranteed +
        // PvBenefitsMinusPvPremiums.
        let stat = lib
            .get("stat_pv_paid_up_guaranteed_floored")
            .expect("library entry must exist");
        let stat_recipe = stat.as_recipe();
        assert_eq!(
            stat_recipe.reserve_formula,
            ReserveFormula::PvBenefitsMinusPvPremiums
        );
        assert_eq!(stat_recipe.projection_basis, InnerLoopBasis::Guaranteed);

        // best_estimate_pv_continue_current — continue + Current.
        let be = lib.get("best_estimate_pv_continue_current").unwrap();
        let be_recipe = be.as_recipe();
        assert_eq!(
            be_recipe.reserve_formula,
            ReserveFormula::PvBenefitsMinusPvPremiums
        );
        assert_eq!(
            be_recipe.projection_basis,
            InnerLoopBasis::Current,
            "best_estimate_pv_continue_current must use Current projection basis"
        );

        // gpv_guaranteed_continue_premiums_floored — guaranteed basis,
        // plain PV(benefits) − PV(premiums) (the account-value subtraction
        // was dropped 2026-09-15 along with the `nlg_` name).
        let gpv = lib.get("gpv_guaranteed_continue_premiums_floored").unwrap();
        let gpv_recipe = gpv.as_recipe();
        assert_eq!(
            gpv_recipe.reserve_formula,
            ReserveFormula::PvBenefitsMinusPvPremiums,
            "guaranteed GPV entry must not subtract the account value"
        );
        assert_eq!(gpv_recipe.projection_basis, InnerLoopBasis::Guaranteed);
    }

    #[test]
    fn hydrated_basis_recipe_matches_library_entry() {
        // After hydration, the recipe attached to the basis must equal the
        // recipe synthesized from the library entry. This pins the wiring
        // in `hydrate_with_library` so Phase 1+ can rely on `basis.recipe`
        // being authoritative.
        let toml = String::from(SAMPLE_TOML)
            + r#"

[[valuation_bases]]
name = "statutory"
method = "stat_pv_paid_up_guaranteed_floored"

[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
"#;
        let lib = workspace_method_library();
        if lib.is_empty() {
            return;
        }
        let mut config = ProductConfigFile::from_toml(&toml).unwrap();
        config.hydrate_with_library(&lib).unwrap();
        for basis in &config.valuation_bases {
            let method_name = basis.method.as_ref().unwrap();
            let entry = lib.get(method_name).unwrap();
            let basis_recipe = basis
                .recipe
                .as_ref()
                .expect("hydrated non-derived basis must carry a recipe");
            assert_eq!(
                basis_recipe,
                &entry.as_recipe(),
                "basis '{}' recipe drifted from library entry '{}'",
                basis.name,
                method_name
            );
        }
    }

    // **Phase 9.10** — `inline_basis_without_method_still_gets_recipe_view`
    // was removed. It pinned the inline-fallback path in
    // `hydrate_with_library` for bases that authored legacy methodology
    // fields directly on `[[valuation_bases]]`. Phase 9.10 removed both
    // those fields and the fallback path; bases must reference a library
    // method (`ensure_ready_to_build_rejects_non_derived_basis_without_method`
    // covers the new contract).

    // ── spec/iul-indexed-crediting FR-1: the [indexed_crediting] section ──

    const IUL_SECTION: &str = r#"
[indexed_crediting]
holding_rate = 0.025
buy_in_delay_months = 1
charge_deduction = "pro_rata"

[[indexed_crediting.strategies]]
name = "sp500_cap"
index = "SP500"
term_months = 12
cap = 0.085
participation = 1.0
floor = 0.0
allocation = 0.60
eligible_value = "deposit"

[[indexed_crediting.strategies]]
name = "sp500_par75"
index = "SP500"
term_months = 24
cap = 1.0e9
participation = 0.75
floor = 0.0
allocation = 0.40
"#;

    #[test]
    fn indexed_crediting_section_builds_the_ladder() {
        let toml = format!("{SAMPLE_TOML}\n{IUL_SECTION}");
        let config = ProductConfigFile::from_toml(&toml).unwrap();
        let product = config.build(sample_policy()).unwrap();
        assert!(product.is_iul());
        let ic = product.indexed_crediting.as_ref().unwrap();
        assert_eq!(ic.holding_rate_annual, 0.025);
        assert_eq!(ic.buy_in_delay_months, 1);
        assert_eq!(ic.strategies.len(), 2);
        let (cap, share) = &ic.strategies[0];
        assert_eq!(
            (cap.term_months, cap.cap, cap.par_rate, *share),
            (12, 0.085, 1.0, 0.6)
        );
        assert_eq!(cap.index_id, "SP500");
        assert_eq!(cap.buy_in_delay_months, 1);
        let (par, share) = &ic.strategies[1];
        assert_eq!((par.term_months, par.par_rate, *share), (24, 0.75, 0.4));
        assert_eq!(par.cap, 1.0e9);
    }

    #[test]
    fn product_without_the_section_is_not_an_iul() {
        let product = ProductConfigFile::from_toml(SAMPLE_TOML)
            .unwrap()
            .build(sample_policy())
            .unwrap();
        assert!(!product.is_iul());
        assert!(product.indexed_crediting.is_none());
    }

    #[test]
    fn indexed_crediting_refuses_allocations_that_do_not_sum_to_one() {
        let toml = format!("{SAMPLE_TOML}\n{IUL_SECTION}")
            .replace("allocation = 0.40", "allocation = 0.50");
        let err = ProductConfigFile::from_toml(&toml)
            .unwrap()
            .build(sample_policy())
            .unwrap_err();
        assert!(err.to_string().contains("allocations sum to"), "{err}");
    }

    #[test]
    fn indexed_crediting_refuses_a_floor_above_the_cap() {
        let toml = format!("{SAMPLE_TOML}\n{IUL_SECTION}").replace("cap = 0.085", "cap = -0.01");
        let err = ProductConfigFile::from_toml(&toml)
            .unwrap()
            .build(sample_policy())
            .unwrap_err();
        assert!(err.to_string().contains("floor"), "{err}");
    }

    #[test]
    fn indexed_crediting_refuses_an_unknown_key() {
        let toml =
            format!("{SAMPLE_TOML}\n{IUL_SECTION}").replace("participation = 0.75", "par = 0.75");
        assert!(ProductConfigFile::from_toml(&toml).is_err());
    }

    /// `spec/ul-loans` REQ-205, REQ-206: the loan step's place, in each
    /// shipped cycle shape.
    #[test]
    fn the_loan_step_must_follow_credit_interest() {
        let with_loan_step = |mut steps: Vec<CycleStep>| {
            let at = steps
                .iter()
                .position(|s| *s == CycleStep::CreditInterest)
                .unwrap();
            steps.insert(at + 1, CycleStep::MaintainPolicyLoan);
            steps
        };
        for (name, cycle) in [
            ("UL", CycleStep::standard_ul_cycle()),
            ("IUL", CycleStep::standard_iul_cycle()),
            ("VUL", CycleStep::standard_vul_cycle()),
            ("GUL", CycleStep::standard_gul_cycle()),
        ] {
            assert!(
                check_loan_step("P", &with_loan_step(cycle.clone()), true).is_ok(),
                "{name}: accepted after CreditInterest"
            );
            let err = check_loan_step("P", &cycle, true).unwrap_err().to_string();
            assert!(
                err.contains("'P'") && err.contains("no MaintainPolicyLoan"),
                "{name}: {err}"
            );
            assert!(
                check_loan_step("P", &cycle, false).is_ok(),
                "{name}: no loans, no step"
            );
        }
        // Misplaced: before CreditInterest in UL, and after ApplyLapse in GUL.
        let mut ul = CycleStep::standard_ul_cycle();
        ul.insert(0, CycleStep::MaintainPolicyLoan);
        let err = check_loan_step("P", &ul, true).unwrap_err().to_string();
        assert!(err.contains("'P'") && err.contains("step 1"), "{err}");
        let mut gul = CycleStep::standard_gul_cycle();
        let lapse = gul
            .iter()
            .position(|s| *s == CycleStep::ApplyLapse)
            .unwrap();
        gul.insert(lapse + 1, CycleStep::MaintainPolicyLoan);
        let err = check_loan_step("P", &gul, true).unwrap_err().to_string();
        assert!(err.contains("immediately after CreditInterest"), "{err}");
    }

    #[test]
    fn tax_qualification_toml_validates_cycle_steps_and_registers_guaranteed_tables() {
        let with_custom_cycle = SAMPLE_TOML.replace(
            "guaranteed_interest_rate = 0.04",
            "guaranteed_interest_rate = 0.04\n\
             cycle_steps = [\n\
               \"ApplyLapse\",\n\
               \"EnforceTaxLimits\",\n\
               \"ApplyPremium\",\n\
               \"DeductExpenseCharges\",\n\
               \"CalculateDeathBenefit\",\n\
               \"CalculateNAAR\",\n\
               \"DeductCOI\",\n\
               \"CreditInterest\",\n\
               \"ApplyMortality\",\n\
               \"CalculateSurrenderValue\",\n\
               \"RecordEndOfPeriod\",\n\
             ]",
        );
        let bad_toml = format!(
            "{with_custom_cycle}\n\
             [tax_qualification]\n\
             enabled = true\n\
             test = \"GPT\"\n\
             statutory_interest_rate = 0.04\n\
             mortality_basis = \"2001_CSO\"\n\
             cvat_nsp_table = \"cvat_nsp_2001cso\"\n\
             gpt_gsp_table = \"gpt_gsp_2001cso\"\n\
             gpt_glp_table = \"gpt_glp_2001cso\"\n"
        );
        // Missing Evaluate7702 must fail ProductConfigFile::build now that cycle::resolve
        // runs after tax_qualification is populated.
        let err = ProductConfigFile::from_toml(&bad_toml)
            .unwrap()
            .build(sample_policy())
            .unwrap_err()
            .to_string();
        assert!(err.contains("named cycles"), "{err}");

        // With default cycle (which includes EnforceTaxLimits & Evaluate7702),
        // build succeeds and mirrors all 3 §7702 tables into resolved_tables_guaranteed.
        let good_toml = format!(
            "{SAMPLE_TOML}\n\
             [tax_qualification]\n\
             enabled = true\n\
             test = \"GPT\"\n\
             statutory_interest_rate = 0.04\n\
             mortality_basis = \"2001_CSO\"\n\
             cvat_nsp_table = \"cvat_nsp_2001cso\"\n\
             gpt_gsp_table = \"gpt_gsp_2001cso\"\n\
             gpt_glp_table = \"gpt_glp_2001cso\"\n\
             [withdrawal]\n\
             free_withdrawal_pct = 0.10\n\
             fee_per_withdrawal = 25.0\n\
             available_after_year = 1\n\
             min_remaining_face = 25000.0\n"
        );
        let built = ProductConfigFile::from_toml(&good_toml)
            .unwrap()
            .build(sample_policy())
            .unwrap();
        for (role, expected) in [
            ("cvat_nsp", "cvat_nsp_2001cso"),
            ("gpt_gsp", "gpt_gsp_2001cso"),
            ("gpt_glp", "gpt_glp_2001cso"),
        ] {
            assert_eq!(
                built.resolved_table(role, ProjectionBasis::Current),
                Some(expected)
            );
            assert_eq!(
                built.resolved_table(role, ProjectionBasis::Guaranteed),
                Some(expected)
            );
        }
        assert!(built.cycle_steps.contains(&CycleStep::ProcessWithdrawal));
    }

    #[test]
    fn product_config_parses_and_hydrates_versioned_valuation_rules() {
        use crate::valuation_method::ValuationMethodLibrary;

        let lib = ValuationMethodLibrary::from_toml(
            r#"
[[methods]]
name = "vm20_ul_stat"
edition = "2025"
recipe = { projection_basis = "guaranteed", floors = { stack = [{ kind = "zero" }] } }
[[methods]]
name = "vm20_ul_stat"
edition = "2027"
recipe = { projection_basis = "guaranteed", floors = { stack = [{ kind = "fixed_amount", amount = 100.0 }] } }
"#,
        )
        .unwrap();

        let mut pcfg = ProductConfigFile::from_toml(
            r#"
[product]
product_id = "ul_versioned_test"
product_type = "UL"
guaranteed_interest_rate = 0.03
[[valuation_rules]]
rule_id = "stat_2025"
basis = "statutory"
method = "vm20_ul_stat"
edition = "2025"
assumption_set = "ul_stat_2025Q1"
applicability = { issue_date_to = "2026-12-31", business_scope = "prospective_issues" }
[[valuation_rules]]
rule_id = "stat_2027"
basis = "statutory"
method = "vm20_ul_stat"
edition = "2027"
assumption_set = "ul_stat_2027Q1"
applicability = { issue_date_from = "2027-01-01", business_scope = "prospective_issues" }
[[valuation_bases]]
name = "tax"
tax_multiplier = 0.9281
derived_from = "statutory"
"#,
        )
        .unwrap();
        assert_eq!(pcfg.valuation_rules.len(), 2);
        pcfg.hydrate_with_library(&lib).unwrap();

        let mut bad_ed = pcfg.clone();
        bad_ed.valuation_rules[1].edition = "2099".to_string();
        let err = bad_ed.hydrate_with_library(&lib).unwrap_err().to_string();
        assert!(
            err.contains("2099") && err.contains("stat_2027"),
            "got: {err}"
        );
    }
}
