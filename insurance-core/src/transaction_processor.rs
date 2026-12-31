//! Transaction Processor — validates and posts double-entry transactions.
//!
//! This module is the write path for the general ledger. It enforces the fundamental
//! accounting invariant (debits == credits) and ensures every journal entry references
//! a valid, active account before touching the database.
//!
//! # Validation (sync)
//!
//! All validation runs synchronously against the in-memory [`ChartOfAccounts`] cache,
//! so the hot path does not require any database round-trips. Validation rules:
//!
//! - **Balance**: total debits must equal total credits
//! - **Entry rules**: each line has exactly one of debit or credit non-zero, both non-negative
//! - **Minimum entries**: at least 2 journal entries per transaction
//! - **Source**: non-empty, at most 100 characters (matches `VARCHAR(100)` column)
//! - **Account resolution**: every account code must exist and be active in the chart
//!
//! # Posting (async)
//!
//! After validation, [`TransactionProcessor::post_transaction`] assigns a UUID and
//! timestamp, then atomically INSERTs the transaction header and all journal entries
//! inside a PostgreSQL transaction. On success it returns a [`PostedTransaction`]
//! containing the DB-assigned entry IDs.
//!
//! # Error handling
//!
//! - [`InsuranceCoreError::InsufficientEntries`] — fewer than 2 journal entries
//! - [`InsuranceCoreError::UnbalancedTransaction`] — debits != credits
//! - [`InsuranceCoreError::InvalidJournalEntry`] — negative amounts, both/neither non-zero
//!   (carries a [`JournalEntryViolation`] sub-enum naming the specific violation)
//! - [`InsuranceCoreError::EmptySource`] / [`InsuranceCoreError::SourceTooLong`] —
//!   source field validation
//! - [`InsuranceCoreError::AccountNotFound`] — unknown account codes
//! - [`InsuranceCoreError::AccountInactive`] — inactive account codes
//! - [`InsuranceCoreError::Database`] — connection or SQL errors

use chrono::{NaiveDate, Utc};
use deadpool_postgres::Pool;
use rust_decimal::Decimal;
use std::fmt::Write;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::chart_of_accounts::ChartOfAccounts;
use crate::{InsuranceCoreError, JournalEntry, JournalEntryViolation, Transaction};

/// Max transactions per header-INSERT chunk.
/// 8 params/row, PG limit ~65535 → 8191 max. Use 5000 for safety.
const TXN_HEADER_CHUNK_SIZE: usize = 5000;

/// Max journal entries per entry-INSERT chunk.
/// 5 params/row, PG limit ~65535 → 13107 max. Use 10000 for safety.
const ENTRY_CHUNK_SIZE: usize = 10_000;

/// What callers provide to create a transaction.
///
/// The `id` and `transaction_date` fields are assigned automatically during posting —
/// callers only need to supply the business-relevant fields.
pub struct TransactionRequest {
    /// Optional link to a projection run. `None` for ad-hoc or manual transactions.
    pub projection_run_id: Option<Uuid>,
    /// The policy this transaction belongs to. `None` for block-aggregate transactions.
    pub policy_id: Option<Uuid>,
    /// The block this transaction belongs to.
    pub block_id: Uuid,
    /// The business date this transaction applies to (e.g., month-end valuation date).
    pub projection_date: NaiveDate,
    /// Short identifier for the code path that generated the transaction (e.g.,
    /// `"premium_calculation"`, `"claim_payment"`). Max 100 characters.
    pub source: String,
    /// Optional free-text description of the transaction.
    pub description: Option<String>,
    /// The journal entry lines. Must contain at least 2 entries that balance.
    pub entries: Vec<JournalEntryRequest>,
}

/// A single debit or credit line within a [`TransactionRequest`].
///
/// Exactly one of `debit` or `credit` must be non-zero. The `account_code` is
/// resolved to a UUID via the [`ChartOfAccounts`] during validation.
pub struct JournalEntryRequest {
    /// Account code to post to (e.g., `"A1010"`). Resolved to a UUID during validation.
    pub account_code: String,
    /// Debit amount. Must be >= 0; set to `Decimal::ZERO` if this is a credit entry.
    pub debit: Decimal,
    /// Credit amount. Must be >= 0; set to `Decimal::ZERO` if this is a debit entry.
    pub credit: Decimal,
    /// Optional description for this specific line item.
    pub description: Option<String>,
}

