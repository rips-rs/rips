//! Shared projection utilities: error type, account-mapping validation, and
//! ClickHouse transaction row conversion.

use std::collections::HashMap;

use chrono::{Datelike, NaiveDate, Utc};
use rust_decimal::Decimal;
use thiserror::Error;
use uuid::Uuid;

use actuarial_math::error::ActuarialError;
use actuarial_math::integration::GeneratedTransaction;
use actuarial_math::product::ProductMappingConfig;

use crate::chart_of_accounts::ChartOfAccounts;
use crate::clickhouse_client::ClickhouseTransaction;
use crate::projection_accounting_bridge::AccountingBridgeError;

/// Errors that can occur during projection transaction generation or conversion.
#[derive(Error, Debug)]
pub enum ProjectionError {
    #[error("Account mappings unavailable for block {block_id}")]
    AccountMappingsUnavailable { block_id: Uuid },

    #[error("Account code not found for account_id {account_id}")]
    AccountCodeNotFound { account_id: Uuid },

    #[error("Calculation failed for policy {policy_id}")]
    CalculationFailed {
        policy_id: Uuid,
        #[source]
        source: ActuarialError,
    },

    #[error("Transaction generation failed for policy {policy_id}")]
    TransactionGenerationFailed {
        policy_id: Uuid,
        #[source]
        source: AccountingBridgeError,
    },

    #[error(
        "Decimal128(4) conversion failed for {field} ({value}) in transaction {transaction_id}"
    )]
    DecimalConversionFailed {
        transaction_id: Uuid,
        field: &'static str,
        value: String,
    },
}

