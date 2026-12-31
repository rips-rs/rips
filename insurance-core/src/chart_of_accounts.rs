//! Chart of Accounts — in-memory account registry backed by PostgreSQL.
//!
//! The chart of accounts is the backbone of the double-entry accounting system.
//! It defines every account that can appear in a journal entry, categorized by
//! type (Asset, Liability, Equity, Revenue, Expense).
//!
//! The canonical list of standard accounts lives in `config/chart_of_accounts.toml`
//! (embedded at compile time and verified by CI drift tests against
//! `config/product_mappings.toml` and `migrations/*.sql`).
//!
//! # Account Code Convention
//!
//! Legacy codes use a single-letter prefix (`A`/`L`/`E`/`R`/`X`); current
//! product-family accounts use the 8-digit `AA-BB-CC-DD` scheme.
//!
//! # Usage
//!
//! Load the chart once at startup and pass it by reference to sync code:
//!
//! ```ignore
//! let chart = ChartOfAccounts::load(pool).await?;
//! chart.initialize_standard_accounts().await?;
//!
//! // Sync lookups in hot path — no await needed
//! let cash = chart.get_by_code("A1010").unwrap();
//! ```

use std::collections::HashMap;
use std::sync::OnceLock;

use chrono::Utc;
use deadpool_postgres::Pool;
use serde::Deserialize;
use uuid::Uuid;

use crate::database::FromRow;
use crate::{Account, AccountType, InsuranceCoreError};

/// Embedded canonical Chart of Accounts seed (`config/chart_of_accounts.toml`).
pub const CANONICAL_COA_TOML: &str = include_str!("../../config/chart_of_accounts.toml");

/// One account entry from `config/chart_of_accounts.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StandardAccountSeed {
    pub code: String,
    pub description: String,
    #[serde(rename = "type")]
    pub account_type: AccountType,
}

#[derive(Debug, Deserialize)]
struct ChartOfAccountsSeedFile {
    accounts: Vec<StandardAccountSeed>,
}

/// Parse a Chart of Accounts TOML seed string into ordered [`StandardAccountSeed`] entries.
pub fn parse_seed_toml(toml_str: &str) -> Result<Vec<StandardAccountSeed>, InsuranceCoreError> {
    let parsed: ChartOfAccountsSeedFile =
        toml::from_str(toml_str).map_err(|e| InsuranceCoreError::Configuration {
            reason: format!("failed to parse chart_of_accounts.toml: {e}"),
        })?;
    Ok(parsed.accounts)
}

/// Returns the canonical standard accounts loaded from `config/chart_of_accounts.toml`.
pub fn standard_accounts() -> &'static [StandardAccountSeed] {
    static CACHE: OnceLock<Vec<StandardAccountSeed>> = OnceLock::new();
    CACHE.get_or_init(|| {
        parse_seed_toml(CANONICAL_COA_TOML)
            .expect("embedded config/chart_of_accounts.toml must be valid TOML")
    })
}

/// Render an idempotent PostgreSQL `INSERT ... ON CONFLICT DO NOTHING` script
/// from a slice of [`StandardAccountSeed`] entries.
pub fn render_seed_sql(seeds: &[StandardAccountSeed]) -> String {
    let mut sql = String::from(
        "-- Generated from config/chart_of_accounts.toml\n\
         INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at)\n\
         VALUES\n",
    );
    for (i, seed) in seeds.iter().enumerate() {
        let escaped_desc = seed.description.replace('\'', "''");
        let sep = if i + 1 == seeds.len() { "" } else { "," };
        sql.push_str(&format!(
            "    (gen_random_uuid(), '{}', '{}', '{}', TRUE, NOW(), NOW()){}\n",
            seed.code, escaped_desc, seed.account_type, sep
        ));
    }
    sql.push_str("ON CONFLICT (account_code) DO NOTHING;\n");
    sql
}

/// Request to create a new account in the chart of accounts.
pub struct AccountRequest {
    /// Unique code identifying the account (e.g., "A1010"). Must be unique across
    /// the chart and match the prefix convention (A/L/E/R/X) or 8-digit AA-BB-CC-DD scheme.
    pub account_code: String,
    /// Human-readable description of the account's purpose.
    pub description: String,
    /// Classification that determines the account's normal balance direction
    /// and financial statement placement.
    pub account_type: AccountType,
}

