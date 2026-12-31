//! Database integration tests for `insurance-core`.
//!
//! Exercises the full database round-trip for each major component inside
//! isolated per-test namespaces (`CORE-12`):
//! - **PostgreSQL**: `with_isolated_pg_schema(|pool| async move { ... })`
//!   connects via `TEST_DATABASE_URL` (falling back to `DATABASE_URL` in
//!   `#[ignore]`d runs), creates `CREATE SCHEMA test_<uuid>`, executes the root
//!   `migrations/*.sql` files into that schema, configures
//!   `SET search_path TO test_<uuid>, public` on every pooled connection, and
//!   runs an explicit async `DROP SCHEMA IF EXISTS test_<uuid> CASCADE` teardown
//!   on both success and panic.
//! - **ClickHouse**: `with_isolated_ch_db(|client| async move { ... })` connects
//!   via `TEST_CLICKHOUSE_URL` (falling back to `CLICKHOUSE_URL` in `#[ignore]`d
//!   runs), creates `CREATE DATABASE test_<uuid>`, applies all root
//!   `migrations/clickhouse/*.sql` statements rewritten for `test_<uuid>`, and
//!   runs an explicit async `DROP DATABASE IF EXISTS test_<uuid>` teardown on
//!   both success and panic.
//!
//! All 23 live-DB tests in this file (10 PG-only + 12 CH-only + 1 PG+CH; plus 1
//! CH-only test in `clickhouse_lapse_prevention.rs` = 24 total) remain
//! `#[ignore]`d so `cargo test --workspace` stays green when database ports are
//! closed in CI, while offline unit tests at the bottom of this file exercise
//! the identifier, config-resolution, async panic teardown, and migration SQL
//! helpers on every `cargo test` run.
//!
//! # Running live database tests
//!
//! ```bash
//! cargo test -p insurance-core --test database_integration -- --ignored --nocapture
//! ```

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use uuid::Uuid;

use insurance_core::{
    AccountRequest, AccountType, AccountingBridge, ChartOfAccounts, ClickhouseClient,
    ClickhouseTransaction, JournalEntryRequest, ProjectionRun, TransactionProcessor,
    TransactionRequest,
};

use actuarial_math::integration::transaction_generator::{
    GeneratedJournalEntry, GeneratedTransaction,
};

use common::{unique_account_code, unique_code, with_isolated_ch_db, with_isolated_pg_schema};

// ============================================================================
// Test 1: ChartOfAccounts load from DB (PG-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live PostgreSQL (set TEST_DATABASE_URL or DATABASE_URL)"]
async fn test_chart_of_accounts_load_from_db() {
    with_isolated_pg_schema(|pool| async move {
        let mut chart = ChartOfAccounts::load(pool).await.unwrap();
        chart.initialize_standard_accounts().await.unwrap();

        // The 15 standard accounts (plus migration-seeded accounts) should be present
        assert!(
            chart.len() >= 15,
            "Expected at least 15 accounts, got {}",
            chart.len()
        );

        // Spot-check specific accounts
        let cash = chart.get_by_code("A1010").expect("A1010 should exist");
        assert_eq!(cash.account_type, AccountType::Asset);
        assert_eq!(cash.description, "Cash and Cash Equivalents");

        let premium = chart.get_by_code("R4010").expect("R4010 should exist");
        assert_eq!(premium.account_type, AccountType::Revenue);
        assert_eq!(premium.description, "Premium Revenue");
    })
    .await;
}

// ============================================================================
// Test 2: ChartOfAccounts add and refresh (PG-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live PostgreSQL (set TEST_DATABASE_URL or DATABASE_URL)"]
async fn test_chart_of_accounts_add_and_refresh() {
    with_isolated_pg_schema(|pool| async move {
        let test_code = unique_account_code('R');

        let mut chart = ChartOfAccounts::load(pool.clone()).await.unwrap();
        chart.initialize_standard_accounts().await.unwrap();

        let added = chart
            .add_account(AccountRequest {
                account_code: test_code.clone(),
                description: "Integration test account".to_string(),
                account_type: AccountType::Revenue,
            })
            .await
            .unwrap();

        assert_eq!(added.account_code, test_code);
        assert_eq!(added.account_type, AccountType::Revenue);

        // Immediately available in memory
        assert!(chart.get_by_code(&test_code).is_some());

        // A fresh load from the isolated schema should also see it
        let chart2 = ChartOfAccounts::load(pool).await.unwrap();
        assert!(
            chart2.get_by_code(&test_code).is_some(),
            "New account should be visible in a fresh load"
        );
    })
    .await;
}

// ============================================================================
// Test 4: TransactionProcessor post single (PG-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live PostgreSQL (set TEST_DATABASE_URL or DATABASE_URL)"]
async fn test_transaction_processor_post_single() {
    with_isolated_pg_schema(|pool| async move {
        let mut chart = ChartOfAccounts::load(pool.clone()).await.unwrap();
        chart.initialize_standard_accounts().await.unwrap();

        let block_id = Uuid::new_v4();
        let block_code = unique_code("TXN1");
        {
            let client = pool.get().await.unwrap();
            let now = Utc::now();
            client
                .execute(
                    "INSERT INTO blocks (id, block_code, block_name, is_active, created_at, updated_at) \
                     VALUES ($1, $2, $3, true, $4, $5)",
                    &[&block_id, &block_code, &"Test Block".to_string(), &now, &now],
                )
                .await
                .unwrap();
        }

        let processor = TransactionProcessor::new(pool);
        let request = TransactionRequest {
            projection_run_id: None,
            policy_id: None,
            block_id,
            projection_date: NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
            source: "integration_test".to_string(),
            description: Some("Test single post".to_string()),
            entries: vec![
                JournalEntryRequest {
                    account_code: "A1010".to_string(),
                    debit: Decimal::from(1_000),
                    credit: Decimal::ZERO,
                    description: Some("Cash debit".to_string()),
                },
                JournalEntryRequest {
                    account_code: "R4010".to_string(),
                    debit: Decimal::ZERO,
                    credit: Decimal::from(1_000),
                    description: Some("Premium credit".to_string()),
                },
            ],
        };

        let posted = processor.post_transaction(&request, &chart).await.unwrap();

        assert_eq!(posted.transaction.source, "integration_test");
        assert_eq!(
            posted.transaction.projection_date,
            NaiveDate::from_ymd_opt(2025, 6, 1).unwrap()
        );
        assert_eq!(posted.entries.len(), 2);
        assert!(
            posted.entries[0].id > 0,
            "Entry should have a DB-assigned ID"
        );
        assert!(
            posted.entries[1].id > 0,
            "Entry should have a DB-assigned ID"
        );
        assert_ne!(posted.entries[0].id, posted.entries[1].id);
    })
    .await;
}

