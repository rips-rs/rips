//! Projection Accounting Bridge — connects projection results to the double-entry ledger.
//!
//! Provides the same two-phase API as [`AlmAccountingBridge`](crate::alm::accounting_bridge::AlmAccountingBridge)
//! but for the broader projection engine path (Term, Whole Life, UL).
//!
//! 1. **Prepare** (sync, no DB): Convert `GeneratedTransaction` records → `TransactionRequest`,
//!    validate each against the `ChartOfAccounts`.
//! 2. **Post** (async): Batch-insert prepared transactions via `TransactionProcessor`.
//!
//! # Standalone functions
//!
//! - [`build_mappings_from_codes`] — build `ExtensibleAccountMappings` from account code strings
//! - [`convert_generated_transactions`] — `GeneratedTransaction` → `TransactionRequest` conversion

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use rust_decimal::Decimal;
use thiserror::Error;
use uuid::Uuid;

use actuarial_math::integration::transaction_generator::{
    ExtensibleAccountMappings, GeneratedTransaction,
};
use actuarial_math::product::CashFlowCategory;

use crate::InsuranceCoreError;
use crate::chart_of_accounts::ChartOfAccounts;
use crate::transaction_processor::{
    JournalEntryRequest, ResolvedEntry, TransactionProcessor, TransactionRequest,
    validate_transaction_request,
};

// ============================================================================
// Shared types (used by both ALM and projection accounting bridges)
// ============================================================================

/// Transactions that have been generated and validated, ready for posting.
pub struct PreparedTransactions {
    /// The validated transaction requests.
    pub requests: Vec<TransactionRequest>,
    /// Pre-validated entries resolved to account UUIDs, retained so posting
    /// does not re-validate or re-resolve every request against the chart.
    pub(crate) resolved: Vec<Vec<ResolvedEntry>>,
    /// Number of blocks that contributed transactions.
    pub block_count: usize,
    /// Number of distinct months with transactions.
    pub month_count: usize,
    /// Sum of all debit amounts across all entries.
    pub total_debits: Decimal,
    /// Sum of all credit amounts across all entries.
    pub total_credits: Decimal,
}

/// Summary returned after posting transactions to the ledger.
pub struct PostingSummary {
    /// Number of transactions posted.
    pub transactions_posted: usize,
    /// Total journal entry lines posted.
    pub journal_entries_posted: usize,
    /// Sum of all debit amounts.
    pub total_debits: Decimal,
    /// Sum of all credit amounts.
    pub total_credits: Decimal,
    /// Wall-clock time for the posting step.
    pub elapsed: Duration,
}

// ============================================================================
// Error types
// ============================================================================

/// Shared error type for all accounting bridge operations.
///
/// Both `AccountingBridge` and legacy wrappers (`ProjectionAccountingBridge`,
/// `AlmAccountingBridge`) map their errors through this type.
#[derive(Error, Debug)]
pub enum AccountingBridgeError {
    #[error("Account not found for UUID {account_id}")]
    AccountNotFound { account_id: Uuid },

    #[error("Transaction validation failed: {source}")]
    Validation {
        #[source]
        source: InsuranceCoreError,
    },

    #[error("Transaction posting failed: {source}")]
    Posting {
        #[source]
        source: InsuranceCoreError,
    },
}

// ============================================================================
// Configuration
// ============================================================================

/// Configuration for a projection → accounting run.
pub struct ProjectionAccountingConfig {
    /// Optional projection run ID to tag all generated transactions with.
    pub projection_run_id: Option<Uuid>,
    /// Source identifier (e.g., "term_projection", "ul_projection").
    pub source: String,
}

// ============================================================================
// Standalone functions
// ============================================================================

/// Build [`ExtensibleAccountMappings`] from a [`ChartOfAccounts`] and a set of
/// `(CashFlowCategory, account_code)` pairs plus a cash account code.
///
/// Returns `None` if the cash account or any mapped account code is not found
/// or is inactive in the chart.
pub fn build_mappings_from_codes(
    chart: &ChartOfAccounts,
    cash_code: &str,
    category_codes: &[(CashFlowCategory, &str)],
) -> Option<ExtensibleAccountMappings> {
    let cash_account = chart.get_by_code(cash_code)?;
    if !cash_account.is_active {
        return None;
    }

    let mut mappings = ExtensibleAccountMappings::new(cash_account.id);

    for (category, code) in category_codes {
        let account = chart.get_by_code(code)?;
        if !account.is_active {
            return None;
        }
        mappings = mappings.with_mapping(category.clone(), account.id);
    }

    Some(mappings)
}

