//! Block-level accounting types.
//!
//! Policies are grouped into blocks via plancode-based mapping rules. Most
//! projection transactions are posted at the block aggregate level; a
//! configurable sample of policies also get detailed policy-level transactions.
//!
//! Each block can override which chart-of-accounts codes to use per transaction
//! type, with fallback to system defaults.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::database::FromRow;

/// Newtype wrapper for block UUIDs, following the existing `TransactionId`/`PolicyId` pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlockId(pub Uuid);

/// A named grouping of policies for aggregate accounting.
///
/// Mirrors the `blocks` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Block {
    pub id: Uuid,
    pub block_code: String,
    pub block_name: String,
    pub description: Option<String>,
    pub is_active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl FromRow for Block {
    fn from_row(row: &tokio_postgres::Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            id: row.get("id"),
            block_code: row.get("block_code"),
            block_name: row.get("block_name"),
            description: row.get("description"),
            is_active: row.get("is_active"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
    }
}

/// The types of financial transactions the projection engine produces.
///
/// Using an enum prevents typos versus free-form strings. Each variant maps
/// to a `VARCHAR(50)` key in the database mapping tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransactionType {
    Premium,
    DeathClaim,
    Surrender,
    /// Maturity endowment paid to a contract reaching `maturity_age`
    /// (database key `maturity_benefit`; posts to X5050 by default).
    MaturityBenefit,
    ReserveChange,
    /// The summary-of-operations reserve line every reserve movement posts
    /// against (database key `reserve_expense`; X5070 by default). Like
    /// `Cash`, it is the other side of an entry rather than a cash flow.
    ReserveExpense,
    Cash,
    Commission,
    DacAmortization,
    InvestmentIncome,
}

impl TransactionType {
    /// Database key for this transaction type.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Premium => "premium",
            Self::DeathClaim => "death_claim",
            Self::Surrender => "surrender",
            Self::MaturityBenefit => "maturity_benefit",
            Self::ReserveChange => "reserve_change",
            Self::ReserveExpense => "reserve_expense",
            Self::Cash => "cash",
            Self::Commission => "commission",
            Self::DacAmortization => "dac_amort",
            Self::InvestmentIncome => "investment_income",
        }
    }

    /// All variants, useful for iteration.
    pub fn all() -> &'static [TransactionType] {
        &[
            Self::Premium,
            Self::DeathClaim,
            Self::Surrender,
            Self::MaturityBenefit,
            Self::ReserveChange,
            Self::ReserveExpense,
            Self::Cash,
            Self::Commission,
            Self::DacAmortization,
            Self::InvestmentIncome,
        ]
    }
}

impl std::fmt::Display for TransactionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A priority-based rule that maps a plancode (and optional criteria) to a block.
///
/// Mirrors the `plancode_block_mappings` table. A plancode of `"*"` acts as the
/// catch-all default.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlancodeBlockMapping {
    pub id: Uuid,
    pub block_id: Uuid,
    pub plancode: String,
    pub min_face_amount: Option<Decimal>,
    pub max_face_amount: Option<Decimal>,
    pub min_issue_year: Option<i32>,
    pub max_issue_year: Option<i32>,
    pub priority: i32,
    pub is_active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl FromRow for PlancodeBlockMapping {
    fn from_row(row: &tokio_postgres::Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            id: row.get("id"),
            block_id: row.get("block_id"),
            plancode: row.get("plancode"),
            min_face_amount: row.get("min_face_amount"),
            max_face_amount: row.get("max_face_amount"),
            min_issue_year: row.get("min_issue_year"),
            max_issue_year: row.get("max_issue_year"),
            priority: row.get("priority"),
            is_active: row.get("is_active"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
    }
}

/// Per-block override mapping a transaction type to an account code.
///
/// Mirrors `block_account_mappings`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockAccountMapping {
    pub id: Uuid,
    pub block_id: Uuid,
    pub transaction_type: String,
    pub account_code: String,
    pub created_at: DateTime<Utc>,
}

impl FromRow for BlockAccountMapping {
    fn from_row(row: &tokio_postgres::Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            id: row.get("id"),
            block_id: row.get("block_id"),
            transaction_type: row.get("transaction_type"),
            account_code: row.get("account_code"),
            created_at: row.get("created_at"),
        })
    }
}

/// System-wide fallback mapping a transaction type to an account code.
///
/// Mirrors `default_account_mappings`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultAccountMapping {
    pub id: Uuid,
    pub transaction_type: String,
    pub account_code: String,
    pub created_at: DateTime<Utc>,
}

impl FromRow for DefaultAccountMapping {
    fn from_row(row: &tokio_postgres::Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            id: row.get("id"),
            transaction_type: row.get("transaction_type"),
            account_code: row.get("account_code"),
            created_at: row.get("created_at"),
        })
    }
}

/// Per-block sampling configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamplingConfig {
    pub id: Uuid,
    pub block_id: Uuid,
    pub mode: SamplingMode,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// How policies are selected for detailed (policy-level) transaction posting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SamplingMode {
    /// No policy-level transactions — block aggregate only.
    None,
    /// Hash-based random sampling at the given rate, with an optional seed for
    /// deterministic reproducibility.
    Rate { rate: Decimal, seed: Option<i64> },
    /// An explicit set of policy UUIDs.
    Explicit(HashSet<Uuid>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_type_as_str_round_trips() {
        let expected = [
            (TransactionType::Premium, "premium"),
            (TransactionType::DeathClaim, "death_claim"),
            (TransactionType::Surrender, "surrender"),
            (TransactionType::ReserveChange, "reserve_change"),
            (TransactionType::ReserveExpense, "reserve_expense"),
            (TransactionType::Cash, "cash"),
            (TransactionType::Commission, "commission"),
            (TransactionType::DacAmortization, "dac_amort"),
            (TransactionType::InvestmentIncome, "investment_income"),
        ];
        for (variant, key) in &expected {
            assert_eq!(variant.as_str(), *key, "as_str mismatch for {:?}", variant);
            assert_eq!(
                variant.to_string(),
                *key,
                "Display mismatch for {:?}",
                variant
            );
        }
    }

    #[test]
    fn transaction_type_all_covers_every_variant() {
        let all = TransactionType::all();
        assert_eq!(all.len(), 10);
        // Ensure no duplicates
        let mut seen = std::collections::HashSet::new();
        for t in all {
            assert!(
                seen.insert(t.as_str()),
                "Duplicate in all(): {}",
                t.as_str()
            );
        }
    }
}