// ============================================================================
// Test 5: TransactionProcessor post batch (PG-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live PostgreSQL (set TEST_DATABASE_URL or DATABASE_URL)"]
async fn test_transaction_processor_post_batch() {
    with_isolated_pg_schema(|pool| async move {
        let mut chart = ChartOfAccounts::load(pool.clone()).await.unwrap();
        chart.initialize_standard_accounts().await.unwrap();

        let block_id = Uuid::new_v4();
        let block_code = unique_code("BATCH");
        {
            let client = pool.get().await.unwrap();
            let now = Utc::now();
            client
                .execute(
                    "INSERT INTO blocks (id, block_code, block_name, is_active, created_at, updated_at) \
                     VALUES ($1, $2, $3, true, $4, $5)",
                    &[&block_id, &block_code, &"Batch Test Block".to_string(), &now, &now],
                )
                .await
                .unwrap();
        }

        let requests: Vec<TransactionRequest> = (0..100)
            .map(|i| TransactionRequest {
                projection_run_id: None,
                policy_id: None,
                block_id,
                projection_date: NaiveDate::from_ymd_opt(2025, 6, 1).unwrap(),
                source: format!("batch_test_{i}"),
                description: None,
                entries: vec![
                    JournalEntryRequest {
                        account_code: "A1010".to_string(),
                        debit: Decimal::from(100 + i as i64),
                        credit: Decimal::ZERO,
                        description: None,
                    },
                    JournalEntryRequest {
                        account_code: "R4010".to_string(),
                        debit: Decimal::ZERO,
                        credit: Decimal::from(100 + i as i64),
                        description: None,
                    },
                ],
            })
            .collect();

        let processor = TransactionProcessor::new(pool);
        let posted = processor
            .post_transactions_batch(&requests, &chart)
            .await
            .unwrap();

        assert_eq!(posted.len(), 100);

        let mut all_entry_ids = Vec::new();
        for p in &posted {
            assert_eq!(p.entries.len(), 2);
            for entry in &p.entries {
                assert!(entry.id > 0);
                all_entry_ids.push(entry.id);
            }
        }

        all_entry_ids.sort();
        all_entry_ids.dedup();
        assert_eq!(
            all_entry_ids.len(),
            200,
            "All 200 entry IDs should be unique"
        );
    })
    .await;
}

// ============================================================================
// Test 6: ClickHouse insert and query (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn test_clickhouse_insert_and_query() {
    with_isolated_ch_db(|ch| async move {
        let run_id = Uuid::new_v4();
        let now = Utc::now();
        let pol_prefix = Uuid::new_v4().simple().to_string();

        let run = ProjectionRun {
            id: run_id,
            run_started_at: now,
            run_completed_at: Some(now),
            status: "completed".to_string(),
            projection_parameters: serde_json::json!({"test": true}),
            run_name: Some("Integration Test Run".to_string()),
            owner_id: "integration_test".to_string(),
            description: Some("ClickHouse integration test".to_string()),
            projection_start_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        };

        ch.insert_projection_run(&run).await.unwrap();

        let rows: Vec<ClickhouseTransaction> = (0..10)
            .map(|i| ClickhouseTransaction {
                transaction_id: Uuid::new_v4(),
                projection_run_id: run_id,
                policy_id: Uuid::new_v4(),
                projection_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
                transaction_timestamp: now,
                source: "integration_test".to_string(),
                description: Some(format!("Test row {i}")),
                account_code: "A1010".to_string(),
                account_type: ClickhouseTransaction::ACCOUNT_TYPE_ASSET,
                debit: ClickhouseTransaction::decimal128_from_f64(1000.0).unwrap(),
                credit: 0,
                entry_description: Some(format!("Entry {i}")),
                emitter_kind: String::new(),
                emitter_id: String::new(),
                sub_account: String::new(),
                policy_number: format!("POL-{pol_prefix}-{i:04}"),
                product_type: "TermLife".to_string(),
                projection_month: i as u32,
            })
            .collect();

        ch.insert_projection_transactions(&rows).await.unwrap();
        ch.delete_projection_transactions_by_run(run_id)
            .await
            .unwrap();
    })
    .await;
}

// ============================================================================
// Test 10: AccountingBridge prepare_from_generated and post_transactions (PG-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live PostgreSQL (set TEST_DATABASE_URL or DATABASE_URL)"]
async fn test_accounting_bridge_prepare_and_post() {
    with_isolated_pg_schema(|pool| async move {
        let mut chart = ChartOfAccounts::load(pool.clone()).await.unwrap();
        chart.initialize_standard_accounts().await.unwrap();

        let block_id = Uuid::new_v4();
        let block_code = unique_code("ABRG");
        {
            let client = pool.get().await.unwrap();
            let now = Utc::now();
            client
                .execute(
                    "INSERT INTO blocks (id, block_code, block_name, is_active, created_at, updated_at) \
                     VALUES ($1, $2, $3, true, $4, $5)",
                    &[&block_id, &block_code, &"AccountingBridge Test Block".to_string(), &now, &now],
                )
                .await
                .unwrap();
        }

        let cash_account = chart.get_by_code("A1010").expect("A1010 must exist");
        let premium_account = chart.get_by_code("R4010").expect("R4010 must exist");
        let death_account = chart.get_by_code("X5010").expect("X5010 must exist");

        let policy_id = Uuid::new_v4();
        let projection_date = NaiveDate::from_ymd_opt(2025, 6, 1).unwrap();

        {
            let client = pool.get().await.unwrap();
            let policy_number = format!("ABR_{}", policy_id.simple());
            client
                .execute(
                    "INSERT INTO policies (id, policy_number, product_type, issue_date, status) \
                     VALUES ($1, $2, 'term', '2024-01-01', 'active')",
                    &[&policy_id, &policy_number],
                )
                .await
                .unwrap();
        }

        let mut premium_txn = GeneratedTransaction::new(
            block_id,
            Some(policy_id),
            projection_date,
            "integration_test".to_string(),
            "Premium received".to_string(),
        );
        premium_txn.add_entry(GeneratedJournalEntry::debit(
            cash_account.id,
            Decimal::from(1_200),
            Some("Cash debit for premium".to_string()),
        ));
        premium_txn.add_entry(GeneratedJournalEntry::credit(
            premium_account.id,
            Decimal::from(1_200),
            Some("Premium revenue credit".to_string()),
        ));

        let mut death_txn = GeneratedTransaction::new(
            block_id,
            Some(policy_id),
            projection_date,
            "integration_test".to_string(),
            "Death claim paid".to_string(),
        );
        death_txn.add_entry(GeneratedJournalEntry::debit(
            death_account.id,
            Decimal::from(500_000),
            Some("Death claim expense".to_string()),
        ));
        death_txn.add_entry(GeneratedJournalEntry::credit(
            cash_account.id,
            Decimal::from(500_000),
            Some("Cash credit for death claim".to_string()),
        ));

        let generated = vec![premium_txn, death_txn];

        let processor = Arc::new(TransactionProcessor::new(pool.clone()));
        let chart_arc = Arc::new(chart);
        let bridge = AccountingBridge::new(processor, chart_arc);

        let prepared = bridge.prepare_from_generated(&generated).unwrap();

        assert_eq!(
            prepared.requests.len(),
            2,
            "Should have 2 transaction requests"
        );
        assert_eq!(prepared.block_count, 1, "All from one block");
        assert_eq!(prepared.month_count, 1, "All from one projection date");
        assert_eq!(
            prepared.total_debits,
            Decimal::from(501_200),
            "Total debits: 1200 + 500000"
        );
        assert_eq!(
            prepared.total_debits, prepared.total_credits,
            "Must balance"
        );

        let summary = bridge.post_transactions(&prepared).await.unwrap();

        assert_eq!(summary.transactions_posted, 2);
        assert_eq!(
            summary.journal_entries_posted, 4,
            "2 entries per transaction"
        );
        assert_eq!(summary.total_debits, Decimal::from(501_200));
        assert_eq!(summary.total_credits, Decimal::from(501_200));

        {
            let client = pool.get().await.unwrap();

            let row = client
                .query_one(
                    "SELECT COUNT(*) AS cnt FROM transactions WHERE block_id = $1 AND source = 'integration_test'",
                    &[&block_id],
                )
                .await
                .unwrap();
            let txn_count: i64 = row.get("cnt");
            assert_eq!(txn_count, 2, "Should have 2 transactions in PG");

            let rows = client
                .query(
                    "SELECT t.id, \
                            SUM(je.debit) AS total_debit, \
                            SUM(je.credit) AS total_credit \
                     FROM transactions t \
                     JOIN journal_entries je ON je.transaction_id = t.id \
                     WHERE t.block_id = $1 AND t.source = 'integration_test' \
                     GROUP BY t.id",
                    &[&block_id],
                )
                .await
                .unwrap();
            assert_eq!(rows.len(), 2);
            for row in &rows {
                let total_debit: Decimal = row.get("total_debit");
                let total_credit: Decimal = row.get("total_credit");
                assert_eq!(
                    total_debit, total_credit,
                    "Each transaction must balance in PG"
                );
            }
        }
    })
    .await;
}