/// The result of successfully posting a transaction to the database.
///
/// Contains the fully-populated [`Transaction`] header (with assigned UUID and
/// timestamp) and all [`JournalEntry`] records (with DB-assigned `BIGSERIAL` IDs).
pub struct PostedTransaction {
    /// The transaction header as persisted.
    pub transaction: Transaction,
    /// The journal entry lines, each with its DB-assigned `id`.
    pub entries: Vec<JournalEntry>,
}

/// An entry that has passed validation and had its account code resolved to a UUID.
#[derive(Debug)]
pub(crate) struct ResolvedEntry {
    pub account_id: Uuid,
    pub debit: Decimal,
    pub credit: Decimal,
    pub description: Option<String>,
}

/// Validates and posts double-entry transactions to PostgreSQL.
///
/// The processor is stateless beyond its connection pool — all account data is
/// provided via the [`ChartOfAccounts`] reference passed to each call. This
/// makes it safe to share across threads behind an `Arc`.
pub struct TransactionProcessor {
    pool: Pool,
}

impl TransactionProcessor {
    /// Create a new processor backed by the given connection pool.
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// Validate and post a transaction atomically.
    ///
    /// 1. Runs sync validation (balance, entry rules, account resolution)
    /// 2. Assigns a UUID and timestamp
    /// 3. INSERTs the transaction and journal entries inside a DB transaction
    /// 4. Returns the posted transaction with DB-assigned entry IDs
    pub async fn post_transaction(
        &self,
        request: &TransactionRequest,
        chart: &ChartOfAccounts,
    ) -> Result<PostedTransaction, InsuranceCoreError> {
        let resolved = validate_transaction_request(request, chart)?;

        let txn_id = Uuid::new_v4();
        let txn_date = Utc::now();

        let mut client = self
            .pool
            .get()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        let db_txn = client
            .transaction()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        db_txn
            .execute(
                "INSERT INTO transactions (id, projection_run_id, policy_id, block_id, projection_date, transaction_date, source, description) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[
                    &txn_id,
                    &request.projection_run_id,
                    &request.policy_id,
                    &request.block_id,
                    &request.projection_date,
                    &txn_date,
                    &request.source,
                    &request.description,
                ],
            )
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        let mut posted_entries = Vec::with_capacity(resolved.len());
        let entry_sql = build_entry_insert_sql(resolved.len());
        let mut entry_params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(resolved.len() * 5);
        for entry in &resolved {
            entry_params.push(&txn_id);
            entry_params.push(&entry.account_id);
            entry_params.push(&entry.debit);
            entry_params.push(&entry.credit);
            entry_params.push(&entry.description);
        }
        let rows = db_txn
            .query(&*entry_sql, &entry_params)
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        for (row, entry) in rows.iter().zip(resolved) {
            let entry_id: i64 = row.get(0);
            posted_entries.push(JournalEntry {
                id: entry_id,
                transaction_id: txn_id,
                account_id: entry.account_id,
                debit: entry.debit,
                credit: entry.credit,
                description: entry.description,
            });
        }

        db_txn
            .commit()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        let transaction = Transaction {
            id: txn_id,
            projection_run_id: request.projection_run_id,
            policy_id: request.policy_id,
            block_id: Some(request.block_id),
            projection_date: request.projection_date,
            transaction_date: txn_date,
            source: request.source.clone(),
            description: request.description.clone(),
        };

