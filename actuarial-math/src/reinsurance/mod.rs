//! Reinsurance treaty modeling for coinsurance and YRT.
//!
//! This module applies reinsurance treaties as a post-projection layer:
//! gross cash flows from the projection engines are split into retained
//! and ceded streams, each generating balanced double-entry transactions.
//!
//! # Treaty Types
//!
//! - **Coinsurance**: proportional share of all cash flows (premium, claims,
//!   surrenders, reserves) at a fixed ceded percentage.
//! - **YRT (Yearly Renewable Term)**: cedes only mortality risk based on
//!   the Net Amount at Risk exceeding a retention limit.
//!
//! # Usage
//!
//! ```rust
//! use actuarial_math::reinsurance::{Treaty, CoinsuranceTreaty, apply_treaty, TreatyContext};
//!
//! let treaty = Treaty::Coinsurance(CoinsuranceTreaty {
//!     treaty_id: "COINS_001".into(),
//!     ceded_percentage: 0.30,
//!     commission_rate: Some(0.10),
//!     effective_date: chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
//!     expiry_date: None,
//! });
//!
//! let gross = vec![]; // projection output
//! let context = TreatyContext::default();
//! let ceded = apply_treaty(&gross, &treaty, &context).unwrap();
//! ```

pub mod apply;
pub mod config;
pub mod treaty;

#[cfg(test)]
mod tests;

pub use apply::*;
pub use config::ReinsuranceConfig;
pub use treaty::*;