// ============================================================================
// T-1.1: migration_05_creates_policy_monthly_period_table (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn migration_05_creates_policy_monthly_period_table() {
    with_isolated_ch_db(|client| async move {
        let exists: u8 = client
            .raw_client()
            .query("EXISTS TABLE policy_monthly_period")
            .fetch_one::<u8>()
            .await
            .expect("Failed to query ClickHouse; is migration 05 applied?");
        assert_eq!(
            exists, 1,
            "policy_monthly_period table should exist after migration 05"
        );
    })
    .await;
}

// ============================================================================
// T-1.4: insert_monthly_periods_round_trip (CH-only)
// ============================================================================

fn sample_monthly_period_row(
    run_id: Uuid,
    policy_id: &str,
    block_id: &str,
    month: u32,
) -> insurance_core::ClickhouseMonthlyPeriod {
    insurance_core::ClickhouseMonthlyPeriod {
        run_id,
        policy_id: policy_id.to_string(),
        block_id: block_id.to_string(),
        month,
        bom_account_value: 100_000.0,
        bom_inforce: 1.0,
        premium: 1_200.0,
        coi_charge: 45.67,
        coi_charge_shortfall: 0.0,
        expense_charges: 10.0,
        expense_charges_shortfall: 0.0,
        uncollectable_charges: 0.0,
        uncollectable_charges_collected: 0.0,
        gmdb_fee: 10.0,
        glwb_fee: 10.0,
        glwb_payment: 10.0,
        gmab_fee: 10.0,
        gmmb_fee: 10.0,
        gmib_fee: 10.0,
        gmab_topup: 10.0,
        gmib_payment: 10.0,
        interest_credited: 350.0,
        death_benefit: 500_000.0,
        death_claims: 0.0,
        surrender_value: 95_000.0,
        surrender_benefits: 0.0,
        eom_account_value: 101_494.33,
        eom_inforce: 0.998,
        mortality_rate: 0.000234,
        lapse_rate: 0.012,
        av_released_at_death: 234.5,
        av_released_at_lapse: 1_140.0,
        av_released_at_maturity: 0.0,
        present_value: 1_100.0,
        nlg_active: 0,
        loan_balance: 0.0,
        loan_interest: 0.0,
        overloan: 0,
        maturity_benefit: 0.0,
        withdrawal_amount: 0.0,
        withdrawal_surrender_charge: 0.0,
        withdrawal_fee: 0.0,
        tax_7702_qualifies: 1,
        tax_7702_limit: 150_000.0,
        tax_7702_actual: 95_000.0,
        tax_7702_excess: 0.0,
        premium_refund: 0.0,
        premium_from_fund: 0.0,
        guaranteed_cash_value: 0.0,
        premium_to_fund: 0.0,
        uncollected_fund_charges: 0.0,
        dividend_paid_cash: 0.0,
        dividend_to_deposit: 0.0,
        dividend_to_pua: 0.0,
        dividend_to_oyt: 0.0,
        deposit_paid: 0.0,
        par_wl_dividend_cash_at_anniversary: 0.0,
        par_wl_dividend_at_death: 0.0,
        par_wl_dividend_at_maturity: 0.0,
        par_wl_dividend_to_premium_reduction: 0.0,
        par_wl_dividend_to_accumulate: 0.0,
        par_wl_deposit_paid_at_death: 0.0,
        par_wl_deposit_paid_at_lapse: 0.0,
        par_wl_deposit_paid_at_maturity: 0.0,
        par_wl_pua_face_bought: 0.0,
        par_wl_oyt_bought: 0.0,
        par_wl_interest_component: 0.0,
        par_wl_mortality_component: 0.0,
        par_wl_expense_component: 0.0,
        par_wl_interest_component_floored: 0.0,
        par_wl_mortality_component_floored: 0.0,
        par_wl_expense_component_floored: 0.0,
        par_wl_expected_expense: 0.0,
        par_wl_scale_interest_rate: 0.0,
        par_wl_scale_expense_per_unit: 0.0,
        par_wl_pua_face_in_force: 0.0,
        par_wl_pua_cash_value: 0.0,
        par_wl_oyt_in_force: 0.0,
        par_wl_reserve_pua: 0.0,
        par_wl_reserve_oyt: 0.0,
        par_wl_dividend_liability: 0.0,
        cvat_db_increase: 0.0,
        lapse_prevention_top_up: 0.0,
        acquisition_expense: 0.0,
        maintenance_expense: 0.0,
        lapse_prevention_gap: 0.0,
        premium_suspended_share: 0.0,
        expenses_by_category: Default::default(),
        commissions_by_category: Default::default(),
        loan_accrued_interest: 0.0,
        loan_advanced: 0.0,
        loan_capitalised_interest: 0.0,
        loan_loss: 0.0,
        loan_overloan_surrender_benefit: 0.0,
        loan_principal: 0.0,
        loan_released_at_death: 0.0,
        loan_released_at_maturity: 0.0,
        loan_released_at_surrender: 0.0,
        loan_repaid: 0.0,
        loan_target: 0.0,
        loan_value: 0.0,
    }
}

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn insert_monthly_periods_round_trip() {
    with_isolated_ch_db(|client| async move {
        let run_id = Uuid::new_v4();
        let policy_id = unique_code("pol");
        let block_id = unique_code("blk");
        let rows = vec![sample_monthly_period_row(run_id, &policy_id, &block_id, 1)];

        client
            .insert_monthly_periods(&rows)
            .await
            .expect("insert_monthly_periods should succeed");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let count: u64 = client
            .raw_client()
            .query("SELECT count() FROM policy_monthly_period WHERE run_id = ? AND policy_id = ?")
            .bind(run_id)
            .bind(&policy_id)
            .fetch_one::<u64>()
            .await
            .expect("count query should succeed");

        assert_eq!(count, 1, "expected exactly 1 row back after insert");
    })
    .await;
}