        Ok(PostedTransaction {
            transaction,
            entries: posted_entries,
        })
    }

    /// Validate and post a batch of transactions atomically.
    ///
    /// All requests are validated in-memory first. If any request fails
    /// validation, the entire batch is rejected with the first error.
    /// All valid transactions are then inserted in a single PostgreSQL
    /// transaction using multi-row INSERTs for maximum throughput.
    ///
    /// Returns `Vec<PostedTransaction>` in the same order as the input
    /// requests, with DB-assigned entry IDs populated.
    pub async fn post_transactions_batch(
        &self,
        requests: &[TransactionRequest],
        chart: &ChartOfAccounts,
    ) -> Result<Vec<PostedTransaction>, InsuranceCoreError> {
        if requests.is_empty() {
            return Ok(vec![]);
        }

        // Phase 1: Validate all requests (sync, no DB)
        let mut all_resolved: Vec<Vec<ResolvedEntry>> = Vec::with_capacity(requests.len());
        for request in requests {
            all_resolved.push(validate_transaction_request(request, chart)?);
        }

        self.post_validated_batch(requests, &all_resolved).await
    }

    /// Post a batch of pre-validated transaction requests whose entries have
    /// already been resolved against the chart of accounts.
    pub(crate) async fn post_validated_batch(
        &self,
        requests: &[TransactionRequest],
        resolved_per_request: &[Vec<ResolvedEntry>],
    ) -> Result<Vec<PostedTransaction>, InsuranceCoreError> {
        if requests.is_empty() {
            return Ok(vec![]);
        }
        debug_assert_eq!(requests.len(), resolved_per_request.len());

        let txn_date = Utc::now();
        let txn_ids: Vec<Uuid> = (0..requests.len()).map(|_| Uuid::new_v4()).collect();

        // Phase 2: Get connection, begin DB transaction
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;
        let db_txn = client
            .transaction()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        // Phase 3: Insert transaction headers in chunks (borrowing params directly — zero Box::new)
        for chunk_start in (0..requests.len()).step_by(TXN_HEADER_CHUNK_SIZE) {
            let chunk_end = (chunk_start + TXN_HEADER_CHUNK_SIZE).min(requests.len());
            let chunk_size = chunk_end - chunk_start;

            let sql = build_header_insert_sql(chunk_size);
            let mut param_refs: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(chunk_size * 8);

            for i in chunk_start..chunk_end {
                let request = &requests[i];
                param_refs.push(&txn_ids[i]);
                param_refs.push(&request.projection_run_id);
                param_refs.push(&request.policy_id);
                param_refs.push(&request.block_id);
                param_refs.push(&request.projection_date);
                param_refs.push(&txn_date);
                param_refs.push(&request.source);
                param_refs.push(&request.description);
            }

            db_txn
                .execute(&*sql, &param_refs)
                .await
                .map_err(|e| InsuranceCoreError::Database(e.into()))?;
        }

        // Phase 4: Build borrowed entry position map and insert entries in chunks
        struct EntryPosition {
            txn_index: usize,
            entry_index: usize,
        }

        let total_entries: usize = resolved_per_request.iter().map(Vec::len).sum();
        let mut entry_data: Vec<(EntryPosition, &Uuid, &ResolvedEntry)> =
            Vec::with_capacity(total_entries);

        for (txn_idx, (txn_id, resolved)) in
            txn_ids.iter().zip(resolved_per_request.iter()).enumerate()
        {
            for (entry_idx, entry) in resolved.iter().enumerate() {
                entry_data.push((
                    EntryPosition {
                        txn_index: txn_idx,
                        entry_index: entry_idx,
                    },
                    txn_id,
                    entry,
                ));
            }
        }

        // Pre-allocate result storage for entry IDs
        let mut posted_entry_ids: Vec<Vec<i64>> = resolved_per_request
            .iter()
            .map(|entries| vec![0i64; entries.len()])
            .collect();

        for chunk_start in (0..entry_data.len()).step_by(ENTRY_CHUNK_SIZE) {
            let chunk_end = (chunk_start + ENTRY_CHUNK_SIZE).min(entry_data.len());
            let chunk = &entry_data[chunk_start..chunk_end];
            let chunk_size = chunk.len();

            let sql = build_entry_insert_sql(chunk_size);
            let mut param_refs: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(chunk_size * 5);

            for (_, txn_id, entry) in chunk {
                param_refs.push(*txn_id);
                param_refs.push(&entry.account_id);
                param_refs.push(&entry.debit);
                param_refs.push(&entry.credit);
                param_refs.push(&entry.description);
            }

            let rows = db_txn
                .query(&*sql, &param_refs)
                .await
                .map_err(|e| InsuranceCoreError::Database(e.into()))?;

            for (row, (pos, ..)) in rows.iter().zip(chunk.iter()) {
                let entry_id: i64 = row.get(0);
                posted_entry_ids[pos.txn_index][pos.entry_index] = entry_id;
            }
        }

        // Phase 5: Commit
        db_txn
            .commit()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        // Phase 6: Build results
        let mut results = Vec::with_capacity(requests.len());
        for (i, request) in requests.iter().enumerate() {
            let txn_id = txn_ids[i];
            let resolved = &resolved_per_request[i];
            let entries: Vec<JournalEntry> = resolved
                .iter()
                .enumerate()
                .map(|(j, entry)| JournalEntry {
                    id: posted_entry_ids[i][j],
                    transaction_id: txn_id,
                    account_id: entry.account_id,
                    debit: entry.debit,
                    credit: entry.credit,
                    description: entry.description.clone(),
                })
                .collect();

            results.push(PostedTransaction {
                transaction: Transaction {
                    id: txn_id,
                    projection_run_id: request.projection_run_id,
                    policy_id: request.policy_id,
                    block_id: Some(request.block_id),
                    projection_date: request.projection_date,
                    transaction_date: txn_date,
                    source: request.source.clone(),
                    description: request.description.clone(),
                },
                entries,
            });
        }

        Ok(results)
    }
}

