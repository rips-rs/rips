//! Shared schema- and database-isolation test harness for `insurance-core`
//! PostgreSQL and ClickHouse integration tests (`CORE-12`).
//!
//! Every `#[ignore]`d integration test receives its own UUID-named PostgreSQL
//! schema (`test_<uuid>`) and/or disposable ClickHouse database (`test_<uuid>`),
//! seeded from the repository's root `migrations/*.sql` and
//! `migrations/clickhouse/*.sql` files, and torn down via explicit async
//! `DROP SCHEMA IF EXISTS ... CASCADE` / `DROP DATABASE IF EXISTS ...` on both
//! normal completion and panic (never executing async work inside synchronous
//! `Drop`).

#![allow(dead_code)]

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use deadpool_postgres::{Hook, HookError, Pool, Runtime};
use tokio_postgres::NoTls;
use uuid::Uuid;

use insurance_core::{
    ClickhouseClientImpl, ClickhouseConfig, DatabaseConfig, DatabaseError, DatabaseManager,
};

const BASE62_ALPHABET: &[u8; 62] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Build a deterministic SQL-safe identifier `test_<32_lower_hex>` from `id`.
pub fn isolated_identifier(id: Uuid) -> String {
    let ident = format!("test_{}", id.simple());
    validate_sql_identifier(&ident).expect("UUID-derived test identifier must be valid SQL");
    ident
}

/// Validate that `ident` is a safe unquoted PostgreSQL / ClickHouse identifier
/// (`[a-z_][a-z0-9_]*`, length `1..=63`).
pub fn validate_sql_identifier(ident: &str) -> Result<&str, String> {
    if ident.is_empty() || ident.len() > 63 {
        return Err(format!(
            "SQL identifier length must be in 1..=63, got {} ('{ident}')",
            ident.len()
        ));
    }
    let mut chars = ident.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_lowercase() || first == '_') {
        return Err(format!(
            "SQL identifier must start with [a-z_], got '{ident}'"
        ));
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        return Err(format!(
            "SQL identifier must contain only [a-z0-9_], got '{ident}'"
        ));
    }
    Ok(ident)
}

/// Generate a collision-free identifier `<PREFIX>_<32_hex_uuid>` suitable for
/// `VARCHAR(50)` columns (`block_code`, `plancode`, `policy_number`) and
/// ClickHouse `String` keys.
pub fn unique_code(prefix: &str) -> String {
    let trimmed = prefix.trim_end_matches('_');
    let code = format!("{trimmed}_{}", Uuid::new_v4().simple());
    assert!(
        code.len() <= 50,
        "unique_code('{prefix}') produced {} chars (> 50): {code}",
        code.len()
    );
    code
}

/// Generate a 20-character account code (`<PREFIX_CHAR><19_base62_chars>`) from a
/// fresh 128-bit UUIDv4, fitting `chart_of_accounts.account_code VARCHAR(20)`
/// while preserving >113 bits of per-call entropy.
pub fn unique_account_code(prefix_char: char) -> String {
    encode_account_code_from_uuid(prefix_char, Uuid::new_v4())
}

/// Pure helper encoding `id` into `<prefix_char><19_base62_chars>` (20 chars).
pub fn encode_account_code_from_uuid(prefix_char: char, id: Uuid) -> String {
    assert!(
        matches!(prefix_char, 'A' | 'L' | 'E' | 'R' | 'X'),
        "account_code prefix must follow A/L/E/R/X convention, got '{prefix_char}'"
    );
    let mut n = id.as_u128();
    let mut out = String::with_capacity(20);
    out.push(prefix_char);
    for _ in 0..19 {
        let idx = (n % 62) as usize;
        out.push(BASE62_ALPHABET[idx] as char);
        n /= 62;
    }
    out
}

/// Pin-boxed future wrapper that catches unwinding panics on every `poll` step
/// without any `unsafe` code or external crate dependency.
struct CatchUnwindFuture<F>(Pin<Box<F>>);