// ============================================================================
// T-1.8: end_to_end_run_with_tracestore_enabled_writes_monthly_periods (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn end_to_end_run_with_tracestore_enabled_writes_monthly_periods() {
    use flexible_engine::output::MonthlyPeriod;
    use flexible_engine::{PolicyOverrides, PolicyState};
    use insurance_core::alm::{AssetPortfolio, BlockState, ContractState, PolicyStateEntry};
    use insurance_core::{build_monthly_period_rows, build_policy_to_block_map};

    with_isolated_ch_db(|client| async move {
        let run_id = Uuid::new_v4();
        let pol0 = unique_code("ts_pol0");
        let pol1 = unique_code("ts_pol1");
        let block_id = unique_code("BLK_TS");

        let mut audit_periods: HashMap<String, Vec<MonthlyPeriod>> = HashMap::new();
        for pid in [&pol0, &pol1] {
            let months: Vec<MonthlyPeriod> = (1u32..=3)
                .map(|m| {
                    let mut mp = MonthlyPeriod::new(m, 100_000.0 - (m as f64 * 100.0), 1.0);
                    mp.premium = 1_200.0;
                    mp.coi_charge = 50.0;
                    mp
                })
                .collect();
            audit_periods.insert(pid.clone(), months);
        }

        let block_states: Vec<BlockState> = vec![BlockState {
            block_id: block_id.clone(),
            asset_portfolio: AssetPortfolio::new(0.0),
            policies: vec![
                PolicyStateEntry {
                    policy_id: pol0,
                    state: PolicyState::with_details(100_000.0, 500_000.0, 35),
                    product_key: "test".to_string(),
                    product_id: "test".to_string(),
                    overrides: PolicyOverrides {
                        face_amount: 500_000.0,
                        annual_premium: 14_400.0,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
                    vul_returns: None,
                    contract: ContractState::None,
                },
                PolicyStateEntry {
                    policy_id: pol1,
                    state: PolicyState::with_details(100_000.0, 500_000.0, 40),
                    product_key: "test".to_string(),
                    product_id: "test".to_string(),
                    overrides: PolicyOverrides {
                        face_amount: 500_000.0,
                        annual_premium: 14_400.0,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date: NaiveDate::from_ymd_opt(2019, 6, 1).unwrap(),
                    vul_returns: None,
                    contract: ContractState::None,
                },
            ],
            credited_rates: std::collections::BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: std::collections::BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }];

        let policy_to_block = build_policy_to_block_map(&block_states);
        let rows = build_monthly_period_rows(run_id, &audit_periods, &policy_to_block);

        assert_eq!(rows.len(), 6, "expected 6 rows (2 policies × 3 months)");
        for row in &rows {
            assert_eq!(
                row.block_id, block_id,
                "every row should carry the block_id from the map"
            );
        }

        client
            .insert_monthly_periods(&rows)
            .await
            .expect("insert_monthly_periods should succeed for the tracestore writer path");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let count: u64 = client
            .raw_client()
            .query("SELECT count() FROM policy_monthly_period WHERE run_id = ?")
            .bind(run_id)
            .fetch_one::<u64>()
            .await
            .expect("count query should succeed");

        assert_eq!(count, 6, "expected exactly 6 rows (2 policies × 3 months)");
    })
    .await;
}

// ============================================================================
// Slice 2 — T-2.1: migration_06_creates_policy_reserve_breakdown_table (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn migration_06_creates_policy_reserve_breakdown_table() {
    with_isolated_ch_db(|client| async move {
        let exists: u8 = client
            .raw_client()
            .query("EXISTS TABLE policy_reserve_breakdown")
            .fetch_one::<u8>()
            .await
            .expect("Failed to query ClickHouse; is migration 06 applied?");
        assert_eq!(
            exists, 1,
            "policy_reserve_breakdown table should exist after migration 06"
        );
    })
    .await;
}

// ============================================================================
// Slice 2 — T-2.4: insert_reserve_components round-trip (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn insert_reserve_components_round_trip() {
    use insurance_core::ClickhouseReserveComponent;

    with_isolated_ch_db(|client| async move {
        let run_id = Uuid::new_v4();
        let policy_id = unique_code("INTEG_POL");

        let empty_result = client.insert_reserve_components(&[]).await;
        assert!(
            empty_result.is_ok(),
            "empty insert should succeed (early-return)"
        );

        let rows = vec![
            ClickhouseReserveComponent {
                run_id,
                policy_id: policy_id.clone(),
                month: 1,
                basis_name: "statutory".to_string(),
                component: "total".to_string(),
                value: 12_345.67,
            },
            ClickhouseReserveComponent {
                run_id,
                policy_id: policy_id.clone(),
                month: 1,
                basis_name: "tax".to_string(),
                component: "total".to_string(),
                value: 9_876.54,
            },
            ClickhouseReserveComponent {
                run_id,
                policy_id,
                month: 1,
                basis_name: "cg_detail".to_string(),
                component: "bom_cg1".to_string(),
                value: 1_000.0,
            },
        ];

        client
            .insert_reserve_components(&rows)
            .await
            .expect("insert_reserve_components should succeed for populated input");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let count: u64 = client
            .raw_client()
            .query("SELECT count() FROM policy_reserve_breakdown WHERE run_id = ?")
            .bind(run_id)
            .fetch_one::<u64>()
            .await
            .expect("count query should succeed");
        assert_eq!(count, 3, "should have inserted exactly 3 rows");
    })
    .await;
}

