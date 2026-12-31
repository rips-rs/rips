//! Assumption Attribution and Decomposition
//!
//! Decomposes mortality and lapse adjustment layers into their individual
//! impact on benefit and premium cash flow streams. Runs a population
//! projection multiple times with progressively applied adjustments,
//! producing a waterfall of aggregated results.
//!
//! # Strategies
//!
//! - **Cumulative** (default): Adjustments added in order —
//!   base, base+adj1, base+adj1+adj2, ...
//! - **Marginal**: Each adjustment applied independently —
//!   base, base+adj1, base+adj2, ...
//!
//! # Waterfall Structure
//!
//! - **Mortality waterfall**: Vary mortality adjustments while holding lapse
//!   at final (all adjustments applied).
//! - **Lapse waterfall**: Vary lapse adjustments while holding mortality
//!   at final (all adjustments applied).
//!
//! The last variant in each waterfall represents the full production
//! assumptions and should produce identical results.
//!
//! # Example
//!
//! ```rust,ignore
//! use actuarial_math::attribution::{
//!     run_attribution, AttributionInput, AttributionConfig, AttributionProduct,
//! };
//!
//! let input = AttributionInput {
//!     products: vec![AttributionProduct::TermLife(term_policy)],
//!     base_mortality_table: &base_mort,
//!     mortality_adjustments: &[experience_adj, margin_adj],
//!     lapse_table: &lapse_table,
//!     underwriting: None,
//!     config: AttributionConfig::default(),
//! };
//!
//! let result = run_attribution(&input)?;
//!
//! for variant in &result.mortality_waterfall {
//!     println!("{}: NPV = {:.2}", variant.label.label, variant.cash_flows.total_npv);
//! }
//! ```

pub mod lapse_prebake;
pub mod runner;
pub mod types;
pub mod variant;

pub use lapse_prebake::prebake_lapse_adjustments;
pub use runner::{AttributionInput, run_attribution};
pub use types::{
    AggregatedCashFlows, AggregatedPeriod, AttributionConfig, AttributionProduct,
    AttributionResult, AttributionStats, DecompositionStrategy, DecrementAxis, VariantLabel,
    VariantResult,
};
