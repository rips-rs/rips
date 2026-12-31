//! Integration Module
//!
//! Connects actuarial-math calculation engines to insurance-core types.
//!
//! # Overview
//!
//! Transaction generation converts projection cash flows into balanced double-entry
//! accounting transactions using [`generate_transactions_from_cash_flows`] and
//! [`ExtensibleAccountMappings`].

pub mod policy_adapter;
pub mod transaction_generator;

pub use transaction_generator::*;
