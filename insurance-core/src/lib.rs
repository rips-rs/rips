pub mod alm;
pub mod assurance_report;
pub mod block;
pub mod chart_of_accounts;
pub mod clickhouse_client;
pub mod clickhouse_streaming;
pub mod database;
pub mod diagnostics;
pub mod equivalence_runner;
pub mod metamorphic_runner;
pub mod operations_governance;
pub mod projection_accounting_bridge;
pub mod projection_helpers;
pub mod property_runner;
pub mod reference_runner;
pub mod replay_store;
pub mod reserve_movement;
pub mod run_comparison;
pub mod transaction_processor;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_postgres::Row;
use uuid::Uuid;

// Re-export key components for easier access
pub use assurance_report::{
    DiskAssuranceRequest, assurance_artifact_path, assurance_artifact_rel_path,
    assurance_links_path, build_assurance_summary_on_disk, extract_manifest_exceptions,
    extract_manifest_family_observations, link_corrective_rerun_on_disk, load_assurance_artifact,
    load_corrective_links, write_assurance_artifact,
};
pub use block::{Block, BlockId, SamplingConfig, SamplingMode, TransactionType};
pub use chart_of_accounts::{AccountRequest, ChartOfAccounts};
pub use clickhouse_client::{
    ClickhouseBlockAsset, ClickhouseBlockLiability, ClickhouseBlockReserve, ClickhouseClient,
    ClickhouseClientImpl, ClickhouseConfig, ClickhouseMonthlyPeriod, ClickhouseReserveComponent,
    ClickhouseSnapshot, ClickhouseTraceValue, ClickhouseTransaction, breakdown_to_components,
    breakdown_to_components_into, build_block_asset_row, build_block_asset_rows,
    build_block_liability_row, build_block_reserve_rows, build_monthly_period_rows,
    build_policy_to_block_map, build_reserve_component_rows, build_trace_value_rows,
    build_trace_value_rows_from_vec, cg_detail_to_components, cg_detail_to_components_into,
    provenance_to_components, provenance_to_components_into,
};
pub use database::{DatabaseConfig, DatabaseError, DatabaseManager, DatabaseResult};
pub use diagnostics::{
    Component, Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext,
    DiagnosticSummary, Severity,
};
pub use operations_governance::{
    InlinePolicyObservation, OperationsGovernanceRequest, WorkerInvarianceOutcome,
    load_operations_artifact, operations_artifact_path, operations_artifact_rel_path,
    run_control_overhead_benchmark, run_operations_governance,
    verify_worker_count_sample_invariance, write_operations_artifact,
};
pub use projection_accounting_bridge::{
    AccountingBridge, AccountingBridgeError, PostingSummary, PreparedTransactions,
    ProjectionAccountingConfig, build_mappings_from_codes, convert_generated_transactions,
    prepare_transactions_with_chart, validate_and_summarize,
};
pub use projection_helpers::{
    PolicyMetadata, ProjectionError, generated_to_clickhouse_transactions,
    validate_account_mappings,
};
pub use replay_store::{
    MaterializedReplayWorkspace, ReplayBlobInput, ReplayBlobSource, ReplayBundleInput,
    ReplayStoreWriteMetrics, load_replay_bundle, materialize_replay_workspace, replay_blobs_dir,
    replay_bundle_path, replay_bundle_rel_path, verify_replay_bundle_on_disk, write_replay_bundle,
    write_replay_bundle_with_metrics,
};
pub use reserve_movement::{
    CumulativeStepwiseWorkspace, DiskMovementRequest, MovementAssemblyOptions,
    assemble_movement_scopes, compute_stepwise_marginal_legs, explain_movement_on_disk,
    load_movement_artifact, movement_artifact_path, movement_artifact_rel_path,
    prepare_cumulative_stepwise_workspace, write_movement_artifact,
};
pub use run_comparison::{
    DiskComparisonRequest, IsolatedDriverRerunWorkspace, LoadedRunArtifacts, PolicyMetricSnapshot,
    build_hierarchical_observations, compare_runs_on_disk, comparison_artifact_path,
    comparison_artifact_rel_path, load_comparison_artifact, load_run_comparison_artifacts,
    monthly_results_path, policy_snapshots_path, prepare_isolated_driver_rerun_workspace,
    run_manifest_path, write_comparison_artifact,
};
pub use transaction_processor::{
    JournalEntryRequest, PostedTransaction, TransactionProcessor, TransactionRequest,
};