impl<F: Future> Future for CatchUnwindFuture<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.0.as_mut().poll(cx))) {
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

/// Run `body` and guarantee `teardown` runs asynchronously afterward on both
/// normal return and panic before re-raising any panic.
pub async fn run_with_async_teardown<F, Fut, C, CFut, T>(body: F, teardown: C) -> T
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
    C: FnOnce() -> CFut,
    CFut: Future<Output = ()>,
{
    let result = CatchUnwindFuture(Box::pin(body())).await;
    teardown().await;
    match result {
        Ok(value) => value,
        Err(panic_payload) => std::panic::resume_unwind(panic_payload),
    }
}

/// Resolve PostgreSQL test connection config from `TEST_DATABASE_URL`, falling
/// back to `DATABASE_URL` / `DB_*` only when `allow_database_url_fallback` is
/// `true` (i.e. inside `#[ignore]`d integration test runs).
pub fn resolve_pg_test_config_from_vars<F>(
    allow_database_url_fallback: bool,
    get_var: F,
) -> Result<DatabaseConfig, DatabaseError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(test_url) = get_var("TEST_DATABASE_URL").filter(|v| !v.trim().is_empty()) {
        return DatabaseConfig::from_vars(|key| match key {
            "DATABASE_URL" => Some(test_url.clone()),
            // `TEST_DATABASE_URL` takes full precedence over ambient `DB_*` overrides.
            "DB_HOST" | "DB_PORT" | "DB_NAME" | "DB_USERNAME" | "DB_PASSWORD" | "DB_SSL_MODE" => {
                None
            }
            other => get_var(other),
        });
    }

    if allow_database_url_fallback {
        DatabaseConfig::from_vars(get_var)
    } else {
        Err(DatabaseError::ConfigError(
            "TEST_DATABASE_URL is not set (DATABASE_URL fallback is restricted to #[ignore]d runs)"
                .to_string(),
        ))
    }
}

/// Resolve ClickHouse test connection config from `TEST_CLICKHOUSE_URL` (and
/// optional `TEST_CLICKHOUSE_USERNAME` / `TEST_CLICKHOUSE_PASSWORD`), falling
/// back to `CLICKHOUSE_URL` only when `allow_clickhouse_url_fallback` is `true`,
/// and binding the client to `isolated_database`.
pub fn resolve_ch_test_config_from_vars<F>(
    allow_clickhouse_url_fallback: bool,
    isolated_database: &str,
    get_var: F,
) -> Result<ClickhouseConfig, String>
where
    F: Fn(&str) -> Option<String>,
{
    validate_sql_identifier(isolated_database)?;

    let url = if let Some(test_url) =
        get_var("TEST_CLICKHOUSE_URL").filter(|v| !v.trim().is_empty())
    {
        test_url
    } else if allow_clickhouse_url_fallback {
        get_var("CLICKHOUSE_URL")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "http://localhost:8123".to_string())
    } else {
        return Err(
            "TEST_CLICKHOUSE_URL is not set (CLICKHOUSE_URL fallback is restricted to #[ignore]d runs)"
                .to_string(),
        );
    };

    let username = get_var("TEST_CLICKHOUSE_USERNAME")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| get_var("CLICKHOUSE_USERNAME").filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "rips".to_string());

    let password = get_var("TEST_CLICKHOUSE_PASSWORD")
        .or_else(|| get_var("CLICKHOUSE_PASSWORD"))
        .unwrap_or_else(|| "rips_test".to_string());

    Ok(ClickhouseConfig {
        url,
        database: isolated_database.to_string(),
        username,
        password,
    })
}

/// Workspace root `migrations/` directory path.
pub fn workspace_migrations_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../migrations")
}

/// Load all root PostgreSQL `migrations/*.sql` files in sorted filename order
/// (excluding subdirectories such as `migrations/clickhouse/`).
pub fn load_postgres_migrations() -> Vec<(String, String)> {
    let dir = workspace_migrations_dir();
    let mut entries: Vec<(String, PathBuf)> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("Failed to read PostgreSQL migrations dir {dir:?}: {e}"))
        .filter_map(|res| {
            let entry = res.ok()?;
            let file_type = entry.file_type().ok()?;
            if !file_type.is_file() {
                return None;
            }
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("sql") {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            Some((name, path))
        })
        .collect();

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    entries
        .into_iter()
        .map(|(name, path)| {
            let sql = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("Failed to read migration {path:?}: {e}"));
            (name, sql)
        })
        .collect()
}

/// Build a `deadpool_postgres::Pool` whose connections always configure
/// `SET search_path TO <schema>, public` via `post_create` and `post_recycle` hooks.
fn build_schema_isolated_pg_pool(config: &DatabaseConfig, schema: &str) -> Pool {
    validate_sql_identifier(schema).expect("isolated schema name must be valid SQL identifier");
    let set_search_path = format!("SET search_path TO {schema}, public");
    let set_on_create = set_search_path.clone();
    let set_on_recycle = set_search_path;

    let pool_cfg = config.to_deadpool_config();
    pool_cfg
        .builder(NoTls)
        .unwrap_or_else(|e| panic!("Failed to construct deadpool builder: {e}"))
        .runtime(Runtime::Tokio1)
        .post_create(Hook::async_fn(move |client, _| {
            let sql = set_on_create.clone();
            Box::pin(async move { client.batch_execute(&sql).await.map_err(HookError::Backend) })
        }))
        .post_recycle(Hook::async_fn(move |client, _| {
            let sql = set_on_recycle.clone();
            Box::pin(async move { client.batch_execute(&sql).await.map_err(HookError::Backend) })
        }))
        .build()
        .unwrap_or_else(|e| panic!("Failed to build isolated PostgreSQL pool: {e}"))
}