/// Convert `GeneratedTransaction` records to `TransactionRequest` records.
///
/// Each `GeneratedTransaction` carries account UUIDs from the actuarial-math layer.
/// This function resolves those UUIDs back to account codes via the `ChartOfAccounts`,
/// producing `TransactionRequest` records suitable for validation and posting.
///
/// Returns `ProjectionAccountingError::AccountNotFound` if any account UUID is missing
/// from the chart.
pub fn convert_generated_transactions(
    transactions: &[GeneratedTransaction],
    chart: &ChartOfAccounts,
) -> Result<Vec<TransactionRequest>, AccountingBridgeError> {
    let mut requests = Vec::with_capacity(transactions.len());

    for txn in transactions {
        let mut entries = Vec::with_capacity(txn.entries.len());
        for entry in &txn.entries {
            let account = chart.get_by_id(&entry.account_id).ok_or(
                AccountingBridgeError::AccountNotFound {
                    account_id: entry.account_id,
                },
            )?;

            entries.push(JournalEntryRequest {
                account_code: account.account_code.clone(),
                debit: entry.debit,
                credit: entry.credit,
                description: entry.description.clone(),
            });
        }

        requests.push(TransactionRequest {
            projection_run_id: txn.projection_run_id,
            policy_id: txn.policy_id,
            block_id: txn.block_id,
            projection_date: txn.projection_date,
            source: txn.source.clone(),
            description: Some(txn.description.clone()),
            entries,
        });
    }

    Ok(requests)
}

// ============================================================================
// validate_and_summarize — shared validation logic
// ============================================================================

/// Validate a set of `TransactionRequest` records against the chart of accounts
/// and compute summary statistics.
///
/// This is the common core used by both the projection and ALM accounting bridges.
/// It validates each request, then counts distinct blocks/months and sums
/// debit/credit totals.
pub fn validate_and_summarize(
    requests: Vec<TransactionRequest>,
    chart: &ChartOfAccounts,
) -> Result<PreparedTransactions, AccountingBridgeError> {
    let mut block_ids = HashSet::new();
    let mut months_seen = HashSet::new();
    let mut resolved = Vec::with_capacity(requests.len());
    let mut total_debits = Decimal::ZERO;
    let mut total_credits = Decimal::ZERO;

    for request in &requests {
        let entries = validate_transaction_request(request, chart)
            .map_err(|source| AccountingBridgeError::Validation { source })?;
        for entry in &entries {
            total_debits += entry.debit;
            total_credits += entry.credit;
        }
        resolved.push(entries);
        block_ids.insert(request.block_id);
        months_seen.insert(request.projection_date);
    }

    Ok(PreparedTransactions {
        requests,
        resolved,
        block_count: block_ids.len(),
        month_count: months_seen.len(),
        total_debits,
        total_credits,
    })
}

// ============================================================================
// AccountingBridge — unified bridge
// ============================================================================

/// Unified bridge between generated transactions and the double-entry ledger.
///
/// Provides a two-phase API:
/// - **Prepare** (sync): validate `TransactionRequest` records or convert
///   `GeneratedTransaction` records, then validate — no DB required.
/// - **Post** (async): batch-insert prepared transactions via `TransactionProcessor`.
///
/// Both the projection path and the ALM path delegate to this struct for
/// the validate/summarize/post steps.
pub struct AccountingBridge {
    processor: Arc<TransactionProcessor>,
    chart: Arc<ChartOfAccounts>,
}

impl AccountingBridge {
    /// Create a new bridge with the given transaction processor and chart of accounts.
    pub fn new(processor: Arc<TransactionProcessor>, chart: Arc<ChartOfAccounts>) -> Self {
        Self { processor, chart }
    }

    /// Access the chart of accounts (for callers that need it, e.g. ALM generation).
    pub fn chart(&self) -> &ChartOfAccounts {
        &self.chart
    }