/// Specific way a journal entry violates the validation contract.
///
/// Carried as the `kind` field on [`InsuranceCoreError::InvalidJournalEntry`].
/// Each variant captures the actual offending values so callers can match on
/// the *kind* of violation and recover programmatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalEntryViolation {
    /// Debit was strictly negative (credits and debits must be ≥ 0).
    NegativeDebit { debit: Decimal },
    /// Credit was strictly negative.
    NegativeCredit { credit: Decimal },
    /// Both sides were strictly positive — entries must be either pure debit
    /// or pure credit, never both.
    BothNonZero { debit: Decimal, credit: Decimal },
    /// Both sides were zero — entries must move at least some money.
    BothZero,
}

impl std::fmt::Display for JournalEntryViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NegativeDebit { debit } => write!(f, "negative debit: {}", debit),
            Self::NegativeCredit { credit } => write!(f, "negative credit: {}", credit),
            Self::BothNonZero { debit, credit } => {
                write!(f, "both debit ({}) and credit ({}) non-zero", debit, credit)
            }
            Self::BothZero => write!(f, "both debit and credit are zero"),
        }
    }
}

// Core error types for the insurance system
#[derive(Error, Debug)]
pub enum InsuranceCoreError {
    // --- Transaction validation ---
    #[error("Transaction must have at least 2 journal entries (got {count})")]
    InsufficientEntries { count: usize },

    #[error("Transaction is unbalanced: debits={debits}, credits={credits}")]
    UnbalancedTransaction { debits: Decimal, credits: Decimal },

    #[error("Invalid journal entry at index {index}: {kind}")]
    InvalidJournalEntry {
        index: usize,
        kind: JournalEntryViolation,
    },

    #[error("Invalid transaction source: must not be empty")]
    EmptySource,

    #[error("Invalid transaction source: exceeds {max} characters (got {length})")]
    SourceTooLong { length: usize, max: usize },

    // --- Account errors ---
    #[error("Account not found: '{code}'")]
    AccountNotFound { code: String },

    #[error("Account inactive: '{code}'")]
    AccountInactive { code: String },

    // --- Database ---
    #[error("Database error: {0}")]
    Database(#[from] DatabaseError),

    // --- Data integrity (referenced rows missing, schema/shape mismatch) ---
    #[error("Mortality table '{table_name}' not found in mortality_tables")]
    MortalityTableNotFound { table_name: String },

    #[error(
        "Mortality table '{table_name}': expected {expected} rates \
         (ages {min_age}..={max_age}, {max_year} years), got {actual}"
    )]
    MortalityTableSizeMismatch {
        table_name: String,
        expected: usize,
        actual: usize,
        min_age: u32,
        max_age: u32,
        max_year: u32,
    },

    #[error("Failed to serialize {what}: {source}")]
    Serialization {
        what: String,
        #[source]
        source: serde_json::Error,
    },

    // --- Configuration ---
    #[error("No database pool configured")]
    NoDatabasePool,

    /// Generic configuration validation failure. Reserved for true
    /// user-supplied-configuration errors (TOML parse, missing field,
    /// invalid range). Data-integrity / schema-mismatch / serialization
    /// failures have their own structured variants — do not extend this
    /// for those categories.
    #[error("Configuration error: {reason}")]
    Configuration { reason: String },
}

// Unique identifiers for core entities
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransactionId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProjectionRunId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PolicyId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AccountId(pub Uuid);

