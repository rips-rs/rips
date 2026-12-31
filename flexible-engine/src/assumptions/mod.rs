//! Composable assumption architecture.
//!
//! Assumptions are built from **reusable components** — each independently
//! verified — and assembled via **recipes** that declare which components
//! compose each valuation basis for a product or product family.
//!
//! # Component Categories
//!
//! - **Mortality**: rate table + adjustments, shared across product families
//! - **Lapse**: rate table + optional multiplier, segmented by channel/family
//! - **Expenses**: per-policy, per-unit, percent-of-premium
//! - **Credited rate**: fixed rate or strategy reference
//! - **Premium behavior**: deposit patterns for flexible products
//!
//! # Usage
//!
//! ```rust,ignore
//! let resolver = AssumptionResolver::from_directories(
//!     "data/assumption-components",
//!     "data/assumption-recipes",
//!     &rate_tables,
//! )?;
//!
//! let assembled = resolver.resolve(
//!     "ul_standard", "best_estimate", issue_date,
//!     &characteristics, &rate_tables,
//! )?;
//! ```

pub mod bridge;
pub mod components;
pub mod registry;
pub mod resolved;
pub mod resolver;

#[cfg(test)]
mod tests;

pub use components::*;
pub use registry::ComponentRegistry;
pub use resolved::*;
pub use resolver::AssumptionResolver;