/// In-memory account registry backed by PostgreSQL.
///
/// [`ChartOfAccounts`] loads all active accounts into dual `HashMap`s on construction,
/// providing O(1) lookup by either account code or UUID. This design keeps the hot
/// path (transaction validation) entirely synchronous — no database round-trips are
/// needed once the chart is loaded.
///
/// The cache can be refreshed at any time via [`refresh`](Self::refresh) to pick up
/// accounts added by other processes.
pub struct ChartOfAccounts {
    pool: Option<Pool>,
    by_code: HashMap<String, Account>,
    by_id: HashMap<Uuid, Account>,
}

impl ChartOfAccounts {
    /// Load all active accounts from the database into memory.
    pub async fn load(pool: Pool) -> Result<Self, InsuranceCoreError> {
        let mut coa = Self {
            pool: Some(pool),
            by_code: HashMap::new(),
            by_id: HashMap::new(),
        };
        coa.refresh().await?;
        Ok(coa)
    }

    /// Reload all accounts (including inactive ones) from the database, replacing the in-memory cache.
    pub async fn refresh(&mut self) -> Result<(), InsuranceCoreError> {
        let pool = self
            .pool
            .as_ref()
            .ok_or_else(|| InsuranceCoreError::NoDatabasePool)?;

        let client = pool
            .get()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        let rows = client
            .query(
                "SELECT id, account_code, description, account_type, is_active, created_at, updated_at \
                 FROM chart_of_accounts",
                &[],
            )
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        let mut by_code = HashMap::new();
        let mut by_id = HashMap::new();
        for row in &rows {
            let account =
                Account::from_row(row).map_err(|e| InsuranceCoreError::Database(e.into()))?;
            by_code.insert(account.account_code.clone(), account.clone());
            by_id.insert(account.id, account);
        }

        self.by_code = by_code;
        self.by_id = by_id;
        Ok(())
    }

    /// Look up an account by its code (e.g., "A1010"). Returns `None` if not found.
    pub fn get_by_code(&self, code: &str) -> Option<&Account> {
        self.by_code.get(code)
    }

    /// Look up an account by its UUID. Returns `None` if not found.
    pub fn get_by_id(&self, id: &Uuid) -> Option<&Account> {
        self.by_id.get(id)
    }

    /// Iterate over all active cached accounts (preserving active-account digest behavior).
    pub fn all_accounts(&self) -> impl Iterator<Item = &Account> {
        self.by_code.values().filter(|a| a.is_active)
    }

    /// Iterate over all cached accounts, including inactive ones.
    pub fn all_accounts_including_inactive(&self) -> impl Iterator<Item = &Account> {
        self.by_code.values()
    }

    /// Number of accounts in the cache.
    pub fn len(&self) -> usize {
        self.by_code.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.by_code.is_empty()
    }

    /// Insert a new account into the database and update the in-memory cache.
    ///
    /// The account is assigned a new UUID and marked active. Both the `by_code`
    /// and `by_id` caches are updated atomically with the database write.
    pub async fn add_account(
        &mut self,
        request: AccountRequest,
    ) -> Result<Account, InsuranceCoreError> {
        let pool = self
            .pool
            .as_ref()
            .ok_or_else(|| InsuranceCoreError::NoDatabasePool)?;

        let client = pool
            .get()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        let id = Uuid::new_v4();
        let now = Utc::now();
        let account_type_str = request.account_type.to_string();

        client
            .execute(
                "INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, true, $5, $6)",
                &[
                    &id,
                    &request.account_code,
                    &request.description,
                    &account_type_str,
                    &now,
                    &now,
                ],
            )
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        let account = Account {
            id,
            account_code: request.account_code,
            description: request.description,
            account_type: request.account_type,
            is_active: true,
            created_at: now,
            updated_at: now,
        };

        self.by_code
            .insert(account.account_code.clone(), account.clone());
        self.by_id.insert(account.id, account.clone());

        Ok(account)
    }