// Struct representing a policy, mapping to the 'policies' table
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Policy {
    pub id: Uuid,
    pub policy_number: String,
    pub product_type: String,
    pub issue_date: NaiveDate,
    pub status: String,
    pub plancode: Option<String>,
    pub issue_age: Option<i32>,
    pub face_amount: Option<Decimal>,
    pub annual_premium: Option<Decimal>,
    pub gender: Option<String>,
    pub risk_class: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl database::FromRow for Policy {
    fn from_row(row: &Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            id: row.get("id"),
            policy_number: row.get("policy_number"),
            product_type: row.get("product_type"),
            issue_date: row.get("issue_date"),
            status: row.get("status"),
            plancode: row.get("plancode"),
            issue_age: row.get("issue_age"),
            face_amount: row.get("face_amount"),
            annual_premium: row.get("annual_premium"),
            gender: row.get("gender"),
            risk_class: row.get("risk_class"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
    }
}

// Represents a single entry in a double-entry accounting system
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: i64, // BIGSERIAL in DB
    pub transaction_id: Uuid,
    pub account_id: Uuid,
    pub debit: Decimal,
    pub credit: Decimal,
    pub description: Option<String>, // TEXT in DB, can be NULL
}

impl database::FromRow for JournalEntry {
    fn from_row(row: &Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            id: row.get("id"),
            transaction_id: row.get("transaction_id"),
            account_id: row.get("account_id"),
            debit: row.get("debit"),
            credit: row.get("credit"),
            description: row.get("description"),
        })
    }
}

// Represents a complete, balanced financial transaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transaction {
    pub id: Uuid,
    pub projection_run_id: Option<Uuid>, // REFERENCES projection_runs(id), can be NULL
    pub policy_id: Option<Uuid>,         // NULL for block-aggregate transactions
    pub block_id: Option<Uuid>,          // REFERENCES blocks(id)
    pub projection_date: NaiveDate,
    pub transaction_date: DateTime<Utc>,
    pub source: String,              // VARCHAR(100)
    pub description: Option<String>, // TEXT in DB, can be NULL
}

impl database::FromRow for Transaction {
    fn from_row(row: &Row) -> Result<Self, tokio_postgres::Error> {
        Ok(Self {
            id: row.get("id"),
            projection_run_id: row.get("projection_run_id"),
            policy_id: row.get("policy_id"),
            block_id: row.get("block_id"),
            projection_date: row.get("projection_date"),
            transaction_date: row.get("transaction_date"),
            source: row.get("source"),
            description: row.get("description"),
        })
    }
}

// Enum to track the origin of a transaction
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransactionSource {
    Rust(String), // e.g., "calculate_premiums"
}

/// Validates that a set of journal entries is balanced (total debits == total credits).
/// This function is intended to be used by a higher-level service (e.g., `TransactionService` or `AccountingService`)
/// to ensure the integrity of financial transactions before persistence to the database.
pub fn is_balanced_journal_entries(entries: &[JournalEntry]) -> bool {
    let total_debits = entries.iter().map(|e| e.debit).sum::<Decimal>();
    let total_credits = entries.iter().map(|e| e.credit).sum::<Decimal>();
    total_debits == total_credits
}