/// Execute `test_fn` against a fresh PostgreSQL schema `test_<uuid>` seeded with
/// all root `migrations/*.sql` files and `SET search_path TO test_<uuid>, public`
/// on every pooled connection. Guarantees explicit async
/// `DROP SCHEMA IF EXISTS test_<uuid> CASCADE` on both success and panic.
pub async fn with_isolated_pg_schema<F, Fut>(test_fn: F)
where
    F: FnOnce(Pool) -> Fut,
    Fut: Future<Output = ()>,
{
    dotenvy::dotenv().ok();
    let config =
        resolve_pg_test_config_from_vars(true, |k| std::env::var(k).ok()).unwrap_or_else(|e| {
            panic!(
                "Failed to resolve PostgreSQL test configuration: {e}\n\
                 Hint: set TEST_DATABASE_URL (or DATABASE_URL for --ignored runs)."
            )
        });

    let admin_db = DatabaseManager::new(config.clone())
        .await
        .unwrap_or_else(|e| {
            panic!(
                "Failed to connect to PostgreSQL: {e}\n\
                 Hint: set TEST_DATABASE_URL (or DATABASE_URL) to a reachable PostgreSQL (see AGENTS.md §6)."
            )
        });

    let schema = isolated_identifier(Uuid::new_v4());
    {
        let admin_client = admin_db
            .pool()
            .get()
            .await
            .expect("Failed to obtain admin PostgreSQL client");
        admin_client
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap_or_else(|e| panic!("Failed to CREATE SCHEMA {schema}: {e}"));
    }

    let isolated_pool = build_schema_isolated_pg_pool(&config, &schema);
    let cleanup_pool = isolated_pool.clone();
    let admin_pool = admin_db.pool().clone();
    let cleanup_schema = schema.clone();

    run_with_async_teardown(
        || async move {
            {
                let client = isolated_pool
                    .get()
                    .await
                    .expect("Failed to obtain isolated PostgreSQL client for migrations");
                for (name, sql) in load_postgres_migrations() {
                    client
                        .batch_execute(&sql)
                        .await
                        .unwrap_or_else(|e| {
                            panic!(
                                "PostgreSQL migration '{name}' failed in isolated schema '{schema}': {e}"
                            )
                        });
                }
            }
            test_fn(isolated_pool).await;
        },
        || async move {
            cleanup_pool.close();
            if let Ok(admin_client) = admin_pool.get().await
                && let Err(e) = admin_client
                    .batch_execute(&format!("DROP SCHEMA IF EXISTS {cleanup_schema} CASCADE"))
                    .await
            {
                eprintln!(
                    "warning: failed to drop isolated PostgreSQL schema {cleanup_schema}: {e}"
                );
            }
        },
    )
    .await;
}