// ============================================================================
// Slice 2 — T-2.7: end-to-end GUL-style reserve_breakdown write with CG detail (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn end_to_end_gul_style_run_writes_cg_detail_and_basis_rows() {
    use flexible_engine::nlg::CgBucketPeriodDetail;
    use flexible_engine::output::MonthlyPeriod;
    use insurance_core::build_reserve_component_rows;

    with_isolated_ch_db(|client| async move {
        let run_id = Uuid::new_v4();
        let gul_pol_0 = unique_code("gul_pol0");
        let gul_pol_1 = unique_code("gul_pol1");

        let mut audit_periods: HashMap<String, Vec<MonthlyPeriod>> = HashMap::new();

        let cg = CgBucketPeriodDetail {
            bom_cg1: 1_000.0,
            bom_cg2: 2_000.0,
            bom_cg3: 3_000.0,
            bom_cg_total: 6_000.0,
            gross_premium: 500.0,
            net_premium: 450.0,
            premium_routed_to: "CG1".to_string(),
            admin_fee: 10.0,
            expense_charge: 20.0,
            coi_table_used: "A".to_string(),
            cg_coi_rate: 0.0005,
            cg_naar: 50_000.0,
            cg_coi_charge: 25.0,
            total_charges: 55.0,
            charges_from_cg3: 0.0,
            charges_from_cg2: 0.0,
            charges_from_cg1: 55.0,
            cg1_interest: 3.0,
            cg2_interest: 6.0,
            cg3_interest: 9.0,
            annual_charge: 5.0,
            eom_cg1: 993.0,
            eom_cg2: 2_006.0,
            eom_cg3: 3_009.0,
            eom_cg_total: 6_008.0,
            nlg_test_performed: true,
            nlg_test_passed: true,
        };

        let months_with_cg: Vec<MonthlyPeriod> = (1u32..=2)
            .map(|m| {
                let mut mp = MonthlyPeriod::new(m, 50_000.0, 1.0);
                mp.reserves
                    .insert("statutory".into(), 45_000.0 - (m as f64 * 100.0));
                mp.cg_detail = Some(Box::new(cg.clone()));
                mp
            })
            .collect();
        audit_periods.insert(gul_pol_0, months_with_cg);

        let mut mp_no_cg = MonthlyPeriod::new(1, 30_000.0, 1.0);
        mp_no_cg.reserves.insert("statutory".into(), 28_000.0);
        mp_no_cg.reserves.insert("tax".into(), 25_000.0);
        audit_periods.insert(gul_pol_1, vec![mp_no_cg]);

        let rows = build_reserve_component_rows(
            run_id,
            &audit_periods,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );

        assert_eq!(rows.len(), 66, "expected 66 rows total");

        client
            .insert_reserve_components(&rows)
            .await
            .expect("insert_reserve_components should succeed");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let cg_count: u64 = client
            .raw_client()
            .query(
                "SELECT count() FROM policy_reserve_breakdown WHERE run_id = ? AND basis_name = 'cg_detail'",
            )
            .bind(run_id)
            .fetch_one::<u64>()
            .await
            .expect("count query should succeed");

        assert_eq!(
            cg_count, 62,
            "expected 62 cg_detail rows (2 months × 31 components)"
        );

        let basis_count: u64 = client
            .raw_client()
            .query(
                "SELECT count() FROM policy_reserve_breakdown WHERE run_id = ? AND component = 'total'",
            )
            .bind(run_id)
            .fetch_one::<u64>()
            .await
            .expect("basis count query should succeed");

        assert_eq!(basis_count, 4, "expected 4 per-basis total rows");
    })
    .await;
}

// ============================================================================
// T-3.1: Migration 08 creates block_asset_monthly table (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn migration_08_creates_block_asset_monthly_table() {
    with_isolated_ch_db(|client| async move {
        let exists: u8 = client
            .raw_client()
            .query("EXISTS TABLE block_asset_monthly")
            .fetch_one()
            .await
            .expect("EXISTS TABLE query should succeed");
        assert_eq!(
            exists, 1,
            "block_asset_monthly table should exist after migration 08"
        );
    })
    .await;
}

// ============================================================================
// T-3.4: insert_block_asset_monthly round-trip (CH-only)
// ============================================================================

fn sample_block_asset_row(
    run_id: Uuid,
    block_id: &str,
    month: u32,
) -> insurance_core::ClickhouseBlockAsset {
    insurance_core::ClickhouseBlockAsset {
        run_id,
        block_id: block_id.to_string(),
        month,
        coupon_income_bonds_monthly: 2_500.0,
        coupon_income_mbs_monthly: 400.0,
        swap_net_income_monthly: -50.0,
        earning_base: 500_000.0,
        earned_rate_monthly: 0.0057,
        portfolio_cash: 15_000.0,
        portfolio_book_value: 515_000.0,
        portfolio_market_value: 520_000.0,
        mtm_delta: 5_000.0,
    }
}

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn insert_block_asset_monthly_round_trip() {
    with_isolated_ch_db(|client| async move {
        let run_id = Uuid::new_v4();
        let block_id = unique_code("blk_a");

        client
            .insert_block_asset_monthly(&[])
            .await
            .expect("empty insert should succeed");

        let row = sample_block_asset_row(run_id, &block_id, 3);
        client
            .insert_block_asset_monthly(&[row])
            .await
            .expect("insert_block_asset_monthly should succeed");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let count: u64 = client
            .raw_client()
            .query("SELECT count() FROM block_asset_monthly WHERE run_id = ? AND block_id = ?")
            .bind(run_id)
            .bind(&block_id)
            .fetch_one::<u64>()
            .await
            .expect("count query should succeed");
        assert_eq!(count, 1, "expected exactly 1 row back after insert");

        let mv: f64 = client
            .raw_client()
            .query(
                "SELECT portfolio_market_value FROM block_asset_monthly WHERE run_id = ? AND block_id = ? AND month = 3",
            )
            .bind(run_id)
            .bind(&block_id)
            .fetch_one::<f64>()
            .await
            .expect("field query should succeed");
        assert!(
            (mv - 520_000.0).abs() < 1e-6,
            "portfolio_market_value should round-trip, got {mv}"
        );
    })
    .await;
}