// Represents the Chart of Accounts - the backbone of the financial system
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: Uuid,
    pub account_code: String, // e.g., "A1010", "L3020", "E4010"
    pub description: String,
    pub account_type: AccountType,
    pub is_active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl database::FromRow for Account {
    fn from_row(row: &Row) -> Result<Self, tokio_postgres::Error> {
        let account_type_str: String = row.get("account_type");
        // Parse will not fail for valid database values; panic is acceptable here
        // as it indicates data corruption
        let account_type = account_type_str
            .parse::<AccountType>()
            .expect("Invalid account_type in database");

        Ok(Self {
            id: row.get("id"),
            account_code: row.get("account_code"),
            description: row.get("description"),
            account_type,
            is_active: row.get("is_active"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
    }
}

// Defines the fundamental types of accounts in the system
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountType {
    Asset,
    Liability,
    Equity,
    Revenue,
    Expense,
}

impl AccountType {
    /// Convert directly to the ClickHouse `projection_transactions.account_type`
    /// Enum8 discriminant without formatting to `String`.
    pub const fn to_clickhouse_i8(self) -> i8 {
        match self {
            AccountType::Asset => ClickhouseTransaction::ACCOUNT_TYPE_ASSET,
            AccountType::Liability => ClickhouseTransaction::ACCOUNT_TYPE_LIABILITY,
            AccountType::Equity => ClickhouseTransaction::ACCOUNT_TYPE_EQUITY,
            AccountType::Revenue => ClickhouseTransaction::ACCOUNT_TYPE_REVENUE,
            AccountType::Expense => ClickhouseTransaction::ACCOUNT_TYPE_EXPENSE,
        }
    }
}

impl std::fmt::Display for AccountType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AccountType::Asset => write!(f, "Asset"),
            AccountType::Liability => write!(f, "Liability"),
            AccountType::Equity => write!(f, "Equity"),
            AccountType::Revenue => write!(f, "Revenue"),
            AccountType::Expense => write!(f, "Expense"),
        }
    }
}

impl std::str::FromStr for AccountType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "asset" => Ok(AccountType::Asset),
            "liability" => Ok(AccountType::Liability),
            "equity" => Ok(AccountType::Equity),
            "revenue" => Ok(AccountType::Revenue),
            "expense" => Ok(AccountType::Expense),
            _ => Err(format!("Unknown account type: {}", s)),
        }
    }
}

// Struct representing a projection run, mapping to the 'projection_runs' table
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectionRun {
    pub id: Uuid,
    pub run_started_at: DateTime<Utc>,
    pub run_completed_at: Option<DateTime<Utc>>,
    pub status: String,
    pub projection_parameters: Value,
    pub run_name: Option<String>,
    pub owner_id: String,
    pub description: Option<String>,
    pub projection_start_date: NaiveDate,
}