/// Build a multi-row INSERT statement for transaction headers.
///
/// Produces: `INSERT INTO transactions (...) VALUES ($1,...,$8), ($9,...,$16), ...`
fn build_header_insert_sql(count: usize) -> String {
    let mut sql = String::with_capacity(140 + count * 48);
    sql.push_str(
        "INSERT INTO transactions \
         (id, projection_run_id, policy_id, block_id, \
          projection_date, transaction_date, source, description) VALUES ",
    );
    for i in 0..count {
        if i > 0 {
            sql.push_str(", ");
        }
        let b = i * 8;
        write!(
            sql,
            "(${}, ${}, ${}, ${}, ${}, ${}, ${}, ${})",
            b + 1,
            b + 2,
            b + 3,
            b + 4,
            b + 5,
            b + 6,
            b + 7,
            b + 8
        )
        .unwrap();
    }
    sql
}

/// Build a multi-row INSERT statement for journal entries with RETURNING.
///
/// Produces: `INSERT INTO journal_entries (...) VALUES ($1,...,$5), ... RETURNING id`
fn build_entry_insert_sql(count: usize) -> String {
    let mut sql = String::with_capacity(110 + count * 32);
    sql.push_str(
        "INSERT INTO journal_entries \
         (transaction_id, account_id, debit, credit, description) VALUES ",
    );
    for i in 0..count {
        if i > 0 {
            sql.push_str(", ");
        }
        let b = i * 5;
        write!(
            sql,
            "(${}, ${}, ${}, ${}, ${})",
            b + 1,
            b + 2,
            b + 3,
            b + 4,
            b + 5
        )
        .unwrap();
    }
    sql.push_str(" RETURNING id");
    sql
}

/// Validate a transaction request and resolve account codes to UUIDs.
///
/// Checks performed:
/// - Source is non-empty and <= 100 characters
/// - At least 2 journal entries
/// - Each entry has exactly one of debit/credit non-zero, both non-negative
/// - All account codes exist and are active in the chart of accounts
/// - Total debits == total credits
pub(crate) fn validate_transaction_request(
    request: &TransactionRequest,
    chart: &ChartOfAccounts,
) -> Result<Vec<ResolvedEntry>, InsuranceCoreError> {
    validate_source(&request.source)?;

    if request.entries.len() < 2 {
        return Err(InsuranceCoreError::InsufficientEntries {
            count: request.entries.len(),
        });
    }

    let mut resolved = Vec::with_capacity(request.entries.len());
    for (i, entry) in request.entries.iter().enumerate() {
        validate_entry(entry, i)?;

        let account = chart.get_by_code(&entry.account_code).ok_or_else(|| {
            InsuranceCoreError::AccountNotFound {
                code: entry.account_code.clone(),
            }
        })?;

        if !account.is_active {
            return Err(InsuranceCoreError::AccountInactive {
                code: entry.account_code.clone(),
            });
        }

        resolved.push(ResolvedEntry {
            account_id: account.id,
            debit: entry.debit,
            credit: entry.credit,
            description: entry.description.clone(),
        });
    }

    validate_balance(&resolved)?;

    Ok(resolved)
}

const SOURCE_MAX_LEN: usize = 100;

/// Check that the source field is non-empty and within length limits.
fn validate_source(source: &str) -> Result<(), InsuranceCoreError> {
    if source.is_empty() {
        return Err(InsuranceCoreError::EmptySource);
    }
    if source.len() > SOURCE_MAX_LEN {
        return Err(InsuranceCoreError::SourceTooLong {
            length: source.len(),
            max: SOURCE_MAX_LEN,
        });
    }
    Ok(())
}