    /// Idempotently insert the standard chart of accounts used by the insurance system.
    ///
    /// Uses a single multi-row `INSERT ... ON CONFLICT DO NOTHING` so all standard
    /// accounts are seeded in one round-trip, and is safe to call repeatedly.
    /// Returns the number of accounts actually inserted (0 if all already existed).
    pub async fn initialize_standard_accounts(&mut self) -> Result<usize, InsuranceCoreError> {
        let pool = self
            .pool
            .as_ref()
            .ok_or_else(|| InsuranceCoreError::NoDatabasePool)?;

        let client = pool
            .get()
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        let standard = standard_accounts();
        if standard.is_empty() {
            self.refresh().await?;
            return Ok(0);
        }

        let now = Utc::now();
        let rows_data: Vec<(Uuid, &str, &str, String)> = standard
            .iter()
            .map(|seed| {
                (
                    Uuid::new_v4(),
                    seed.code.as_str(),
                    seed.description.as_str(),
                    seed.account_type.to_string(),
                )
            })
            .collect();

        let sql = build_standard_accounts_insert_sql(rows_data.len());
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            Vec::with_capacity(1 + rows_data.len() * 4);
        params.push(&now);
        for (id, code, desc, account_type_str) in &rows_data {
            params.push(id);
            params.push(code);
            params.push(desc);
            params.push(account_type_str);
        }

        let rows_affected = client
            .execute(&sql, &params)
            .await
            .map_err(|e| InsuranceCoreError::Database(e.into()))?;

        // Refresh cache to pick up all accounts (including pre-existing and inactive ones)
        self.refresh().await?;

        Ok(rows_affected as usize)
    }

    /// Create an in-memory `ChartOfAccounts` from an explicit TOML seed string.
    pub fn from_seed_toml(toml_str: &str) -> Result<Self, InsuranceCoreError> {
        let seeds = parse_seed_toml(toml_str)?;
        Ok(Self::from_seeds(&seeds))
    }

    /// Create a `ChartOfAccounts` populated with the canonical standard accounts
    /// from `config/chart_of_accounts.toml`.
    /// No database pool — purely in-memory. Suitable for `rips-engine` which doesn't connect to PostgreSQL.
    pub fn from_standard_accounts() -> Self {
        Self::from_seeds(standard_accounts())
    }

    fn from_seeds(seeds: &[StandardAccountSeed]) -> Self {
        let now = Utc::now();
        let accounts: Vec<Account> = seeds
            .iter()
            .map(|seed| Account {
                id: Uuid::new_v4(),
                account_code: seed.code.clone(),
                description: seed.description.clone(),
                account_type: seed.account_type,
                is_active: true,
                created_at: now,
                updated_at: now,
            })
            .collect();
        Self::from_accounts(accounts)
    }

    pub fn from_accounts(accounts: Vec<Account>) -> Self {
        let mut by_code = HashMap::new();
        let mut by_id = HashMap::new();
        for account in accounts {
            by_code.insert(account.account_code.clone(), account.clone());
            by_id.insert(account.id, account);
        }
        Self {
            pool: None,
            by_code,
            by_id,
        }
    }
}