/// Tokenize a ClickHouse `.sql` migration file into single executable statements
/// for `target_db`:
/// - Strips `-- ...` line comments and `/* ... */` block comments outside quotes
/// - Preserves `'...'` string literals (including `''` and `\'` escapes) and
///   `` `...` `` quoted identifiers so semicolons/comments inside `COMMENT '...'`
///   never split or corrupt statements
/// - Rewrites standalone `projections.` database qualifiers outside quotes to
///   `<target_db>.`
/// - Drops `CREATE DATABASE ...`, `USE ...`, and stateless-HTTP-incompatible
///   session `SET ...` statements
pub fn prepare_clickhouse_migration_statements(sql: &str, target_db: &str) -> Vec<String> {
    validate_sql_identifier(target_db).expect("target ClickHouse database must be valid SQL");

    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut current = String::new();
    let mut raw_statements = Vec::new();

    let is_ident_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

    while i < len {
        let b = bytes[i];

        // Single-line `-- ...` comment outside quotes
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block `/* ... */` comment outside quotes
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            current.push(' ');
            continue;
        }

        // Single-quoted string literal `'...'`
        if b == b'\'' {
            current.push('\'');
            i += 1;
            while i < len {
                let ch = sql[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
                if ch == '\\' && i < len {
                    let escaped = sql[i..].chars().next().unwrap();
                    current.push(escaped);
                    i += escaped.len_utf8();
                } else if ch == '\'' {
                    if i < len && bytes[i] == b'\'' {
                        current.push('\'');
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            continue;
        }

        // Backtick-quoted identifier `` `...` ``
        if b == b'`' {
            current.push('`');
            i += 1;
            while i < len {
                let ch = sql[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
                if ch == '`' {
                    break;
                }
            }
            continue;
        }

        // Statement delimiter `;` outside quotes/comments
        if b == b';' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                raw_statements.push(trimmed.to_string());
            }
            current.clear();
            i += 1;
            continue;
        }

        // Rewrite standalone `projections.` -> `<target_db>.` outside quotes/comments
        const PROJECTIONS_DOT: &[u8] = b"projections.";
        if i + PROJECTIONS_DOT.len() <= len
            && bytes[i..i + PROJECTIONS_DOT.len()].eq_ignore_ascii_case(PROJECTIONS_DOT)
            && (i == 0 || !is_ident_char(bytes[i - 1]))
        {
            current.push_str(target_db);
            current.push('.');
            i += PROJECTIONS_DOT.len();
            continue;
        }

        let ch = sql[i..].chars().next().unwrap();
        current.push(ch);
        i += ch.len_utf8();
    }

    let trailing = current.trim();
    if !trailing.is_empty() {
        raw_statements.push(trailing.to_string());
    }

    raw_statements
        .into_iter()
        .filter(|stmt| !should_skip_clickhouse_statement(stmt))
        .collect()
}

fn should_skip_clickhouse_statement(stmt: &str) -> bool {
    let collapsed: String = stmt
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase();
    collapsed.starts_with("CREATE DATABASE ")
        || collapsed == "CREATE DATABASE"
        || collapsed.starts_with("USE ")
        || collapsed.starts_with("SET ")
}

/// Load and rewrite all root `migrations/clickhouse/*.sql` statements in sorted
/// filename order for `target_db`.
pub fn load_clickhouse_migration_statements(target_db: &str) -> Vec<(String, String)> {
    let dir = workspace_migrations_dir().join("clickhouse");
    let mut entries: Vec<(String, PathBuf)> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("Failed to read ClickHouse migrations dir {dir:?}: {e}"))
        .filter_map(|res| {
            let entry = res.ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("sql") {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            Some((name, path))
        })
        .collect();

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (name, path) in entries {
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("Failed to read ClickHouse migration {path:?}: {e}"));
        for stmt in prepare_clickhouse_migration_statements(&raw, target_db) {
            out.push((name.clone(), stmt));
        }
    }
    out
}

/// Execute `test_fn` against a disposable ClickHouse database `test_<uuid>`
/// seeded with all `migrations/clickhouse/*.sql` statements. Guarantees explicit
/// async `DROP DATABASE IF EXISTS test_<uuid>` on both success and panic.
pub async fn with_isolated_ch_db<F, Fut>(test_fn: F)
where
    F: FnOnce(ClickhouseClientImpl) -> Fut,
    Fut: Future<Output = ()>,
{
    dotenvy::dotenv().ok();
    let db_name = isolated_identifier(Uuid::new_v4());

    let admin_cfg = resolve_ch_test_config_from_vars(true, "default", |k| std::env::var(k).ok())
        .unwrap_or_else(|e| panic!("Failed to resolve ClickHouse test config: {e}"));
    let isolated_cfg = resolve_ch_test_config_from_vars(true, &db_name, |k| std::env::var(k).ok())
        .unwrap_or_else(|e| panic!("Failed to resolve isolated ClickHouse config: {e}"));

    let admin_client = ClickhouseClientImpl::from_config(admin_cfg);
    admin_client
        .raw_client()
        .query(&format!("CREATE DATABASE {db_name}"))
        .execute()
        .await
        .unwrap_or_else(|e| {
            panic!(
                "Failed to connect to ClickHouse or CREATE DATABASE {db_name}: {e}\n\
                 Hint: set TEST_CLICKHOUSE_URL (or CLICKHOUSE_URL) to a reachable ClickHouse (see AGENTS.md §6)."
            )
        });

    let isolated_client = ClickhouseClientImpl::from_config(isolated_cfg);
    let cleanup_db_name = db_name.clone();

    run_with_async_teardown(
        || async move {
            for (file, stmt) in load_clickhouse_migration_statements(&db_name) {
                isolated_client
                    .raw_client()
                    .query(&stmt)
                    .execute()
                    .await
                    .unwrap_or_else(|e| {
                        panic!(
                            "ClickHouse migration '{file}' failed in isolated database '{db_name}': {e}\nStatement:\n{stmt}"
                        )
                    });
            }
            test_fn(isolated_client).await;
        },
        || async move {
            if let Err(e) = admin_client
                .raw_client()
                .query(&format!("DROP DATABASE IF EXISTS {cleanup_db_name}"))
                .execute()
                .await
            {
                eprintln!(
                    "warning: failed to drop isolated ClickHouse database {cleanup_db_name}: {e}"
                );
            }
        },
    )
    .await;
}