/// Validate a single journal entry:
/// - Both debit and credit must be non-negative
/// - Exactly one of debit or credit must be non-zero
fn validate_entry(entry: &JournalEntryRequest, index: usize) -> Result<(), InsuranceCoreError> {
    if entry.debit < Decimal::ZERO {
        return Err(InsuranceCoreError::InvalidJournalEntry {
            index,
            kind: JournalEntryViolation::NegativeDebit { debit: entry.debit },
        });
    }
    if entry.credit < Decimal::ZERO {
        return Err(InsuranceCoreError::InvalidJournalEntry {
            index,
            kind: JournalEntryViolation::NegativeCredit {
                credit: entry.credit,
            },
        });
    }
    if entry.debit > Decimal::ZERO && entry.credit > Decimal::ZERO {
        return Err(InsuranceCoreError::InvalidJournalEntry {
            index,
            kind: JournalEntryViolation::BothNonZero {
                debit: entry.debit,
                credit: entry.credit,
            },
        });
    }
    if entry.debit.is_zero() && entry.credit.is_zero() {
        return Err(InsuranceCoreError::InvalidJournalEntry {
            index,
            kind: JournalEntryViolation::BothZero,
        });
    }
    Ok(())
}

/// Validate that total debits equal total credits.
fn validate_balance(entries: &[ResolvedEntry]) -> Result<(), InsuranceCoreError> {
    let total_debits: Decimal = entries.iter().map(|e| e.debit).sum();
    let total_credits: Decimal = entries.iter().map(|e| e.credit).sum();
    if total_debits != total_credits {
        return Err(InsuranceCoreError::UnbalancedTransaction {
            debits: total_debits,
            credits: total_credits,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart_of_accounts::ChartOfAccounts;
    use crate::{Account, AccountType};
    use chrono::Utc;

    fn test_chart() -> ChartOfAccounts {
        let now = Utc::now();
        let accounts = vec![
            Account {
                id: Uuid::new_v4(),
                account_code: "A1010".to_string(),
                description: "Cash".to_string(),
                account_type: AccountType::Asset,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: Uuid::new_v4(),
                account_code: "R4010".to_string(),
                description: "Premium Revenue".to_string(),
                account_type: AccountType::Revenue,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: Uuid::new_v4(),
                account_code: "A1020".to_string(),
                description: "Investments".to_string(),
                account_type: AccountType::Asset,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: Uuid::new_v4(),
                account_code: "INACTIVE".to_string(),
                description: "Inactive account".to_string(),
                account_type: AccountType::Asset,
                is_active: false,
                created_at: now,
                updated_at: now,
            },
        ];
        ChartOfAccounts::from_accounts(accounts)
    }

    fn valid_request() -> TransactionRequest {
        TransactionRequest {
            projection_run_id: None,
            policy_id: Some(Uuid::new_v4()),
            block_id: Uuid::new_v4(),
            projection_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            source: "test_source".to_string(),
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
                    credit: Decimal::from(100),
                    description: None,
                },
            ],
        }
    }

    #[test]
    fn test_validate_balanced_transaction() {
        let chart = test_chart();
        let request = valid_request();
        let resolved = validate_transaction_request(&request, &chart).unwrap();
        assert_eq!(resolved.len(), 2);
    }

    #[test]
    fn test_validate_unbalanced_transaction() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries[1].credit = Decimal::from(99);

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        match err {
            InsuranceCoreError::UnbalancedTransaction { debits, credits } => {
                assert_eq!(debits, Decimal::from(100));
                assert_eq!(credits, Decimal::from(99));
            }
            other => panic!("Expected UnbalancedTransaction, got: {other}"),
        }
    }

    #[test]
    fn test_validate_empty_entries() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries.clear();

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(err, InsuranceCoreError::InsufficientEntries { count: 0 }),
            "Expected InsufficientEntries {{ count: 0 }}, got: {err}"
        );
    }

    #[test]
    fn test_validate_single_entry() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries.truncate(1);

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(err, InsuranceCoreError::InsufficientEntries { count: 1 }),
            "Expected InsufficientEntries {{ count: 1 }}, got: {err}"
        );
    }

    #[test]
    fn test_validate_both_debit_and_credit() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries[0].credit = Decimal::from(50);

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(
                err,
                InsuranceCoreError::InvalidJournalEntry {
                    index: 0,
                    kind: JournalEntryViolation::BothNonZero { .. },
                }
            ),
            "Expected InvalidJournalEntry::BothNonZero at index 0, got: {err}"
        );
    }

    #[test]
    fn test_validate_neither_debit_nor_credit() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries[0].debit = Decimal::ZERO;

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(
                err,
                InsuranceCoreError::InvalidJournalEntry {
                    index: 0,
                    kind: JournalEntryViolation::BothZero,
                }
            ),
            "Expected InvalidJournalEntry::BothZero at index 0, got: {err}"
        );
    }

    #[test]
    fn test_validate_negative_amounts() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries[0].debit = Decimal::from(-100);

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(
                err,
                InsuranceCoreError::InvalidJournalEntry {
                    index: 0,
                    kind: JournalEntryViolation::NegativeDebit { .. },
                }
            ),
            "Expected InvalidJournalEntry::NegativeDebit at index 0, got: {err}"
        );
    }

    #[test]
    fn test_validate_unknown_account() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries[0].account_code = "ZZZZZ".to_string();

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(err, InsuranceCoreError::AccountNotFound { ref code } if code == "ZZZZZ"),
            "Expected AccountNotFound {{ code: \"ZZZZZ\" }}, got: {err}"
        );
    }

    #[test]
    fn test_validate_inactive_account() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries[0].account_code = "INACTIVE".to_string();

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(err, InsuranceCoreError::AccountInactive { ref code } if code == "INACTIVE"),
            "Expected AccountInactive {{ code: \"INACTIVE\" }}, got: {err}"
        );
    }

    #[test]
    fn test_validate_source_too_long() {
        let chart = test_chart();
        let mut request = valid_request();
        request.source = "x".repeat(101);

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        match err {
            InsuranceCoreError::SourceTooLong { length, max } => {
                assert_eq!(length, 101);
                assert_eq!(max, 100);
            }
            other => panic!("Expected SourceTooLong, got: {other}"),
        }
    }

    #[test]
    fn test_validate_empty_source() {
        let chart = test_chart();
        let mut request = valid_request();
        request.source = String::new();

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(err, InsuranceCoreError::EmptySource),
            "Expected EmptySource, got: {err}"
        );
    }

    #[test]
    fn test_premium_collection_resolves_correctly() {
        let chart = test_chart();
        let request = TransactionRequest {
            projection_run_id: None,
            policy_id: Some(Uuid::new_v4()),
            block_id: Uuid::new_v4(),
            projection_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            source: "premium_collection".to_string(),
            description: Some("Monthly premium".to_string()),
            entries: vec![
                JournalEntryRequest {
                    account_code: "A1010".to_string(),
                    debit: Decimal::from(500),
                    credit: Decimal::ZERO,
                    description: Some("Cash receipt".to_string()),
                },
                JournalEntryRequest {
                    account_code: "R4010".to_string(),
                    debit: Decimal::ZERO,
                    credit: Decimal::from(500),
                    description: Some("Premium earned".to_string()),
                },
            ],
        };

        let resolved = validate_transaction_request(&request, &chart).unwrap();
        assert_eq!(resolved.len(), 2);

        let cash_account = chart.get_by_code("A1010").unwrap();
        let revenue_account = chart.get_by_code("R4010").unwrap();

        assert_eq!(resolved[0].account_id, cash_account.id);
        assert_eq!(resolved[0].debit, Decimal::from(500));
        assert_eq!(resolved[0].credit, Decimal::ZERO);
        assert_eq!(resolved[0].description.as_deref(), Some("Cash receipt"));

        assert_eq!(resolved[1].account_id, revenue_account.id);
        assert_eq!(resolved[1].debit, Decimal::ZERO);
        assert_eq!(resolved[1].credit, Decimal::from(500));
        assert_eq!(resolved[1].description.as_deref(), Some("Premium earned"));
    }

    #[test]
    fn test_validate_multi_leg_balanced() {
        let chart = test_chart();
        let request = TransactionRequest {
            projection_run_id: None,
            policy_id: Some(Uuid::new_v4()),
            block_id: Uuid::new_v4(),
            projection_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            source: "investment_split".to_string(),
            description: None,
            entries: vec![
                JournalEntryRequest {
                    account_code: "A1010".to_string(),
                    debit: Decimal::from(300),
                    credit: Decimal::ZERO,
                    description: None,
                },
                JournalEntryRequest {
                    account_code: "A1020".to_string(),
                    debit: Decimal::from(200),
                    credit: Decimal::ZERO,
                    description: None,
                },
                JournalEntryRequest {
                    account_code: "R4010".to_string(),
                    debit: Decimal::ZERO,
                    credit: Decimal::from(500),
                    description: None,
                },
            ],
        };

        let resolved = validate_transaction_request(&request, &chart).unwrap();
        assert_eq!(resolved.len(), 3);
    }

    #[test]
    fn test_validate_multi_leg_unbalanced() {
        let chart = test_chart();
        let request = TransactionRequest {
            projection_run_id: None,
            policy_id: Some(Uuid::new_v4()),
            block_id: Uuid::new_v4(),
            projection_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            source: "investment_split".to_string(),
            description: None,
            entries: vec![
                JournalEntryRequest {
                    account_code: "A1010".to_string(),
                    debit: Decimal::from(300),
                    credit: Decimal::ZERO,
                    description: None,
                },
                JournalEntryRequest {
                    account_code: "A1020".to_string(),
                    debit: Decimal::from(200),
                    credit: Decimal::ZERO,
                    description: None,
                },
                JournalEntryRequest {
                    account_code: "R4010".to_string(),
                    debit: Decimal::ZERO,
                    credit: Decimal::from(499),
                    description: None,
                },
            ],
        };

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        match err {
            InsuranceCoreError::UnbalancedTransaction { debits, credits } => {
                assert_eq!(debits, Decimal::from(500));
                assert_eq!(credits, Decimal::from(499));
            }
            other => panic!("Expected UnbalancedTransaction, got: {other}"),
        }
    }

    #[test]
    fn test_validate_negative_credit() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries[1].credit = Decimal::from(-100);

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(
                err,
                InsuranceCoreError::InvalidJournalEntry {
                    index: 1,
                    kind: JournalEntryViolation::NegativeCredit { .. },
                }
            ),
            "Expected InvalidJournalEntry::NegativeCredit at index 1, got: {err}"
        );
    }

    #[test]
    fn test_validate_source_exactly_100_chars() {
        let chart = test_chart();
        let mut request = valid_request();
        request.source = "x".repeat(100);

        let resolved = validate_transaction_request(&request, &chart);
        assert!(resolved.is_ok(), "100-char source should be accepted");
    }

    #[test]
    fn test_account_not_found_error_contains_code() {
        let chart = test_chart();
        let mut request = valid_request();
        request.entries[0].account_code = "ZZZZZ".to_string();

        let err = validate_transaction_request(&request, &chart).unwrap_err();
        assert!(
            matches!(err, InsuranceCoreError::AccountNotFound { ref code } if code == "ZZZZZ"),
            "Expected AccountNotFound with code ZZZZZ, got: {err}"
        );
    }

    #[test]
    fn test_build_header_insert_sql_single() {
        let sql = build_header_insert_sql(1);
        assert!(sql.starts_with("INSERT INTO transactions"));
        assert!(sql.contains("($1, $2, $3, $4, $5, $6, $7, $8)"));
        assert!(!sql.contains("$9"));
    }

    #[test]
    fn test_build_header_insert_sql_multiple() {
        let sql = build_header_insert_sql(3);
        assert!(sql.contains("($1, $2, $3, $4, $5, $6, $7, $8)"));
        assert!(sql.contains("($9, $10, $11, $12, $13, $14, $15, $16)"));
        assert!(sql.contains("($17, $18, $19, $20, $21, $22, $23, $24)"));
        assert!(!sql.contains("$25"));
    }

    #[test]
    fn test_build_entry_insert_sql_single() {
        let sql = build_entry_insert_sql(1);
        assert!(sql.starts_with("INSERT INTO journal_entries"));
        assert!(sql.contains("($1, $2, $3, $4, $5)"));
        assert!(sql.ends_with(" RETURNING id"));
        assert!(!sql.contains("$6"));
    }

    #[test]
    fn test_build_entry_insert_sql_multiple() {
        let sql = build_entry_insert_sql(2);
        assert!(sql.contains("($1, $2, $3, $4, $5)"));
        assert!(sql.contains("($6, $7, $8, $9, $10)"));
        assert!(sql.ends_with(" RETURNING id"));
    }
}