    /// Validate pre-built `TransactionRequest` records and compute summary statistics.
    pub fn prepare(
        &self,
        requests: Vec<TransactionRequest>,
    ) -> Result<PreparedTransactions, AccountingBridgeError> {
        validate_and_summarize(requests, &self.chart)
    }

    /// Convert `GeneratedTransaction` records to `TransactionRequest`, validate,
    /// and compute summary statistics.
    pub fn prepare_from_generated(
        &self,
        transactions: &[GeneratedTransaction],
    ) -> Result<PreparedTransactions, AccountingBridgeError> {
        let requests = convert_generated_transactions(transactions, &self.chart)?;
        validate_and_summarize(requests, &self.chart)
    }

    /// Post prepared transactions to the ledger (async).
    pub async fn post_transactions(
        &self,
        prepared: &PreparedTransactions,
    ) -> Result<PostingSummary, AccountingBridgeError> {
        if prepared.requests.is_empty() {
            return Ok(PostingSummary {
                transactions_posted: 0,
                journal_entries_posted: 0,
                total_debits: Decimal::ZERO,
                total_credits: Decimal::ZERO,
                elapsed: Duration::ZERO,
            });
        }

        let start = std::time::Instant::now();
        let posted = self
            .processor
            .post_validated_batch(&prepared.requests, &prepared.resolved)
            .await
            .map_err(|source| AccountingBridgeError::Posting { source })?;

        let journal_entries_posted: usize = posted.iter().map(|p| p.entries.len()).sum();

        Ok(PostingSummary {
            transactions_posted: posted.len(),
            journal_entries_posted,
            total_debits: prepared.total_debits,
            total_credits: prepared.total_credits,
            elapsed: start.elapsed(),
        })
    }

    /// Convenience: convert + validate + post in one call.
    pub async fn process(
        &self,
        transactions: &[GeneratedTransaction],
    ) -> Result<PostingSummary, AccountingBridgeError> {
        let prepared = self.prepare_from_generated(transactions)?;
        self.post_transactions(&prepared).await
    }
}

