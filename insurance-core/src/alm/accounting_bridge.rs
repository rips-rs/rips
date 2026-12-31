//! ALM Accounting Bridge — connects ALM results to the double-entry ledger.
//!
//! Orchestrates the generate → validate → post pipeline:
//!
//! 1. **Prepare** (sync, no DB): Generate `TransactionRequest` records from
//!    `AlmRunResult` and validate each one against the `ChartOfAccounts`.
//! 2. **Post** (async): Batch-insert prepared transactions via `TransactionProcessor`.
//!
//! The `prepare_transactions` step is fully in-memory, making it usable in
//! demos and benchmarks without a PostgreSQL connection.
//!
//! Posting and validation are delegated to [`AccountingBridge`] — this module
//! only retains the ALM-specific transaction generation logic.

use std::collections::HashMap;

use chrono::NaiveDate;
use thiserror::Error;
use uuid::Uuid;

use actuarial_math::integration::transaction_generator::ExtensibleAccountMappings;

use crate::chart_of_accounts::ChartOfAccounts;
use crate::projection_accounting_bridge::{
    AccountingBridgeError, PreparedTransactions, validate_and_summarize,
};
use crate::projection_helpers::ProjectionError;
use crate::transaction_processor::TransactionRequest;

use super::transaction_generator::{AlmTransactionConfig, generate_alm_transactions};
use super::types::AlmRunResult;