// ============================================================================
// T-3.7: end-to-end — 2 blocks produce distinct block_id values in
//         block_asset_monthly, one row per (block, month). (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn end_to_end_two_blocks_write_block_asset_monthly() {
    use insurance_core::alm::bond_portfolio::BondHolding;
    use insurance_core::alm::{AssetPortfolio, BlockCashFlows, BlockState, MonthlyBlockResult};
    use insurance_core::build_block_asset_rows;

    with_isolated_ch_db(|client| async move {
        let run_id = Uuid::new_v4();
        let blk_a_id = unique_code("blk_asset_A");
        let blk_b_id = unique_code("blk_asset_B");

        let bond = BondHolding {
            holding_id: unique_code("TST"),
            par_value: 500_000.0,
            coupon_rate: 0.06,
            remaining_months: 120,
            purchase_yield: 0.06,
            rating: "1".to_string(),
            asset_class: "Corporate".to_string(),
            purchase_spread: 0.0,
            purchase_month: 0,
            default_charge: 0.0,
            expense_charge: 0.0,
            reset_interval_months: None,
            pik_fraction: 0.0,
            pik_rate_trigger: None,
        };

        let make_portfolio = |mv: f64| {
            let mut p = AssetPortfolio::with_bonds(10_000.0, vec![bond.clone()]);
            p.market_value = mv;
            p
        };

        let block_a = BlockState {
            block_id: blk_a_id.clone(),
            asset_portfolio: make_portfolio(510_000.0),
            policies: vec![],
            credited_rates: std::collections::BTreeMap::new(),
            earned_rate_history: vec![],
            credited_rate_history: vec![],
            credited_rate_histories: std::collections::BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: (0..3u32)
                .map(|m| MonthlyBlockResult {
                    reserve_movements: Default::default(),
                    month: m,
                    credited_rate: 0.04,
                    earned_rate: 0.06,
                    cash_flows: BlockCashFlows::default(),
                    by_product: Default::default(),
                    ending_asset_portfolio: make_portfolio(510_000.0 + (m as f64 * 1_000.0)),
                    total_account_value: 490_000.0,
                    total_reserves: HashMap::new(),
                    total_policy_loans: 0.0,
                    policy_count: 5,
                    total_eom_inforce: 5.0,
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
                })
                .collect(),
        };

        let block_b = BlockState {
            block_id: blk_b_id.clone(),
            asset_portfolio: make_portfolio(250_000.0),
            policies: vec![],
            credited_rates: std::collections::BTreeMap::new(),
            earned_rate_history: vec![],
            credited_rate_history: vec![],
            credited_rate_histories: std::collections::BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: (0..2u32)
                .map(|m| MonthlyBlockResult {
                    reserve_movements: Default::default(),
                    month: m,
                    credited_rate: 0.04,
                    earned_rate: 0.06,
                    cash_flows: BlockCashFlows::default(),
                    by_product: Default::default(),
                    ending_asset_portfolio: make_portfolio(250_000.0 + (m as f64 * 500.0)),
                    total_account_value: 240_000.0,
                    total_reserves: HashMap::new(),
                    total_policy_loans: 0.0,
                    policy_count: 3,
                    total_eom_inforce: 3.0,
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
                })
                .collect(),
        };

        let rows = build_block_asset_rows(run_id, &[block_a, block_b]);
        assert_eq!(rows.len(), 5, "expected 5 rows (3 + 2)");

        client
            .insert_block_asset_monthly(&rows)
            .await
            .expect("insert_block_asset_monthly should succeed");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let distinct_blocks: u64 = client
            .raw_client()
            .query("SELECT count(DISTINCT block_id) FROM block_asset_monthly WHERE run_id = ?")
            .bind(run_id)
            .fetch_one::<u64>()
            .await
            .expect("distinct block count query should succeed");
        assert_eq!(distinct_blocks, 2, "expected 2 distinct block_ids");

        let count_a: u64 = client
            .raw_client()
            .query("SELECT count() FROM block_asset_monthly WHERE run_id = ? AND block_id = ?")
            .bind(run_id)
            .bind(&blk_a_id)
            .fetch_one::<u64>()
            .await
            .expect("count query for block A should succeed");
        assert_eq!(count_a, 3, "block A should have 3 rows");

        let count_b: u64 = client
            .raw_client()
            .query("SELECT count() FROM block_asset_monthly WHERE run_id = ? AND block_id = ?")
            .bind(run_id)
            .bind(&blk_b_id)
            .fetch_one::<u64>()
            .await
            .expect("count query for block B should succeed");
        assert_eq!(count_b, 2, "block B should have 2 rows");

        let delta_m0: f64 = client
            .raw_client()
            .query(
                "SELECT mtm_delta FROM block_asset_monthly WHERE run_id = ? AND block_id = ? AND month = 0",
            )
            .bind(run_id)
            .bind(&blk_a_id)
            .fetch_one::<f64>()
            .await
            .expect("mtm_delta query should succeed");
        assert!(
            (delta_m0 - 510_000.0).abs() < 1.0,
            "month-0 mtm_delta should equal market_value (510_000), got {delta_m0}"
        );
    })
    .await;
}

// ============================================================================
// block-liability-detail T-1.7: block_liability_monthly + block_reserve_monthly
//   round-trip. (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn block_liability_monthly_round_trips_within_tolerance() {
    use insurance_core::alm::{AssetPortfolio, BlockCashFlows, MonthlyBlockResult};
    use insurance_core::{build_block_liability_row, build_block_reserve_rows};

    with_isolated_ch_db(|client| async move {
        let run_id = Uuid::new_v4();
        let blk_id = unique_code("blk_liab");

        let mut reserves = HashMap::new();
        reserves.insert("statutory".to_string(), 12_345.67);
        reserves.insert("gaap".to_string(), 9_876.54);
        let result = MonthlyBlockResult {
            reserve_movements: Default::default(),
            by_product: Default::default(),
            month: 3,
            credited_rate: 0.04,
            earned_rate: 0.045,
            cash_flows: BlockCashFlows {
                premiums_received: 1000.0,
                death_claims_paid: 200.0,
                surrender_benefits_paid: 50.0,
                maturity_benefits_paid: 0.0,
                expenses_paid: 30.0,
                policy_charges_deducted: 0.0,
                acquisition_expense: 0.0,
                maintenance_expense: 0.0,
                net_cash_flow: 720.0,
                items: Default::default(),
            },
            ending_asset_portfolio: AssetPortfolio::new(1000.0),
            total_account_value: 500_000.0,
            total_reserves: reserves,
            total_policy_loans: 1234.0,
            policy_count: 6,
            total_eom_inforce: 5.5,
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
        };

        let liab = build_block_liability_row(run_id, &blk_id, &result);
        let reserve_rows = build_block_reserve_rows(
            run_id,
            &blk_id,
            result.month,
            &result.total_reserves,
            &result.reserve_movements,
        );
        assert_eq!(reserve_rows.len(), 2, "two bases → two reserve rows");

        client
            .insert_block_liability_monthly(&[liab])
            .await
            .expect("insert_block_liability_monthly should succeed");
        client
            .insert_block_reserve_monthly(&reserve_rows)
            .await
            .expect("insert_block_reserve_monthly should succeed");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let (premium, av, inforce): (f64, f64, f64) = client
            .raw_client()
            .query(
                "SELECT total_premium, total_account_value, inforce FROM block_liability_monthly WHERE run_id = ? AND block_id = ? AND month = 3",
            )
            .bind(run_id)
            .bind(&blk_id)
            .fetch_one::<(f64, f64, f64)>()
            .await
            .expect("scalar query should succeed");
        assert!((premium - 1000.0).abs() < 0.01, "premium {premium}");
        assert!((av - 500_000.0).abs() < 0.01, "account value {av}");
        assert!((inforce - 5.5).abs() < 0.01, "inforce {inforce}");

        let stat: f64 = client
            .raw_client()
            .query(
                "SELECT reserve FROM block_reserve_monthly WHERE run_id = ? AND block_id = ? AND month = 3 AND basis_name = 'statutory'",
            )
            .bind(run_id)
            .bind(&blk_id)
            .fetch_one::<f64>()
            .await
            .expect("statutory reserve query should succeed");
        assert!((stat - 12_345.67).abs() < 0.01, "statutory reserve {stat}");
    })
    .await;
}

// ============================================================================
// T-5.1: materialized_view_v_block_liability_aggregates_correctly (CH-only)
// ============================================================================