/// Validate that every account code referenced by `config` exists in `chart`
/// and that declared `[[items]]` / `[[presentation]]` entries are well-formed.
pub fn validate_account_mappings(
    config: &ProductMappingConfig,
    chart: &ChartOfAccounts,
) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();

    // Sorted so a failing run reports identically each time.
    let mut codes: Vec<&String> = config.products.keys().collect();
    codes.sort();

    for product_code in codes {
        let section = &config.products[product_code];
        let mut categories: Vec<&String> = section.accounts.keys().collect();
        categories.sort();
        for category in categories {
            let account_code = &section.accounts[category];
            if chart.get_by_code(account_code).is_none() {
                problems.push(format!(
                    "product '{product_code}': category '{category}' maps to account \
                     '{account_code}', which is not in the chart of accounts"
                ));
            }
        }
    }

    for entry in &config.presentation {
        if chart.get_by_code(&entry.account).is_none() {
            problems.push(format!(
                "presentation entry for account '{}' — not in the chart of accounts",
                entry.account
            ));
        }
        if entry.statutory.is_none() && entry.gaap.is_none() && entry.tax.is_none() {
            problems.push(format!(
                "presentation entry for account '{}' states none of `statutory`, \
                 `gaap`, or `tax`; delete it rather than leaving an entry that says nothing",
                entry.account
            ));
        }
    }

    let mut block_codes: Vec<&String> = config.blocks.keys().collect();
    block_codes.sort();
    for block_code in block_codes {
        let overrides = &config.blocks[block_code];
        let mut categories: Vec<&String> = overrides.keys().collect();
        categories.sort();
        for category in categories {
            let account_code = &overrides[category];
            if chart.get_by_code(account_code).is_none() {
                problems.push(format!(
                    "block '{block_code}': category '{category}' maps to account \
                     '{account_code}', which is not in the chart of accounts"
                ));
            }
        }
    }

    let mut alm_categories: Vec<&String> = config.alm.accounts.keys().collect();
    alm_categories.sort();
    for category in alm_categories {
        let account_code = &config.alm.accounts[category];
        if chart.get_by_code(account_code).is_none() {
            problems.push(format!(
                "[alm]: category '{category}' maps to account '{account_code}', \
                 which is not in the chart of accounts"
            ));
        }
    }

    if !config.items.is_empty()
        && let Err(item_problems) = config.validate_items()
    {
        problems.extend(item_problems);
    }
    for entry in &config.items {
        if entry.account != actuarial_math::product::mappings::UNASSIGNED
            && chart.get_by_code(&entry.account).is_none()
        {
            problems.push(format!(
                "item '{}' maps to account '{}', which is not in the chart of accounts",
                entry.name, entry.account
            ));
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Metadata needed to bridge `GeneratedTransaction` (which only has a `Uuid` policy_id)
/// to the string-typed fields in [`ClickhouseTransaction`].
#[derive(Debug, Clone)]
pub struct PolicyMetadata {
    pub policy_number: String,
    pub product_type: String,
}

/// Convert generated transactions to [`ClickhouseTransaction`] rows.
///
/// Each `GeneratedTransaction` expands to one `ClickhouseTransaction` per journal entry.
/// Account IDs are resolved to codes and types via the chart. Policy metadata is looked
/// up from the provided map; missing entries fall back to the UUID string / "Unknown".
pub fn generated_to_clickhouse_transactions(
    transactions: &[GeneratedTransaction],
    chart: &ChartOfAccounts,
    policy_metadata: &HashMap<Uuid, PolicyMetadata>,
    start_date: NaiveDate,
) -> Result<Vec<ClickhouseTransaction>, ProjectionError> {
    let capacity: usize = transactions.iter().map(|t| t.entries.len()).sum();
    let mut rows = Vec::with_capacity(capacity);
    let now = Utc::now();

    for txn in transactions {
        let (policy_id_uuid, policy_number, product_type) = match txn.policy_id {
            Some(pid) if let Some(meta) = policy_metadata.get(&pid) => {
                (pid, meta.policy_number.clone(), meta.product_type.clone())
            }
            Some(pid) => (pid, pid.to_string(), "Unknown".to_string()),
            None => (
                Uuid::nil(),
                "AGGREGATE".to_string(),
                "Aggregate".to_string(),
            ),
        };

        let projection_month = compute_projection_month(start_date, txn.projection_date);

        for entry in &txn.entries {
            let account =
                chart
                    .get_by_id(&entry.account_id)
                    .ok_or(ProjectionError::AccountCodeNotFound {
                        account_id: entry.account_id,
                    })?;

            let account_type_i8 = account.account_type.to_clickhouse_i8();

            let debit = decimal_to_i128(entry.debit).ok_or_else(|| {
                ProjectionError::DecimalConversionFailed {
                    transaction_id: txn.transaction_id,
                    field: "debit",
                    value: entry.debit.to_string(),
                }
            })?;
            let credit = decimal_to_i128(entry.credit).ok_or_else(|| {
                ProjectionError::DecimalConversionFailed {
                    transaction_id: txn.transaction_id,
                    field: "credit",
                    value: entry.credit.to_string(),
                }
            })?;

            rows.push(ClickhouseTransaction {
                transaction_id: txn.transaction_id,
                projection_run_id: txn.projection_run_id.unwrap_or(Uuid::nil()),
                policy_id: policy_id_uuid,
                projection_date: txn.projection_date,
                transaction_timestamp: now,
                source: txn.source.clone(),
                description: Some(txn.description.clone()),
                account_code: account.account_code.clone(),
                account_type: account_type_i8,
                debit,
                credit,
                entry_description: entry.description.clone(),
                emitter_kind: entry
                    .emitter
                    .as_ref()
                    .map(|e| e.kind.to_string())
                    .unwrap_or_default(),
                emitter_id: entry
                    .emitter
                    .as_ref()
                    .map(|e| e.id.clone())
                    .unwrap_or_default(),
                sub_account: entry.sub_account.clone().unwrap_or_default(),
                policy_number: policy_number.clone(),
                product_type: product_type.clone(),
                projection_month,
            });
        }
    }

    Ok(rows)
}

/// Compute the projection month offset from a start date.
fn compute_projection_month(start_date: NaiveDate, projection_date: NaiveDate) -> u32 {
    let year_diff = projection_date.year() - start_date.year();
    let month_diff = projection_date.month() as i32 - start_date.month() as i32;
    let total = year_diff * 12 + month_diff;
    total.max(0) as u32
}

/// Convert a `rust_decimal::Decimal` to the `i128` representation used by ClickHouse
/// `Decimal128(4)`: value multiplied by 10,000, rounded half-away-from-zero at the
/// 4th decimal place. Returns `None` on overflow or if the scaled magnitude exceeds
/// ClickHouse `Decimal128(4)` (`10^38 - 1`).
fn decimal_to_i128(d: Decimal) -> Option<i128> {
    use rust_decimal::RoundingStrategy;
    let rounded = d.round_dp_with_strategy(4, RoundingStrategy::MidpointAwayFromZero);
    let scale_factor = 10_i128.checked_pow(4_u32.checked_sub(rounded.scale())?)?;
    let scaled = rounded.mantissa().checked_mul(scale_factor)?;
    (scaled.unsigned_abs() <= ClickhouseTransaction::MAX_DECIMAL128_SCALED as u128)
        .then_some(scaled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generated_to_clickhouse_transactions_unknown_account() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let unknown_id = Uuid::new_v4();
        let mut txn = GeneratedTransaction::new(
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            "test".to_string(),
            "test".to_string(),
        );
        txn.add_entry(actuarial_math::integration::GeneratedJournalEntry::debit(
            unknown_id,
            Decimal::from(100),
            Some("Test".to_string()),
        ));

        let result = generated_to_clickhouse_transactions(
            &[txn],
            &chart,
            &HashMap::new(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
        );

        assert!(result.is_err());
        match result.unwrap_err() {
            ProjectionError::AccountCodeNotFound { account_id } => {
                assert_eq!(account_id, unknown_id);
            }
            other => panic!("Expected AccountCodeNotFound, got: {other}"),
        }
    }

    #[test]
    fn test_generated_to_clickhouse_transactions_missing_metadata() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let cash_id = chart.get_by_code("00110100").unwrap().id;
        let policy_id = Uuid::new_v4();

        let mut txn = GeneratedTransaction::new(
            Uuid::new_v4(),
            Some(policy_id),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            "test".to_string(),
            "test".to_string(),
        );
        txn.add_entry(actuarial_math::integration::GeneratedJournalEntry::debit(
            cash_id,
            Decimal::from(100),
            Some("Test".to_string()),
        ));

        let ch_rows = generated_to_clickhouse_transactions(
            &[txn],
            &chart,
            &HashMap::new(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
        )
        .expect("Should succeed with fallback");

        assert_eq!(ch_rows.len(), 1);
        assert_eq!(ch_rows[0].policy_number, policy_id.to_string());
        assert_eq!(ch_rows[0].product_type, "Unknown");
    }

    #[test]
    fn test_generated_to_clickhouse_transactions_block_aggregate() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let cash_id = chart.get_by_code("00110100").unwrap().id;

        let mut txn = GeneratedTransaction::new(
            Uuid::new_v4(),
            None,
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            "test".to_string(),
            "aggregate".to_string(),
        );
        txn.add_entry(actuarial_math::integration::GeneratedJournalEntry::debit(
            cash_id,
            Decimal::from(100),
            Some("Test".to_string()),
        ));

        let ch_rows = generated_to_clickhouse_transactions(
            &[txn],
            &chart,
            &HashMap::new(),
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
        )
        .expect("Should succeed");

        assert_eq!(ch_rows.len(), 1);
        assert_eq!(ch_rows[0].policy_number, "AGGREGATE");
        assert_eq!(ch_rows[0].product_type, "Aggregate");
        assert_eq!(ch_rows[0].policy_id, Uuid::nil());
    }

    #[test]
    fn test_compute_projection_month() {
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        assert_eq!(compute_projection_month(start, start), 0);
        assert_eq!(
            compute_projection_month(start, NaiveDate::from_ymd_opt(2025, 1, 1).unwrap()),
            12
        );
        assert_eq!(
            compute_projection_month(start, NaiveDate::from_ymd_opt(2023, 12, 1).unwrap()),
            0
        );
    }

    #[test]
    fn test_decimal_to_i128_rounds_and_handles_full_decimal_range() {
        use std::str::FromStr;

        assert_eq!(decimal_to_i128(Decimal::from(100)), Some(1_000_000));
        assert_eq!(
            decimal_to_i128(Decimal::from_str("123.45").unwrap()),
            Some(1_234_500)
        );
        // Half-away-from-zero rounding at the 4th decimal (matches REQ-203).
        assert_eq!(
            decimal_to_i128(Decimal::from_str("0.00009").unwrap()),
            Some(1)
        );
        assert_eq!(
            decimal_to_i128(Decimal::from_str("-0.00009").unwrap()),
            Some(-1)
        );
        assert_eq!(
            decimal_to_i128(Decimal::from_str("1.99995").unwrap()),
            Some(20_000)
        );
        // Extreme Decimal::MAX and Decimal::MIN must neither panic nor silently zero.
        assert_eq!(
            decimal_to_i128(Decimal::MAX),
            Some(Decimal::MAX.mantissa() * 10_000)
        );
        assert_eq!(
            decimal_to_i128(Decimal::MIN),
            Some(Decimal::MIN.mantissa() * 10_000)
        );
    }

    #[test]
    fn validate_account_mappings_reports_a_code_missing_from_the_chart() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let config = ProductMappingConfig::parse(
            r#"
[products.GOOD]
kind = "term_life"
[products.GOOD.params]
term_years = 20
[products.GOOD.accounts]
cash = "A1010"
PremiumReceived = "R4010"

[products.BAD]
kind = "term_life"
[products.BAD.params]
term_years = 20
[products.BAD.accounts]
cash = "A1010"
coi_charge = "R99999"
"#,
        )
        .expect("valid TOML");

        let problems = validate_account_mappings(&config, &chart)
            .expect_err("a code absent from the chart must be reported");

        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("BAD"), "{problems:?}");
        assert!(problems[0].contains("coi_charge"), "{problems:?}");
        assert!(problems[0].contains("R99999"), "{problems:?}");
    }

    #[test]
    fn validate_account_mappings_reports_every_problem_not_just_the_first() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let config = ProductMappingConfig::parse(
            r#"
[products.A_PROD]
kind = "term_life"
[products.A_PROD.accounts]
cash = "NOPE1"
PremiumReceived = "NOPE2"

[products.B_PROD]
kind = "term_life"
[products.B_PROD.accounts]
cash = "NOPE3"

[blocks.GAAP]
PremiumReceived = "NOPE4"
"#,
        )
        .expect("valid TOML");

        let problems = validate_account_mappings(&config, &chart).expect_err("must report");
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].contains("A_PROD"), "{problems:?}");
        assert!(problems[1].contains("A_PROD"), "{problems:?}");
        assert!(problems[2].contains("B_PROD"), "{problems:?}");
        assert!(problems[3].contains("GAAP"), "{problems:?}");
    }

    #[test]
    fn validate_account_mappings_accepts_a_fully_charted_config() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let config = ProductMappingConfig::parse(
            r#"
[products.TERM_20]
kind = "term_life"
[products.TERM_20.params]
term_years = 20
[products.TERM_20.accounts]
cash = "A1010"
PremiumReceived = "R4010"
DeathClaim = "X5010"
SurrenderBenefit = "X5020"
ReserveChange = "L2010"

[blocks.GAAP]
PremiumReceived = "R4020"
"#,
        )
        .expect("valid TOML");

        assert!(validate_account_mappings(&config, &chart).is_ok());
    }

    #[test]
    fn repo_config_maps_only_to_accounts_that_exist() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("config/product_mappings.toml");
        let config = ProductMappingConfig::load_from_file(&path)
            .unwrap_or_else(|e| panic!("loading {}: {e}", path.display()));
        let chart = ChartOfAccounts::from_standard_accounts();

        if let Err(problems) = validate_account_mappings(&config, &chart) {
            panic!(
                "config/product_mappings.toml references accounts absent from the \
                 chart:\n  {}",
                problems.join("\n  ")
            );
        }
    }
}