/// Unified error type for the ALM accounting pipeline.
#[derive(Error, Debug)]
pub enum AlmAccountingError {
    #[error("Transaction generation failed: {0}")]
    Generation(#[from] ProjectionError),

    #[error("Unmapped block_id '{block_id}': missing entry in AlmAccountingConfig::block_uuid_map")]
    UnmappedBlockId { block_id: String },

    #[error("Account not found for UUID {account_id}")]
    AccountNotFound { account_id: Uuid },

    #[error("Transaction validation failed: {source}")]
    Validation {
        #[source]
        source: crate::InsuranceCoreError,
    },

    #[error("Transaction posting failed: {source}")]
    Posting {
        #[source]
        source: crate::InsuranceCoreError,
    },
}

impl From<AccountingBridgeError> for AlmAccountingError {
    fn from(err: AccountingBridgeError) -> Self {
        match err {
            AccountingBridgeError::AccountNotFound { account_id } => {
                AlmAccountingError::AccountNotFound { account_id }
            }
            AccountingBridgeError::Validation { source } => {
                AlmAccountingError::Validation { source }
            }
            AccountingBridgeError::Posting { source } => AlmAccountingError::Posting { source },
        }
    }
}

/// Configuration for the ALM → accounting pipeline.
pub struct AlmAccountingConfig {
    /// Projection run ID to tag all generated transactions with.
    pub projection_run_id: Uuid,
    /// Start date of the projection (month 0 maps to this date).
    pub projection_start_date: NaiveDate,
    /// Account mappings for converting cash flows to journal entries.
    pub account_mappings: ExtensibleAccountMappings,
    /// Map from block_id (String) → block UUID for DB foreign keys.
    pub block_uuid_map: HashMap<String, Uuid>,
}

/// Standalone prepare function that works without a `TransactionProcessor`.
///
/// This is the core sync logic: generate transactions from ALM results,
/// validate each one against the chart of accounts, and return them ready
/// for posting (or inspection in demos/tests).
pub fn prepare_transactions_with_chart(
    run_result: &AlmRunResult,
    config: &AlmAccountingConfig,
    chart: &ChartOfAccounts,
) -> Result<PreparedTransactions, AlmAccountingError> {
    let mut all_requests: Vec<TransactionRequest> = Vec::new();

    for (block_id, monthly_results) in &run_result.block_results {
        let block_uuid = config
            .block_uuid_map
            .get(block_id)
            .copied()
            .ok_or_else(|| AlmAccountingError::UnmappedBlockId {
                block_id: block_id.clone(),
            })?;

        let txn_config = AlmTransactionConfig {
            account_mappings: config.account_mappings.clone(),
            projection_run_id: Some(config.projection_run_id),
            block_id: block_uuid,
            projection_start_date: config.projection_start_date,
        };

        let requests = generate_alm_transactions(monthly_results, &txn_config, chart)?;
        all_requests.extend(requests);
    }

    // Delegate validation and summarization to the shared function
    Ok(validate_and_summarize(all_requests, chart)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::types::{AlmRunResult, AssetPortfolio, BlockCashFlows, MonthlyBlockResult};
    use crate::{Account, AccountType};
    use actuarial_math::product::CashFlowCategory;
    use chrono::Utc;
    use rust_decimal::Decimal;
    use std::time::Duration;

    fn test_chart() -> ChartOfAccounts {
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
                id: Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap(),
                account_code: "R4010".to_string(),
                description: "Premium Revenue".to_string(),
                account_type: AccountType::Revenue,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap(),
                account_code: "X5010".to_string(),
                description: "Death Claims".to_string(),
                account_type: AccountType::Expense,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: Uuid::parse_str("00000000-0000-0000-0000-000000000004").unwrap(),
                account_code: "X5060".to_string(),
                description: "Surrender Benefits Paid".to_string(),
                account_type: AccountType::Expense,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
            Account {
                id: Uuid::parse_str("00000000-0000-0000-0000-000000000005").unwrap(),
                account_code: "X5040".to_string(),
                description: "General and Administrative Expense".to_string(),
                account_type: AccountType::Expense,
                is_active: true,
                created_at: now,
                updated_at: now,
            },
        ];
        ChartOfAccounts::from_accounts(accounts)
    }

    fn test_mappings() -> ExtensibleAccountMappings {
        let cash_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let premium_id = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let death_id = Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap();
        let surrender_id = Uuid::parse_str("00000000-0000-0000-0000-000000000004").unwrap();
        let expense_id = Uuid::parse_str("00000000-0000-0000-0000-000000000005").unwrap();

        ExtensibleAccountMappings::new(cash_id)
            .with_mapping(CashFlowCategory::PremiumReceived, premium_id)
            .with_mapping(CashFlowCategory::DeathClaim, death_id)
            .with_mapping(CashFlowCategory::SurrenderBenefit, surrender_id)
            .with_mapping(
                CashFlowCategory::Custom("block_overhead".to_string()),
                expense_id,
            )
    }

    fn make_monthly_result(
        month: u32,
        premiums: f64,
        claims: f64,
        surrenders: f64,
        expenses: f64,
    ) -> MonthlyBlockResult {
        MonthlyBlockResult {
            reserve_movements: Default::default(),
            by_product: Default::default(),
            month,
            credited_rate: 0.04,
            earned_rate: 0.045,
            cash_flows: BlockCashFlows {
                premiums_received: premiums,
                death_claims_paid: claims,
                surrender_benefits_paid: surrenders,
                maturity_benefits_paid: 0.0,
                expenses_paid: expenses,
                policy_charges_deducted: 0.0,
                acquisition_expense: 0.0,
                maintenance_expense: 0.0,
                net_cash_flow: premiums - claims - surrenders - expenses,
                items: Default::default(),
            },
            ending_asset_portfolio: AssetPortfolio::new(1_000_000.0),
            total_account_value: 500_000.0,
            total_reserves: HashMap::new(),
            total_policy_loans: 0.0,
            policy_count: 10,
            total_eom_inforce: 10.0,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        }
    }

    fn make_alm_result(blocks: Vec<(&str, Vec<MonthlyBlockResult>)>) -> AlmRunResult {
        let mut block_results = HashMap::new();
        for (id, results) in blocks {
            block_results.insert(id.to_string(), results);
        }
        AlmRunResult {
            block_results,
            elapsed: Duration::from_millis(100),
            reconcile_elapsed: Duration::ZERO,
            reserve_elapsed: Duration::ZERO,
            reserve_timing_split: Default::default(),
            block_month_elapsed: Duration::ZERO,
            liability_step_elapsed: Duration::ZERO,
            assurance_capture_elapsed: Duration::ZERO,
            reconciliation_elapsed: Duration::ZERO,
            diagnostics: Vec::new(),
            diagnostic_summary: crate::diagnostics::DiagnosticSummary::default(),
            executed_krd_method: None,
            krd_optimization: std::collections::BTreeMap::new(),
            hedge_summary: std::collections::BTreeMap::new(),
            reinsurance_summary: std::collections::BTreeMap::new(),
            population_observations: Vec::new(),
            population_verification: None,
            contract_value_observations: Vec::new(),
            contract_value_verification: None,
            reinsurance_observations: Vec::new(),
            reinsurance_verification: None,
            reserve_coverage_verification: None,
            asset_verification: None,
            gpu_routing: None,
            gpu_routing_unavailable: false,
            assurance_timing: Default::default(),
            monthly_diagnostic_counts: Default::default(),
            audit_expected_reserve_units: Vec::new(),
            audit_produced_reserve_observations: Vec::new(),
        }
    }

    fn make_config() -> AlmAccountingConfig {
        let mut block_uuid_map = HashMap::new();
        block_uuid_map.insert("block_0".to_string(), Uuid::new_v4());
        block_uuid_map.insert("block_1".to_string(), Uuid::new_v4());

        AlmAccountingConfig {
            projection_run_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            account_mappings: test_mappings(),
            block_uuid_map,
        }
    }

    #[test]
    fn prepare_transactions_produces_correct_count() {
        let chart = test_chart();
        let alm_result = make_alm_result(vec![
            (
                "block_0",
                vec![
                    make_monthly_result(0, 5000.0, 500.0, 200.0, 100.0),
                    make_monthly_result(1, 5000.0, 300.0, 0.0, 100.0),
                ],
            ),
            (
                "block_1",
                vec![make_monthly_result(0, 3000.0, 100.0, 0.0, 50.0)],
            ),
        ]);
        let config = make_config();

        let prepared = prepare_transactions_with_chart(&alm_result, &config, &chart).unwrap();

        // block_0: 2 months with non-zero CFs → 2 txns
        // block_1: 1 month with non-zero CFs → 1 txn
        assert_eq!(prepared.requests.len(), 3);
        assert_eq!(prepared.block_count, 2);
    }

    #[test]
    fn all_transactions_pass_validation() {
        let chart = test_chart();
        let alm_result = make_alm_result(vec![(
            "block_0",
            vec![
                make_monthly_result(0, 5000.0, 500.0, 200.0, 100.0),
                make_monthly_result(1, 4000.0, 600.0, 100.0, 80.0),
                make_monthly_result(2, 3500.0, 400.0, 50.0, 70.0),
            ],
        )]);
        let config = make_config();

        let prepared = prepare_transactions_with_chart(&alm_result, &config, &chart).unwrap();

        // Every transaction must balance (debits == credits)
        for request in &prepared.requests {
            let total_debit: Decimal = request.entries.iter().map(|e| e.debit).sum();
            let total_credit: Decimal = request.entries.iter().map(|e| e.credit).sum();
            assert_eq!(
                total_debit, total_credit,
                "Transaction must balance: debits={} credits={}",
                total_debit, total_credit
            );
        }

        // Summary totals must match individual transaction sums
        let expected_debits: Decimal = prepared
            .requests
            .iter()
            .flat_map(|r| &r.entries)
            .map(|e| e.debit)
            .sum();
        let expected_credits: Decimal = prepared
            .requests
            .iter()
            .flat_map(|r| &r.entries)
            .map(|e| e.credit)
            .sum();
        assert_eq!(prepared.total_debits, expected_debits);
        assert_eq!(prepared.total_credits, expected_credits);
        assert_eq!(prepared.total_debits, prepared.total_credits);
    }

    #[test]
    fn empty_alm_result_produces_empty_prepared() {
        let chart = test_chart();
        let alm_result = make_alm_result(vec![]);
        let config = make_config();

        let prepared = prepare_transactions_with_chart(&alm_result, &config, &chart).unwrap();

        assert!(prepared.requests.is_empty());
        assert_eq!(prepared.block_count, 0);
        assert_eq!(prepared.month_count, 0);
        assert_eq!(prepared.total_debits, Decimal::ZERO);
    }

    #[test]
    fn block_uuid_mapping_resolves() {
        let chart = test_chart();
        let block_uuid = Uuid::new_v4();
        let mut block_uuid_map = HashMap::new();
        block_uuid_map.insert("block_0".to_string(), block_uuid);

        let config = AlmAccountingConfig {
            projection_run_id: Uuid::new_v4(),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            account_mappings: test_mappings(),
            block_uuid_map,
        };

        let alm_result = make_alm_result(vec![(
            "block_0",
            vec![make_monthly_result(0, 1000.0, 100.0, 0.0, 0.0)],
        )]);

        let prepared = prepare_transactions_with_chart(&alm_result, &config, &chart).unwrap();

        // All transactions for block_0 should use the mapped UUID
        for request in &prepared.requests {
            assert_eq!(request.block_id, block_uuid);
        }
    }

    #[test]
    fn zero_cash_flow_blocks_produce_no_transactions() {
        let chart = test_chart();
        let alm_result = make_alm_result(vec![(
            "block_0",
            vec![make_monthly_result(0, 0.0, 0.0, 0.0, 0.0)],
        )]);
        let config = make_config();

        let prepared = prepare_transactions_with_chart(&alm_result, &config, &chart).unwrap();

        assert!(prepared.requests.is_empty());
        assert_eq!(prepared.block_count, 0);
    }

    #[test]
    fn projection_run_id_propagates() {
        let chart = test_chart();
        let config = make_config();
        let run_id = config.projection_run_id;

        let alm_result = make_alm_result(vec![(
            "block_0",
            vec![make_monthly_result(0, 1000.0, 0.0, 0.0, 0.0)],
        )]);

        let prepared = prepare_transactions_with_chart(&alm_result, &config, &chart).unwrap();

        for request in &prepared.requests {
            assert_eq!(request.projection_run_id, Some(run_id));
        }
    }

    #[test]
    fn unmapped_block_id_returns_error_instead_of_random_uuid() {
        let chart = test_chart();
        let config = make_config(); // only maps block_0 and block_1
        let alm_result = make_alm_result(vec![(
            "block_unmapped",
            vec![make_monthly_result(0, 1000.0, 100.0, 0.0, 0.0)],
        )]);

        match prepare_transactions_with_chart(&alm_result, &config, &chart) {
            Err(AlmAccountingError::UnmappedBlockId { block_id }) => {
                assert_eq!(block_id, "block_unmapped");
            }
            Err(other) => panic!("expected UnmappedBlockId, got {other:?}"),
            Ok(_) => panic!("unmapped block_id must fail loudly"),
        }
    }
}