impl database::FromRow for ProjectionRun {
    fn from_row(row: &Row) -> Result<Self, tokio_postgres::Error> {
        // For JSONB columns, tokio-postgres returns serde_json::Value directly
        let projection_parameters: Value = row.get("projection_parameters");

        Ok(Self {
            id: row.get("id"),
            run_started_at: row.get("run_started_at"),
            run_completed_at: row.get("run_completed_at"),
            status: row.get("status"),
            projection_parameters,
            run_name: row.get("run_name"),
            owner_id: row.get("owner_id"),
            description: row.get("description"),
            projection_start_date: row.get("projection_start_date"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn transaction_balance_check() {
        let entries = vec![
            JournalEntry {
                id: 1,
                transaction_id: Uuid::new_v4(),
                account_id: Uuid::new_v4(),
                debit: Decimal::from(100),
                credit: Decimal::from(0),
                description: Some("Premium".into()),
            },
            JournalEntry {
                id: 2,
                transaction_id: Uuid::new_v4(),
                account_id: Uuid::new_v4(),
                debit: Decimal::from(0),
                credit: Decimal::from(100),
                description: Some("Cash".into()),
            },
        ];
        assert!(is_balanced_journal_entries(&entries));

        let unbalanced_entries = vec![
            JournalEntry {
                id: 3,
                transaction_id: Uuid::new_v4(),
                account_id: Uuid::new_v4(),
                debit: Decimal::from(100),
                credit: Decimal::from(0),
                description: Some("Premium".into()),
            },
            JournalEntry {
                id: 4,
                transaction_id: Uuid::new_v4(),
                account_id: Uuid::new_v4(),
                debit: Decimal::from(0),
                credit: Decimal::from(99),
                description: Some("Cash".into()),
            },
        ];
        assert!(!is_balanced_journal_entries(&unbalanced_entries));
    }

    #[test]
    fn test_is_balanced_empty_entries() {
        let entries: Vec<JournalEntry> = vec![];
        assert!(is_balanced_journal_entries(&entries));
    }

    #[test]
    fn test_is_balanced_many_entries() {
        let txn_id = Uuid::new_v4();
        let entries = vec![
            JournalEntry {
                id: 1,
                transaction_id: txn_id,
                account_id: Uuid::new_v4(),
                debit: Decimal::from(100),
                credit: Decimal::ZERO,
                description: None,
            },
            JournalEntry {
                id: 2,
                transaction_id: txn_id,
                account_id: Uuid::new_v4(),
                debit: Decimal::from(200),
                credit: Decimal::ZERO,
                description: None,
            },
            JournalEntry {
                id: 3,
                transaction_id: txn_id,
                account_id: Uuid::new_v4(),
                debit: Decimal::ZERO,
                credit: Decimal::from(150),
                description: None,
            },
            JournalEntry {
                id: 4,
                transaction_id: txn_id,
                account_id: Uuid::new_v4(),
                debit: Decimal::ZERO,
                credit: Decimal::from(150),
                description: None,
            },
        ];
        assert!(is_balanced_journal_entries(&entries));
    }

    #[test]
    fn test_is_balanced_decimal_precision() {
        let txn_id = Uuid::new_v4();

        // Matching high-precision amounts → balanced
        let balanced = vec![
            JournalEntry {
                id: 1,
                transaction_id: txn_id,
                account_id: Uuid::new_v4(),
                debit: Decimal::from_str("100.0001").unwrap(),
                credit: Decimal::ZERO,
                description: None,
            },
            JournalEntry {
                id: 2,
                transaction_id: txn_id,
                account_id: Uuid::new_v4(),
                debit: Decimal::ZERO,
                credit: Decimal::from_str("100.0001").unwrap(),
                description: None,
            },
        ];
        assert!(is_balanced_journal_entries(&balanced));

        // Off by 0.0001 → unbalanced
        let unbalanced = vec![
            JournalEntry {
                id: 3,
                transaction_id: txn_id,
                account_id: Uuid::new_v4(),
                debit: Decimal::from_str("100.0001").unwrap(),
                credit: Decimal::ZERO,
                description: None,
            },
            JournalEntry {
                id: 4,
                transaction_id: txn_id,
                account_id: Uuid::new_v4(),
                debit: Decimal::ZERO,
                credit: Decimal::from_str("100.0000").unwrap(),
                description: None,
            },
        ];
        assert!(!is_balanced_journal_entries(&unbalanced));
    }

    #[test]
    fn test_account_type_display_round_trips_from_str() {
        let variants = [
            AccountType::Asset,
            AccountType::Liability,
            AccountType::Equity,
            AccountType::Revenue,
            AccountType::Expense,
        ];
        for variant in &variants {
            let displayed = variant.to_string();
            let parsed: AccountType = displayed.parse().unwrap();
            assert_eq!(&parsed, variant, "Round-trip failed for {displayed}");
        }
    }

    #[test]
    fn test_account_type_from_str_unknown_returns_err() {
        let result = "foo".parse::<AccountType>();
        assert!(result.is_err());
        let err_msg = result.unwrap_err();
        assert!(
            err_msg.contains("Unknown account type"),
            "Expected 'Unknown account type' in error: {err_msg}"
        );
    }

    #[test]
    fn test_account_type_to_clickhouse_i8_matches_from_str() {
        let variants = [
            AccountType::Asset,
            AccountType::Liability,
            AccountType::Equity,
            AccountType::Revenue,
            AccountType::Expense,
        ];
        for variant in variants {
            assert_eq!(
                Some(variant.to_clickhouse_i8()),
                ClickhouseTransaction::account_type_from_str(&variant.to_string()),
                "ClickHouse Enum8 mismatch for {variant}"
            );
        }
    }
}