/// Standalone prepare function that works without a `TransactionProcessor`.
///
/// Converts and validates generated transactions against the chart of accounts.
pub fn prepare_transactions_with_chart(
    transactions: &[GeneratedTransaction],
    chart: &ChartOfAccounts,
) -> Result<PreparedTransactions, AccountingBridgeError> {
    let requests = convert_generated_transactions(transactions, chart)?;
    validate_and_summarize(requests, chart)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Account, AccountType};
    use actuarial_math::integration::transaction_generator::{
        GeneratedJournalEntry, GeneratedTransaction,
    };
    use actuarial_math::product::{CashFlowCategory, PeriodCashFlows};
    use chrono::{NaiveDate, Utc};

    fn test_chart() -> (ChartOfAccounts, Vec<Uuid>) {
        let now = Utc::now();
        let cash_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let premium_id = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let death_id = Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap();
        let surrender_id = Uuid::parse_str("00000000-0000-0000-0000-000000000004").unwrap();
        let reserve_id = Uuid::parse_str("00000000-0000-0000-0000-000000000005").unwrap();
        let commission_id = Uuid::parse_str("00000000-0000-0000-0000-000000000006").unwrap();

        let accounts = vec![
            Account {
                id: cash_id,
                account_code: "A1010".to_string(),
                description: "Cash".to_string(),
                account_type: AccountType::Asset,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: premium_id,
                account_code: "R4010".to_string(),
                description: "Premium Revenue".to_string(),
                account_type: AccountType::Revenue,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: death_id,
                account_code: "X5010".to_string(),
                description: "Death Claims".to_string(),
                account_type: AccountType::Expense,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: surrender_id,
                account_code: "X5060".to_string(),
                description: "Surrender Benefits Paid".to_string(),
                account_type: AccountType::Expense,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: reserve_id,
                account_code: "L2010".to_string(),
                description: "Policy Reserves".to_string(),
                account_type: AccountType::Liability,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: commission_id,
                account_code: "X5020".to_string(),
                description: "Commission Expense".to_string(),
                account_type: AccountType::Expense,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
        ];

        let ids = vec![
            cash_id,
            premium_id,
            death_id,
            surrender_id,
            reserve_id,
            commission_id,
        ];
        (ChartOfAccounts::from_accounts(accounts), ids)
    }

    fn test_chart_with_inactive() -> ChartOfAccounts {
        let now = Utc::now();
        let accounts = vec![
            Account {
                id: Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap(),
                account_code: "A1010".to_string(),
                description: "Cash".to_string(),
                account_type: AccountType::Asset,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: Uuid::parse_str("00000000-0000-0000-0000-000000000099").unwrap(),
                account_code: "R9999".to_string(),
                description: "Inactive Revenue".to_string(),
                account_type: AccountType::Revenue,
                is_active: false,
                created_at: now,
                updated_at: now,
            },
        ];
        ChartOfAccounts::from_accounts(accounts)
    }

    // ====================================================================
    // build_mappings_from_codes tests
    // ====================================================================

    #[test]
    fn build_mappings_resolves_standard_codes() {
        let (chart, _) = test_chart();
        let mappings = build_mappings_from_codes(
            &chart,
            "A1010",
            &[
                (CashFlowCategory::PremiumReceived, "R4010"),
                (CashFlowCategory::DeathClaim, "X5010"),
                (CashFlowCategory::SurrenderBenefit, "X5020"),
                (CashFlowCategory::ReserveChange, "L2010"),
            ],
        );

        assert!(mappings.is_some());
        let m = mappings.unwrap();
        assert_eq!(
            m.cash_account,
            Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap()
        );
        assert_eq!(
            m.account_for(&CashFlowCategory::PremiumReceived),
            Some(Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap())
        );
        assert_eq!(
            m.account_for(&CashFlowCategory::DeathClaim),
            Some(Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap())
        );
    }

    #[test]
    fn build_mappings_returns_none_for_missing_account() {
        let (chart, _) = test_chart();
        let mappings = build_mappings_from_codes(
            &chart,
            "A1010",
            &[(CashFlowCategory::PremiumReceived, "NONEXISTENT")],
        );
        assert!(mappings.is_none());
    }

    #[test]
    fn build_mappings_returns_none_for_missing_cash_account() {
        let (chart, _) = test_chart();
        let mappings = build_mappings_from_codes(
            &chart,
            "NONEXISTENT",
            &[(CashFlowCategory::PremiumReceived, "R4010")],
        );
        assert!(mappings.is_none());
    }

    #[test]
    fn build_mappings_returns_none_for_inactive_account() {
        let chart = test_chart_with_inactive();
        let mappings = build_mappings_from_codes(
            &chart,
            "A1010",
            &[(CashFlowCategory::PremiumReceived, "R9999")],
        );
        assert!(mappings.is_none());
    }

    // ====================================================================
    // convert_generated_transactions tests
    // ====================================================================

    #[test]
    fn convert_produces_valid_requests() {
        let (chart, ids) = test_chart();
        let block_id = Uuid::new_v4();
        let date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

        let mut txn = GeneratedTransaction::new(
            block_id,
            Some(Uuid::new_v4()),
            date,
            "test_source".to_string(),
            "Test transaction".to_string(),
        );
        txn.add_entry(GeneratedJournalEntry::debit(
            ids[0], // cash
            Decimal::from(1000),
            Some("Premium received".to_string()),
        ));
        txn.add_entry(GeneratedJournalEntry::credit(
            ids[1], // premium revenue
            Decimal::from(1000),
            Some("Premium income".to_string()),
        ));

        let requests = convert_generated_transactions(&[txn], &chart).unwrap();

        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].entries.len(), 2);
        assert_eq!(requests[0].entries[0].account_code, "A1010");
        assert_eq!(requests[0].entries[1].account_code, "R4010");
        assert_eq!(requests[0].source, "test_source");
    }

    #[test]
    fn convert_fails_on_unknown_account_uuid() {
        let (chart, _) = test_chart();
        let unknown_id = Uuid::new_v4();

        let mut txn = GeneratedTransaction::new(
            Uuid::new_v4(),
            None,
            NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            "test".to_string(),
            "Test".to_string(),
        );
        txn.add_entry(GeneratedJournalEntry::debit(
            unknown_id,
            Decimal::from(100),
            None,
        ));

        match convert_generated_transactions(&[txn], &chart) {
            Err(AccountingBridgeError::AccountNotFound { account_id }) => {
                assert_eq!(account_id, unknown_id);
            }
            Err(other) => panic!("Expected AccountNotFound, got: {other}"),
            Ok(_) => panic!("Expected error for unknown account UUID"),
        }
    }

    // ====================================================================
    // prepare_transactions_with_chart tests
    // ====================================================================

    #[test]
    fn prepare_validates_balance() {
        let (chart, ids) = test_chart();
        let block_id = Uuid::new_v4();
        let date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();

        let mut txn = GeneratedTransaction::new(
            block_id,
            None,
            date,
            "test".to_string(),
            "Balanced txn".to_string(),
        );
        txn.add_entry(GeneratedJournalEntry::debit(
            ids[0],
            Decimal::from(500),
            None,
        ));
        txn.add_entry(GeneratedJournalEntry::credit(
            ids[1],
            Decimal::from(500),
            None,
        ));

        let prepared = prepare_transactions_with_chart(&[txn], &chart).unwrap();
        assert_eq!(prepared.requests.len(), 1);
        assert_eq!(prepared.total_debits, Decimal::from(500));
        assert_eq!(prepared.total_credits, Decimal::from(500));
        assert_eq!(prepared.block_count, 1);
        assert_eq!(prepared.month_count, 1);
    }

    #[test]
    fn prepare_rejects_unbalanced() {
        let (chart, ids) = test_chart();

        let mut txn = GeneratedTransaction::new(
            Uuid::new_v4(),
            None,
            NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            "test".to_string(),
            "Unbalanced".to_string(),
        );
        txn.add_entry(GeneratedJournalEntry::debit(
            ids[0],
            Decimal::from(500),
            None,
        ));
        txn.add_entry(GeneratedJournalEntry::credit(
            ids[1],
            Decimal::from(499),
            None,
        ));

        match prepare_transactions_with_chart(&[txn], &chart) {
            Err(AccountingBridgeError::Validation { .. }) => {} // expected
            Err(other) => panic!("Expected Validation error, got: {other}"),
            Ok(_) => panic!("Expected error for unbalanced transaction"),
        }
    }

    // ====================================================================
    // Round-trip: PeriodCashFlows → generate → convert → validate
    // ====================================================================

    #[test]
    fn round_trip_cash_flows_to_validated_transactions() {
        use actuarial_math::integration::transaction_generator::{
            ExtensibleAccountMappings, generate_transactions_from_cash_flows,
        };

        let (chart, ids) = test_chart();

        // Build mappings
        let mappings = ExtensibleAccountMappings::new(ids[0]) // cash
            .with_mapping(CashFlowCategory::PremiumReceived, ids[1])
            .with_mapping(CashFlowCategory::DeathClaim, ids[2])
            .with_mapping(CashFlowCategory::SurrenderBenefit, ids[3]);

        // Build period cash flows
        let date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let mut period = PeriodCashFlows::new(1, date);
        period.add(CashFlowCategory::PremiumReceived, 5000.0);
        period.add(CashFlowCategory::DeathClaim, 500.0);
        period.add(CashFlowCategory::SurrenderBenefit, 200.0);

        let block_id = Uuid::new_v4();

        // Generate
        let generated = generate_transactions_from_cash_flows(
            block_id,
            Some(Uuid::new_v4()),
            &[period],
            &mappings,
            "term_projection",
            None,
        )
        .expect("finite cash flows generate transactions");

        assert!(!generated.is_empty());

        // Convert + validate
        let prepared = prepare_transactions_with_chart(&generated, &chart).unwrap();

        // All transactions must balance
        for request in &prepared.requests {
            let total_debit: Decimal = request.entries.iter().map(|e| e.debit).sum();
            let total_credit: Decimal = request.entries.iter().map(|e| e.credit).sum();
            assert_eq!(
                total_debit, total_credit,
                "Transaction must balance: debits={total_debit} credits={total_credit}"
            );
        }

        assert_eq!(prepared.total_debits, prepared.total_credits);
    }

    // ====================================================================
    // validate_and_summarize tests
    // ====================================================================

    #[test]
    fn validate_and_summarize_computes_correct_stats() {
        let (chart, _ids) = test_chart();
        let block_a = Uuid::new_v4();
        let block_b = Uuid::new_v4();
        let date1 = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let date2 = NaiveDate::from_ymd_opt(2025, 2, 1).unwrap();

        let requests = vec![
            TransactionRequest {
                projection_run_id: None,
                policy_id: None,
                block_id: block_a,
                projection_date: date1,
                source: "test".to_string(),
                description: Some("Txn 1".to_string()),
                entries: vec![
                    JournalEntryRequest {
                        account_code: "A1010".to_string(),
                        debit: Decimal::from(100),
                        credit: Decimal::ZERO,
                        description: None,
                    },
                    JournalEntryRequest {
                        account_code: "R4010".to_string(),
                        debit: Decimal::ZERO,
                        credit: Decimal::from(100),
                        description: None,
                    },
                ],
            },
            TransactionRequest {
                projection_run_id: None,
                policy_id: None,
                block_id: block_b,
                projection_date: date2,
                source: "test".to_string(),
                description: Some("Txn 2".to_string()),
                entries: vec![
                    JournalEntryRequest {
                        account_code: "A1010".to_string(),
                        debit: Decimal::from(200),
                        credit: Decimal::ZERO,
                        description: None,
                    },
                    JournalEntryRequest {
                        account_code: "R4010".to_string(),
                        debit: Decimal::ZERO,
                        credit: Decimal::from(200),
                        description: None,
                    },
                ],
            },
        ];

        let prepared = validate_and_summarize(requests, &chart).unwrap();

        assert_eq!(prepared.requests.len(), 2);
        assert_eq!(prepared.block_count, 2);
        assert_eq!(prepared.month_count, 2);
        assert_eq!(prepared.total_debits, Decimal::from(300));
        assert_eq!(prepared.total_credits, Decimal::from(300));
    }

    #[test]
    fn validate_and_summarize_rejects_unbalanced() {
        let (chart, _ids) = test_chart();

        let requests = vec![TransactionRequest {
            projection_run_id: None,
            policy_id: None,
            block_id: Uuid::new_v4(),
            projection_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            source: "test".to_string(),
            description: None,
            entries: vec![
                JournalEntryRequest {
                    account_code: "A1010".to_string(),
                    debit: Decimal::from(100),
                    credit: Decimal::ZERO,
                    description: None,
                },
                JournalEntryRequest {
                    account_code: "R4010".to_string(),
                    debit: Decimal::ZERO,
                    credit: Decimal::from(99),
                    description: None,
                },
            ],
        }];

        // Not assert_matches!: PreparedTransactions (the Ok arm) has no Debug impl.
        assert!(matches!(
            validate_and_summarize(requests, &chart),
            Err(AccountingBridgeError::Validation { .. })
        ));
    }

    // ====================================================================
    // AccountingBridge::prepare_from_generated tests
    // ====================================================================

    /// Tests the convert → validate_and_summarize path that
    /// `AccountingBridge::prepare_from_generated` uses internally.
    #[test]
    fn prepare_from_generated_pipeline_works() {
        let (chart, ids) = test_chart();

        let block_id = Uuid::new_v4();
        let date = NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();

        let mut txn = GeneratedTransaction::new(
            block_id,
            None,
            date,
            "test".to_string(),
            "Bridge test".to_string(),
        );
        txn.add_entry(GeneratedJournalEntry::debit(
            ids[0],
            Decimal::from(750),
            None,
        ));
        txn.add_entry(GeneratedJournalEntry::credit(
            ids[1],
            Decimal::from(750),
            None,
        ));

        // This is the same pipeline AccountingBridge::prepare_from_generated uses
        let requests = convert_generated_transactions(&[txn], &chart).unwrap();
        let prepared = validate_and_summarize(requests, &chart).unwrap();

        assert_eq!(prepared.requests.len(), 1);
        assert_eq!(prepared.total_debits, Decimal::from(750));
        assert_eq!(prepared.total_credits, Decimal::from(750));
        assert_eq!(prepared.block_count, 1);
        assert_eq!(prepared.month_count, 1);
    }
}