#[tokio::test]
#[ignore = "requires live ClickHouse (set TEST_CLICKHOUSE_URL or CLICKHOUSE_URL)"]
async fn materialized_view_v_block_liability_aggregates_correctly() {
    use flexible_engine::output::MonthlyPeriod;
    use flexible_engine::{PolicyOverrides, PolicyState};
    use insurance_core::alm::{AssetPortfolio, BlockState, ContractState, PolicyStateEntry};
    use insurance_core::{build_monthly_period_rows, build_policy_to_block_map};

    with_isolated_ch_db(|client| async move {
        let run_id = Uuid::new_v4();
        let pol0 = unique_code("view_pol0");
        let pol1 = unique_code("view_pol1");
        let blk_id = unique_code("view_blk");

        let mut audit_periods: HashMap<String, Vec<MonthlyPeriod>> = HashMap::new();

        for (i, pid) in [&pol0, &pol1].iter().enumerate() {
            let months: Vec<MonthlyPeriod> = (1u32..=3)
                .map(|m| {
                    let mut mp = MonthlyPeriod::new(m, 100_000.0, 1.0);
                    mp.premium = 1_000.0 * (i as f64 + 1.0);
                    mp.death_claims = 500.0 * (m as f64);
                    mp.surrender_benefits = 200.0 * (m as f64);
                    mp.expense_charges = 50.0;
                    mp.eom_inforce = 1.0 - 0.001 * (m as f64);
                    mp
                })
                .collect();
            audit_periods.insert((*pid).clone(), months);
        }

        let block_states: Vec<BlockState> = vec![BlockState {
            block_id: blk_id,
            asset_portfolio: AssetPortfolio::new(0.0),
            policies: vec![
                PolicyStateEntry {
                    policy_id: pol0,
                    state: PolicyState::with_details(100_000.0, 500_000.0, 40),
                    product_key: "test".to_string(),
                    product_id: "test".to_string(),
                    overrides: PolicyOverrides {
                        face_amount: 500_000.0,
                        annual_premium: 12_000.0,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
                    vul_returns: None,
                    contract: ContractState::None,
                },
                PolicyStateEntry {
                    policy_id: pol1,
                    state: PolicyState::with_details(100_000.0, 500_000.0, 45),
                    product_key: "test".to_string(),
                    product_id: "test".to_string(),
                    overrides: PolicyOverrides {
                        face_amount: 500_000.0,
                        annual_premium: 24_000.0,
                        premium_mode: None,
                        minimum_monthly_premium: None,
                    },
                    issue_date: NaiveDate::from_ymd_opt(2019, 6, 1).unwrap(),
                    vul_returns: None,
                    contract: ContractState::None,
                },
            ],
            credited_rates: std::collections::BTreeMap::new(),
            earned_rate_history: Vec::new(),
            credited_rate_history: Vec::new(),
            credited_rate_histories: std::collections::BTreeMap::new(),
            dividend_scales: Default::default(),
            month_results: Vec::new(),
        }];

        let policy_to_block = build_policy_to_block_map(&block_states);
        let rows = build_monthly_period_rows(run_id, &audit_periods, &policy_to_block);
        assert_eq!(rows.len(), 6, "2 policies × 3 months = 6 rows");

        client
            .insert_monthly_periods(&rows)
            .await
            .expect("insert_monthly_periods should succeed");

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let direct_premium: f64 = client
            .raw_client()
            .query("SELECT sum(premium) FROM policy_monthly_period WHERE run_id = ?")
            .bind(run_id)
            .fetch_one::<f64>()
            .await
            .expect("direct premium sum should succeed");

        let view_premium: f64 = client
            .raw_client()
            .query(
                "SELECT sum(total_premium) FROM v_block_liability_monthly FINAL WHERE run_id = ?",
            )
            .bind(run_id)
            .fetch_one::<f64>()
            .await
            .expect("view premium sum should succeed");

        assert!(
            (direct_premium - view_premium).abs() < 0.01,
            "v_block_liability_monthly total_premium {view_premium} should match \
             direct sum {direct_premium} within 0.01"
        );

        let direct_claims: f64 = client
            .raw_client()
            .query("SELECT sum(death_claims) FROM policy_monthly_period WHERE run_id = ?")
            .bind(run_id)
            .fetch_one::<f64>()
            .await
            .expect("direct claims sum should succeed");

        let view_claims: f64 = client
            .raw_client()
            .query(
                "SELECT sum(total_death_claims) FROM v_block_liability_monthly FINAL WHERE run_id = ?",
            )
            .bind(run_id)
            .fetch_one::<f64>()
            .await
            .expect("view claims sum should succeed");

        assert!(
            (direct_claims - view_claims).abs() < 0.01,
            "v_block_liability_monthly total_death_claims {view_claims} should match \
             direct sum {direct_claims} within 0.01"
        );
    })
    .await;
}

// ============================================================================
// Non-ignored unit tests for the CORE-12 isolation harness & migration helpers
// ============================================================================

#[test]
fn isolated_identifier_and_validation_enforce_sql_safety() {
    let id = Uuid::parse_str("01234567-89ab-cdef-0123-456789abcdef").unwrap();
    let ident = common::isolated_identifier(id);
    assert_eq!(ident, "test_0123456789abcdef0123456789abcdef");
    assert_eq!(ident.len(), 37);
    assert!(common::validate_sql_identifier(&ident).is_ok());

    assert!(common::validate_sql_identifier("").is_err());
    assert!(common::validate_sql_identifier("9starts_with_digit").is_err());
    assert!(common::validate_sql_identifier("TEST_UPPERCASE").is_err());
    assert!(common::validate_sql_identifier("test-with-dash").is_err());
    assert!(common::validate_sql_identifier("test; DROP SCHEMA public").is_err());
    assert!(common::validate_sql_identifier(&"a".repeat(64)).is_err());
}

#[test]
fn unique_codes_preserve_uuid_entropy_and_column_length_bounds() {
    let blk1 = unique_code("INTTEST");
    let blk2 = unique_code("INTTEST");
    assert_ne!(blk1, blk2);
    assert!(blk1.starts_with("INTTEST_"));
    assert_eq!(blk1.len(), "INTTEST_".len() + 32);
    assert!(blk1.len() <= 50);

    let acct1 = unique_account_code('R');
    let acct2 = unique_account_code('R');
    assert_ne!(acct1, acct2);
    assert_eq!(acct1.len(), 20, "must fit chart_of_accounts VARCHAR(20)");
    assert!(acct1.starts_with('R'));
    assert!(acct1.chars().all(|c| c.is_ascii_alphanumeric()));

    // Deterministic encoding check for a fixed UUID
    let fixed = Uuid::parse_str("ffffffff-ffff-4fff-bfff-ffffffffffff").unwrap();
    assert_eq!(
        common::encode_account_code_from_uuid('A', fixed),
        common::encode_account_code_from_uuid('A', fixed)
    );
}

#[test]
fn pg_test_config_prefers_test_database_url_and_gates_database_url_fallback() {
    let vars = HashMap::from([
        (
            "TEST_DATABASE_URL",
            "postgresql://test_user:test_pw@127.0.0.1:15432/rips_test_db?sslmode=disable",
        ),
        (
            "DATABASE_URL",
            "postgresql://prod_user:prod_pw@prod.example:5432/rips_prod?sslmode=disable",
        ),
        ("DB_HOST", "wrong-host"),
    ]);

    let cfg =
        common::resolve_pg_test_config_from_vars(false, |k| vars.get(k).map(|v| (*v).to_string()))
            .expect("TEST_DATABASE_URL should resolve even when fallback is disabled");
    assert_eq!(cfg.host, "127.0.0.1");
    assert_eq!(cfg.port, 15432);
    assert_eq!(cfg.database, "rips_test_db");
    assert_eq!(cfg.username, "test_user");
    assert_eq!(cfg.password, "test_pw");

    // Without TEST_DATABASE_URL: non-ignored mode fails closed, ignored mode falls back.
    let fallback_only = HashMap::from([(
        "DATABASE_URL",
        "postgresql://fallback_u:fallback_p@127.0.0.1:25432/fallback_db?sslmode=disable",
    )]);
    assert!(
        common::resolve_pg_test_config_from_vars(false, |k| {
            fallback_only.get(k).map(|v| (*v).to_string())
        })
        .is_err(),
        "non-ignored runs must refuse DATABASE_URL fallback when TEST_DATABASE_URL is unset"
    );

    let fallback_cfg = common::resolve_pg_test_config_from_vars(true, |k| {
        fallback_only.get(k).map(|v| (*v).to_string())
    })
    .expect("ignored runs may fall back to DATABASE_URL");
    assert_eq!(fallback_cfg.port, 25432);
    assert_eq!(fallback_cfg.database, "fallback_db");
}

#[test]
fn ch_test_config_prefers_test_clickhouse_url_and_binds_isolated_db() {
    let vars = HashMap::from([
        ("TEST_CLICKHOUSE_URL", "http://127.0.0.1:18123"),
        ("CLICKHOUSE_URL", "http://prod-ch:8123"),
        ("TEST_CLICKHOUSE_USERNAME", "ch_test"),
        ("TEST_CLICKHOUSE_PASSWORD", "ch_secret"),
    ]);
    let db = "test_0123456789abcdef0123456789abcdef";
    let cfg = common::resolve_ch_test_config_from_vars(false, db, |k| {
        vars.get(k).map(|v| (*v).to_string())
    })
    .expect("TEST_CLICKHOUSE_URL should succeed without fallback");
    assert_eq!(cfg.url, "http://127.0.0.1:18123");
    assert_eq!(cfg.database, db);
    assert_eq!(cfg.username, "ch_test");
    assert_eq!(cfg.password, "ch_secret");

    assert!(
        common::resolve_ch_test_config_from_vars(false, db, |_| None).is_err(),
        "non-ignored mode should reject missing TEST_CLICKHOUSE_URL"
    );
}

#[test]
fn root_postgres_migrations_load_sorted_without_hardcoded_public_schema() {
    let migrations = common::load_postgres_migrations();
    assert!(
        migrations.len() >= 40,
        "expected at least 40 root PostgreSQL migrations, found {}",
        migrations.len()
    );

    for pair in migrations.windows(2) {
        assert!(
            pair[0].0 < pair[1].0,
            "migrations must be strictly sorted: {} >= {}",
            pair[0].0,
            pair[1].0
        );
    }

    for (name, sql) in &migrations {
        assert!(name.ends_with(".sql"), "non-SQL entry leaked: {name}");
        assert!(!sql.trim().is_empty(), "migration {name} is empty");
        let lower = sql.to_ascii_lowercase();
        assert!(
            !lower.contains("public."),
            "migration {name} hardcodes `public.` which would bypass isolated test schemas"
        );
        assert!(
            !lower.contains("set search_path"),
            "migration {name} mutates search_path directly"
        );
    }
}

#[test]
fn root_clickhouse_migrations_tokenize_and_rewrite_for_isolated_database() {
    let target_db = "test_fedcba9876543210fedcba9876543210";
    let stmts = common::load_clickhouse_migration_statements(target_db);
    assert!(
        stmts.len() >= 40,
        "expected >= 40 ClickHouse DDL/DML statements across migrations/clickhouse/*.sql, got {}",
        stmts.len()
    );

    let mut saw_migration_35_multi_comment = false;

    for (file, stmt) in &stmts {
        assert!(file.ends_with(".sql"), "non-SQL file included: {file}");
        let upper_prefix: String = stmt
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_uppercase();
        assert_ne!(
            upper_prefix, "CREATE DATABASE",
            "CREATE DATABASE must be stripped in {file}: {stmt}"
        );
        assert!(
            !upper_prefix.starts_with("USE "),
            "USE must be stripped in {file}: {stmt}"
        );
        assert!(
            !upper_prefix.starts_with("SET "),
            "session SET must be stripped in {file}: {stmt}"
        );
        assert!(
            !stmt.contains("projections."),
            "migration {file} should not hardcode `projections.` qualifier: {stmt}"
        );
        if file == "35_policy_monthly_period_policy_loans.sql" {
            // Migration 35 contains semicolons inside COMMENT '...; 0 otherwise' literals;
            // verify the entire ALTER TABLE stayed intact as a single statement.
            assert!(
                stmt.contains("ADD COLUMN IF NOT EXISTS loan_advanced")
                    && stmt.contains("ADD COLUMN IF NOT EXISTS loan_overloan_surrender_benefit"),
                "semicolons inside COMMENT literals must not split migration 35:\n{stmt}"
            );
            saw_migration_35_multi_comment = true;
        }
    }

    assert!(
        saw_migration_35_multi_comment,
        "expected migration 35 to be present in ClickHouse migration set"
    );

    // Also verify the isolated-DB rewriter still strips USE/CREATE DATABASE and
    // rewrites any legacy `projections.` qualifier if encountered in a synthetic snippet.
    let rewritten = common::prepare_clickhouse_migration_statements(
        "CREATE DATABASE IF NOT EXISTS projections;\nUSE projections;\nALTER TABLE projections.foo ADD COLUMN IF NOT EXISTS x UInt8;\n",
        target_db,
    );
    assert_eq!(rewritten.len(), 1);
    assert!(
        rewritten[0].contains(&format!("{target_db}.foo")),
        "expected synthetic `projections.foo` to rewrite to `{target_db}.foo`, got: {}",
        rewritten[0]
    );
}

#[tokio::test]
async fn run_with_async_teardown_executes_cleanup_on_success_and_panic() {
    // 1. Success path runs async teardown and returns the output.
    let cleaned_ok = Arc::new(AtomicBool::new(false));
    let cleaned_ok_clone = cleaned_ok.clone();
    let out = common::run_with_async_teardown(
        || async {
            tokio::task::yield_now().await;
            42usize
        },
        || async move {
            tokio::task::yield_now().await;
            cleaned_ok_clone.store(true, Ordering::SeqCst);
        },
    )
    .await;
    assert_eq!(out, 42);
    assert!(
        cleaned_ok.load(Ordering::SeqCst),
        "async teardown must run on normal completion"
    );

    // 2. Panic path across an `.await` boundary still runs async teardown before unwinding.
    let cleaned_panic = Arc::new(AtomicBool::new(false));
    let cleaned_panic_clone = cleaned_panic.clone();
    let join_err = tokio::spawn(async move {
        common::run_with_async_teardown(
            || async {
                tokio::task::yield_now().await;
                panic!("simulated assertion failure inside isolated DB test");
            },
            || async move {
                tokio::task::yield_now().await;
                cleaned_panic_clone.store(true, Ordering::SeqCst);
            },
        )
        .await;
    })
    .await
    .expect_err("spawned task must propagate resumed panic");

    assert!(join_err.is_panic(), "task must fail via resumed panic");
    assert!(
        cleaned_panic.load(Ordering::SeqCst),
        "async teardown must complete before panic is resumed"
    );
}