fn build_standard_accounts_insert_sql(count: usize) -> String {
    let mut sql = String::from(
        "INSERT INTO chart_of_accounts (id, account_code, description, account_type, is_active, created_at, updated_at) VALUES ",
    );
    for i in 0..count {
        if i > 0 {
            sql.push_str(", ");
        }
        let base = 2 + i * 4;
        sql.push_str(&format!(
            "(${}, ${}, ${}, ${}, true, $1, $1)",
            base,
            base + 1,
            base + 2,
            base + 3
        ));
    }
    sql.push_str(" ON CONFLICT (account_code) DO NOTHING");
    sql
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use super::*;

    /// The two counterparts a UL projection needs. A charge deducted from
    /// account value is not cash on either leg, and a policy loan is an asset
    /// in its own right (SSAP No. 49). Without these the flows would have to
    /// settle against cash. See migration 20260913000001.
    #[test]
    fn the_policy_counterparts_exist_with_the_right_types() {
        let chart = ChartOfAccounts::from_standard_accounts();

        let av = chart
            .get_by_code("L2060")
            .expect("L2060 Policyholder Account Values must exist");
        assert_eq!(av.account_type, AccountType::Liability);

        let loans = chart
            .get_by_code("A1150")
            .expect("A1150 Policy Loans must exist");
        assert_eq!(loans.account_type, AccountType::Asset);

        // Not the same thing as the reserve. The reserve is a valuation; the
        // account value is the balance the contract defines.
        assert!(chart.get_by_code("L2010").is_some());
        assert_ne!(av.id, chart.get_by_code("L2010").unwrap().id);
    }

    #[test]
    fn suspense_is_a_balance_sheet_account() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let suspense = chart
            .get_by_code("A1090")
            .expect("A1090 must exist for unmapped cash flows to have a home");
        assert_eq!(suspense.account_type, AccountType::Asset);
    }

    /// Wave 4 (C3): canonical `config/chart_of_accounts.toml` has unique codes,
    /// non-empty descriptions, and renders valid idempotent seed SQL.
    #[test]
    fn canonical_coa_seed_has_unique_codes_and_valid_types() {
        let seeds = standard_accounts();
        assert!(!seeds.is_empty(), "canonical CoA seed must not be empty");
        let mut seen = BTreeSet::new();
        for seed in seeds {
            assert!(
                !seed.code.trim().is_empty(),
                "account code must not be empty"
            );
            assert!(
                !seed.description.trim().is_empty(),
                "account {} description must not be empty",
                seed.code
            );
            assert!(
                seen.insert(seed.code.as_str()),
                "duplicate account code {} in config/chart_of_accounts.toml",
                seed.code
            );
        }
        let sql = render_seed_sql(seeds);
        assert!(sql.contains("INSERT INTO chart_of_accounts"));
        assert!(sql.contains("ON CONFLICT (account_code) DO NOTHING;"));
    }

    /// Wave 4 (C3) CI drift gate: every account code referenced in
    /// `config/product_mappings.toml` must exist in `config/chart_of_accounts.toml`.
    #[test]
    fn product_mappings_account_codes_exist_in_canonical_coa() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let pm_raw = include_str!("../../config/product_mappings.toml");
        let pm: toml::Value =
            toml::from_str(pm_raw).expect("config/product_mappings.toml must parse");

        let mut missing = Vec::new();
        for section in ["products", "product_templates", "blocks"] {
            if let Some(table) = pm.get(section).and_then(|v| v.as_table()) {
                for (name, cfg) in table {
                    if let Some(accts) = cfg.get("accounts").and_then(|v| v.as_table()) {
                        for (cat, code_val) in accts {
                            if let Some(code) = code_val.as_str()
                                && chart.get_by_code(code).is_none()
                            {
                                missing.push(format!("{section}.{name}.{cat} -> {code}"));
                            }
                        }
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "product_mappings.toml references accounts missing from config/chart_of_accounts.toml: {missing:?}"
        );
    }

    #[test]
    fn canonical_coa_rejects_memo_account_type_and_docs_do_not_advertise_it() {
        let header = CANONICAL_COA_TOML
            .lines()
            .find(|l| l.contains("Valid account types:"))
            .expect("header should document valid account types");
        assert!(
            !header.contains("Memo"),
            "chart_of_accounts.toml header must not list unsupported Memo type: {header}"
        );
        let bad = r#"
[[accounts]]
code = "99999999"
description = "Invalid Memo"
type = "Memo"
"#;
        assert!(
            parse_seed_toml(bad).is_err(),
            "parse_seed_toml must reject unsupported type = \"Memo\""
        );
    }

    /// Wave 4 (C3) CI drift gate: every active `INSERT INTO chart_of_accounts`
    /// account in `migrations/*.sql` must exist in `config/chart_of_accounts.toml`
    /// with the exact same `AccountType`.
    #[test]
    fn sql_migrations_active_accounts_match_canonical_coa() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let migrations_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../migrations");
        let mut paths: Vec<_> = std::fs::read_dir(&migrations_dir)
            .expect("migrations directory must exist")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sql"))
            .collect();
        paths.sort();

        // Track `(code -> account_type)` for all inserted rows and remove any
        // explicitly retired via `SET is_active = FALSE ... IN (...)`.
        let mut sql_active: BTreeMap<String, String> = BTreeMap::new();
        for path in &paths {
            let content = std::fs::read_to_string(path).expect("read migration");
            if !content.contains("chart_of_accounts") {
                continue;
            }
            for stmt in content.split(';') {
                let upper = stmt.to_ascii_uppercase();
                if upper.contains("INSERT INTO CHART_OF_ACCOUNTS") {
                    for (code, acct_type) in extract_sql_coa_inserts(stmt) {
                        sql_active.insert(code, acct_type);
                    }
                } else if upper.contains("UPDATE CHART_OF_ACCOUNTS")
                    && upper.contains("IS_ACTIVE = FALSE")
                {
                    for code in extract_sql_retired_codes(stmt) {
                        sql_active.remove(&code);
                    }
                }
            }
        }

        assert!(
            !sql_active.is_empty(),
            "expected active chart_of_accounts rows across migrations/*.sql"
        );

        let mut missing = Vec::new();
        let mut type_mismatches = Vec::new();
        for (code, sql_type) in &sql_active {
            match chart.get_by_code(code) {
                None => missing.push(format!("{code} ({sql_type})")),
                Some(acct) => {
                    let rust_type = acct.account_type.to_string();
                    if rust_type != *sql_type {
                        type_mismatches.push(format!("{code}: seed={rust_type} vs sql={sql_type}"));
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "active SQL migration accounts missing from config/chart_of_accounts.toml: {missing:?}"
        );
        assert!(
            type_mismatches.is_empty(),
            "account_type drift between config/chart_of_accounts.toml and migrations/*.sql: {type_mismatches:?}"
        );

        let mut missing_from_sql = Vec::new();
        for seed in standard_accounts() {
            if !sql_active.contains_key(&seed.code) {
                missing_from_sql.push(format!(
                    "{} ({}, {})",
                    seed.code, seed.description, seed.account_type
                ));
            }
        }
        assert!(
            missing_from_sql.is_empty(),
            "config/chart_of_accounts.toml accounts missing from migrations/*.sql: {missing_from_sql:?}"
        );
    }

    fn extract_sql_single_quoted_tokens(s: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i] == b'\'' {
                i += 1;
                let mut tok = String::new();
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            tok.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        tok.push(bytes[i] as char);
                        i += 1;
                    }
                }
                tokens.push(tok);
            } else {
                i += 1;
            }
        }
        tokens
    }

    fn is_valid_sql_account_type(s: &str) -> bool {
        matches!(s, "Asset" | "Liability" | "Equity" | "Revenue" | "Expense")
    }

    fn extract_sql_coa_inserts(stmt: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let tokens = extract_sql_single_quoted_tokens(stmt);
        // Each VALUES row has string literals `(..., 'CODE', 'DESC', 'TYPE', ...)`
        // in consecutive order. Scan for `'TYPE'` preceded by `'DESC'` and `'CODE'`.
        for w in tokens.windows(3) {
            if is_valid_sql_account_type(&w[2])
                && w[0].len() >= 4
                && w[0].len() <= 10
                && w[0]
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                out.push((w[0].clone(), w[2].clone()));
            }
        }
        out
    }

    fn extract_sql_retired_codes(stmt: &str) -> Vec<String> {
        extract_sql_single_quoted_tokens(stmt)
            .into_iter()
            .filter(|t| {
                t.len() >= 4
                    && t.len() <= 10
                    && t.chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            })
            .collect()
    }

    fn make_test_account(code: &str, account_type: AccountType) -> Account {
        let now = Utc::now();
        Account {
            id: Uuid::new_v4(),
            account_code: code.to_string(),
            description: format!("Test {}", code),
            account_type,
            is_active: true,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn test_get_by_code() {
        let acct = make_test_account("A1010", AccountType::Asset);
        let expected_id = acct.id;
        let chart = ChartOfAccounts::from_accounts(vec![acct]);

        let found = chart.get_by_code("A1010").unwrap();
        assert_eq!(found.id, expected_id);
        assert_eq!(found.account_code, "A1010");
        assert_eq!(found.account_type, AccountType::Asset);
    }

    #[test]
    fn test_get_by_id() {
        let acct = make_test_account("L2010", AccountType::Liability);
        let id = acct.id;
        let chart = ChartOfAccounts::from_accounts(vec![acct]);

        let found = chart.get_by_id(&id).unwrap();
        assert_eq!(found.account_code, "L2010");
        assert_eq!(found.account_type, AccountType::Liability);
    }

    #[test]
    fn test_get_nonexistent() {
        let chart =
            ChartOfAccounts::from_accounts(vec![make_test_account("A1010", AccountType::Asset)]);

        assert!(chart.get_by_code("ZZZZZ").is_none());
        assert!(chart.get_by_id(&Uuid::new_v4()).is_none());
    }

    #[test]
    fn inactive_accounts_are_resolvable_by_code_while_all_accounts_stays_active_only() {
        let active = make_test_account("10111010", AccountType::Asset);
        let mut inactive = make_test_account("99999999", AccountType::Expense);
        inactive.is_active = false;
        let inactive_id = inactive.id;

        let chart = ChartOfAccounts::from_accounts(vec![active, inactive]);
        // Direct lookup finds inactive account (enabling AccountInactive error instead of AccountNotFound)
        assert!(!chart.get_by_code("99999999").unwrap().is_active);
        assert!(!chart.get_by_id(&inactive_id).unwrap().is_active);

        // all_accounts() yields only active accounts so chart digests remain unchanged
        let active_codes: Vec<&str> = chart
            .all_accounts()
            .map(|a| a.account_code.as_str())
            .collect();
        assert_eq!(active_codes, vec!["10111010"]);
        assert_eq!(chart.all_accounts_including_inactive().count(), 2);

        let sql = build_standard_accounts_insert_sql(standard_accounts().len());
        assert!(sql.starts_with("INSERT INTO chart_of_accounts"));
        assert!(sql.ends_with("ON CONFLICT (account_code) DO NOTHING"));
    }
}
