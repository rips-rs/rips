// insurance-core/src/database/mod.rs

use deadpool_postgres::{
    Config, ManagerConfig, Pool, PoolConfig, RecyclingMethod, Runtime, Timeouts,
};
use std::sync::LazyLock;
use std::time::Duration;
use thiserror::Error;
use tokio_postgres::{NoTls, Row};
use tracing::{error, info, warn};

/// Read a sensitive env var (password / API key / token), falling back to a
/// well-known dev default and emitting a `tracing::warn!` exactly once per
/// var per process when the fallback is used. Use only for the dev fallback
/// case — the warning is the operator's signal that production likely needs
/// the variable set explicitly.
///
/// Each `var` argument keeps its own latch (held in a static `LazyLock`) so
/// repeated calls for the same var across the program don't re-warn.
pub fn env_password_or_dev_fallback(var: &'static str, dev_default: &str) -> String {
    match std::env::var(var) {
        Ok(value) => value,
        Err(_) => {
            warn_dev_fallback_once(var);
            dev_default.to_string()
        }
    }
}

fn warn_dev_fallback_once(var: &'static str) {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static WARNED: LazyLock<Mutex<HashSet<&'static str>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    if let Ok(mut set) = WARNED.lock()
        && set.insert(var)
    {
        warn!(
            env_var = var,
            "{} not set; using insecure dev fallback. \
                 Set this variable explicitly in production deployments.",
            var
        );
    }
}

#[derive(Error, Debug)]
pub enum DatabaseError {
    #[error("Database connection failed: {0}")]
    ConnectionFailed(String),

    #[error("Pool error: {0}")]
    PoolError(#[from] deadpool_postgres::PoolError),

    #[error("PostgreSQL error: {0}")]
    PostgresError(#[from] tokio_postgres::Error),

    #[error("Configuration error: {0}")]
    ConfigError(String),

    #[error("Migration failed: {0}")]
    MigrationFailed(String),

    #[error("Database operation failed: {0}")]
    OperationFailed(String),

    #[error("ClickHouse error: {0}")]
    ClickHouse(#[from] clickhouse::error::Error),
}

pub type DatabaseResult<T> = Result<T, DatabaseError>;

#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub password: String,
    pub max_connections: u32,
    pub min_connections: u32,
    pub connect_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_lifetime: Duration,
    pub ssl_mode: String,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            host: "localhost".to_string(),
            port: 5432,
            database: "insurance_projections".to_string(),
            username: "projection_user".to_string(),
            password: "".to_string(),
            max_connections: 20,
            min_connections: 2,
            connect_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(600), // 10 minutes
            max_lifetime: Duration::from_secs(3600), // 1 hour
            ssl_mode: "prefer".to_string(),
        }
    }
}

impl DatabaseConfig {
    /// Load configuration from environment variables
    pub fn from_env() -> DatabaseResult<Self> {
        dotenvy::dotenv().ok(); // Load .env file if present
        Self::from_vars(|k| std::env::var(k).ok())
    }

    /// Load configuration using an injected variable lookup closure (for unit testing
    /// without mutating process environment variables), falling back to `DATABASE_URL`
    /// when individual `DB_*` variables are unset.
    pub fn from_vars<F>(get_var: F) -> DatabaseResult<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let parsed_url = match get_var("DATABASE_URL") {
            Some(raw) if !raw.trim().is_empty() => Some(parse_database_url(raw.trim())?),
            _ => None,
        };

        let host = get_var("DB_HOST")
            .or_else(|| parsed_url.as_ref().and_then(|u| u.host.clone()))
            .unwrap_or_else(|| "localhost".to_string());
        let port = match get_var("DB_PORT") {
            Some(p) => p
                .parse()
                .map_err(|e| DatabaseError::ConfigError(format!("Invalid DB_PORT: {}", e)))?,
            None => parsed_url.as_ref().and_then(|u| u.port).unwrap_or(5432),
        };
        let database = get_var("DB_NAME")
            .or_else(|| parsed_url.as_ref().and_then(|u| u.database.clone()))
            .unwrap_or_else(|| "rips".to_string());
        let username = get_var("DB_USERNAME")
            .or_else(|| parsed_url.as_ref().and_then(|u| u.username.clone()))
            .unwrap_or_else(|| "rips".to_string());
        let password = match get_var("DB_PASSWORD")
            .or_else(|| parsed_url.as_ref().and_then(|u| u.password.clone()))
        {
            Some(pw) => pw,
            None => {
                warn_dev_fallback_once("DB_PASSWORD");
                "rips_test".to_string()
            }
        };

        let max_connections = get_var("DB_MAX_CONNECTIONS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(20);
        let min_connections = get_var("DB_MIN_CONNECTIONS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        let connect_timeout = Duration::from_secs(
            get_var("DB_CONNECT_TIMEOUT")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
        );
        let idle_timeout = Duration::from_secs(
            get_var("DB_IDLE_TIMEOUT")
                .and_then(|v| v.parse().ok())
                .unwrap_or(600),
        );
        let max_lifetime = Duration::from_secs(
            get_var("DB_MAX_LIFETIME")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3600),
        );
        let ssl_mode = get_var("DB_SSL_MODE")
            .or_else(|| parsed_url.as_ref().and_then(|u| u.ssl_mode.clone()))
            .unwrap_or_else(|| "prefer".to_string());

        let config = Self {
            host,
            port,
            database,
            username,
            password,
            max_connections,
            min_connections,
            connect_timeout,
            idle_timeout,
            max_lifetime,
            ssl_mode,
        };
        config.validate_tls_support()?;

        info!(
            "Database config loaded: {}@{}:{}/{}",
            config.username, config.host, config.port, config.database
        );

        Ok(config)
    }

    /// Fail closed when `ssl_mode` requires TLS (`require`, `verify-ca`, `verify-full`)
    /// while TLS transport is unconfigured (`NoTls`), or when `ssl_mode` is unrecognized.
    pub fn validate_tls_support(&self) -> DatabaseResult<()> {
        match self.ssl_mode.trim().to_ascii_lowercase().as_str() {
            "disable" | "allow" | "prefer" => Ok(()),
            mode @ ("require" | "verify-ca" | "verify-full") => {
                Err(DatabaseError::ConfigError(format!(
                    "DB_SSL_MODE='{mode}' requires TLS, which is not configured (refusing plaintext NoTls downgrade)"
                )))
            }
            other => Err(DatabaseError::ConfigError(format!(
                "Unsupported DB_SSL_MODE='{other}' (expected disable, allow, prefer, require, verify-ca, or verify-full)"
            ))),
        }
    }

    /// Build the connection URL for PostgreSQL
    pub fn connection_url(&self) -> String {
        format!(
            "postgresql://{}:{}@{}:{}/{}?sslmode={}",
            self.username, self.password, self.host, self.port, self.database, self.ssl_mode
        )
    }

    /// Build connection URL without password for logging
    pub fn safe_connection_url(&self) -> String {
        format!(
            "postgresql://{}:***@{}:{}/{}?sslmode={}",
            self.username, self.host, self.port, self.database, self.ssl_mode
        )
    }

    /// Convert to deadpool-postgres Config
    pub fn to_deadpool_config(&self) -> Config {
        let mut cfg = Config::new();
        cfg.host = Some(self.host.clone());
        cfg.port = Some(self.port);
        cfg.dbname = Some(self.database.clone());
        cfg.user = Some(self.username.clone());
        cfg.password = Some(self.password.clone());
        cfg.connect_timeout = Some(self.connect_timeout);
        cfg.pool = Some(PoolConfig {
            max_size: self.max_connections.max(self.min_connections).max(1) as usize,
            timeouts: Timeouts {
                wait: Some(self.connect_timeout),
                create: Some(self.connect_timeout),
                recycle: Some(self.idle_timeout),
            },
            ..Default::default()
        });
        cfg.manager = Some(ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        });
        cfg
    }
}

#[derive(Default)]
struct ParsedDatabaseUrl {
    host: Option<String>,
    port: Option<u16>,
    database: Option<String>,
    username: Option<String>,
    password: Option<String>,
    ssl_mode: Option<String>,
}

fn parse_database_url(url: &str) -> DatabaseResult<ParsedDatabaseUrl> {
    let rest = url
        .strip_prefix("postgresql://")
        .or_else(|| url.strip_prefix("postgres://"))
        .ok_or_else(|| {
            DatabaseError::ConfigError(
                "Invalid DATABASE_URL: must start with postgres:// or postgresql://".to_string(),
            )
        })?;

    let (without_query, query) = match rest.split_once('?') {
        Some((base, q)) => (base, Some(q)),
        None => (rest, None),
    };

    let (authority, path) = match without_query.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (without_query, None),
    };

    let mut out = ParsedDatabaseUrl::default();
    let host_port = if let Some((userinfo, hp)) = authority.rsplit_once('@') {
        if let Some((user, pass)) = userinfo.split_once(':') {
            if !user.is_empty() {
                out.username = Some(user.to_string());
            }
            out.password = Some(pass.to_string());
        } else if !userinfo.is_empty() {
            out.username = Some(userinfo.to_string());
        }
        hp
    } else {
        authority
    };

    if !host_port.is_empty() {
        if let Some((h, p_str)) = host_port.rsplit_once(':') {
            if !h.is_empty() {
                out.host = Some(h.to_string());
            }
            if !p_str.is_empty() {
                out.port = Some(p_str.parse::<u16>().map_err(|e| {
                    DatabaseError::ConfigError(format!("Invalid port in DATABASE_URL: {e}"))
                })?);
            }
        } else {
            out.host = Some(host_port.to_string());
        }
    }

    if let Some(db) = path
        && !db.is_empty()
    {
        out.database = Some(db.to_string());
    }

    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k.eq_ignore_ascii_case("sslmode")
                && !v.is_empty()
            {
                out.ssl_mode = Some(v.to_string());
            }
        }
    }

    Ok(out)
}

pub struct DatabaseManager {
    pool: Pool,
    config: DatabaseConfig,
}

impl DatabaseManager {
    /// Create a new database manager with the given configuration
    pub async fn new(config: DatabaseConfig) -> DatabaseResult<Self> {
        config.validate_tls_support()?;
        info!("Connecting to database: {}", config.safe_connection_url());

        let pool_config = config.to_deadpool_config();
        let pool = pool_config
            .create_pool(Some(Runtime::Tokio1), NoTls)
            .map_err(|e| {
                error!("Failed to create connection pool: {}", e);
                DatabaseError::ConnectionFailed(e.to_string())
            })?;

        // Test the connection
        let client = pool.get().await.map_err(|e| {
            error!("Failed to get connection from pool: {}", e);
            DatabaseError::ConnectionFailed(e.to_string())
        })?;

        // Verify connection works
        client.query_one("SELECT 1", &[]).await.map_err(|e| {
            error!("Failed to execute test query: {}", e);
            DatabaseError::ConnectionFailed(e.to_string())
        })?;

        info!("Successfully connected to PostgreSQL database");

        Ok(Self { pool, config })
    }

    /// Create a database manager using environment configuration
    pub async fn from_env() -> DatabaseResult<Self> {
        let config = DatabaseConfig::from_env()?;
        Self::new(config).await
    }

    /// Get a reference to the connection pool
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Get a reference to the database configuration
    pub fn config(&self) -> &DatabaseConfig {
        &self.config
    }

    /// Test the database connection
    pub async fn test_connection(&self) -> DatabaseResult<()> {
        info!("Testing database connection...");

        let client = self.pool.get().await?;
        let row = client.query_one("SELECT 1", &[]).await?;
        let value: i32 = row.get(0);

        if value == 1 {
            info!("Database connection test successful");
            Ok(())
        } else {
            error!("Database connection test failed: unexpected result");
            Err(DatabaseError::OperationFailed(
                "Connection test failed".to_string(),
            ))
        }
    }

    /// Execute a simple query and return a single i32 value
    pub async fn query_one_i32(&self, query: &str) -> DatabaseResult<i32> {
        let client = self.pool.get().await?;
        let row = client.query_one(query, &[]).await?;
        Ok(row.get(0))
    }

    /// Get database version and basic info
    pub async fn get_database_info(&self) -> DatabaseResult<DatabaseInfo> {
        let client = self.pool.get().await?;

        let version_row = client.query_one("SELECT version()", &[]).await?;
        let version: String = version_row.get(0);

        let stats_row = client
            .query_one(
                "SELECT
                current_database() as db_name,
                current_user as current_user,
                inet_server_addr()::text as server_addr,
                inet_server_port() as server_port",
                &[],
            )
            .await?;

        let server_addr: Option<String> = stats_row.get("server_addr");

        Ok(DatabaseInfo {
            version,
            database_name: stats_row.get("db_name"),
            current_user: stats_row.get("current_user"),
            server_addr: server_addr.and_then(|s| s.parse().ok()),
            server_port: stats_row.get::<_, Option<i32>>("server_port").unwrap_or(0),
        })
    }

    /// Check if the database schema is initialized
    pub async fn check_schema_exists(&self) -> DatabaseResult<bool> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT EXISTS (
                SELECT FROM information_schema.tables
                WHERE table_schema = 'public'
                AND table_name = 'chart_of_accounts'
            )",
                &[],
            )
            .await?;

        let exists: bool = row.get(0);
        Ok(exists)
    }

    /// Close the database connection pool
    pub async fn close(self) {
        info!("Closing database connection pool");
        self.pool.close();
    }
}

/// Trait for types that can be constructed from a PostgreSQL row
pub trait FromRow: Sized {
    fn from_row(row: &Row) -> Result<Self, tokio_postgres::Error>;
}

#[derive(Debug)]
pub struct DatabaseInfo {
    pub version: String,
    pub database_name: String,
    pub current_user: String,
    pub server_addr: Option<std::net::IpAddr>,
    pub server_port: i32,
}

impl std::fmt::Display for DatabaseInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Database: {} | User: {} | Server: {}:{} | Version: {}",
            self.database_name,
            self.current_user,
            self.server_addr
                .map_or("unknown".to_string(), |addr| addr.to_string()),
            self.server_port,
            self.version
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_database_config_from_vars_and_database_url() {
        use std::collections::HashMap;

        // 1. Direct DB_* variables via injected closure (no unsafe env::set_var)
        let vars = HashMap::from([
            ("DB_HOST", "test_host"),
            ("DB_PORT", "5433"),
            ("DB_PASSWORD", "test_password"),
            ("DB_MAX_CONNECTIONS", "32"),
            ("DB_CONNECT_TIMEOUT", "15"),
            ("DB_IDLE_TIMEOUT", "120"),
        ]);
        let config = DatabaseConfig::from_vars(|k| vars.get(k).map(|v| (*v).to_string())).unwrap();
        assert_eq!(config.host, "test_host");
        assert_eq!(config.port, 5433);
        assert_eq!(config.password, "test_password");
        assert_eq!(config.max_connections, 32);

        let dp = config.to_deadpool_config();
        let pool_cfg = dp.pool.expect("PoolConfig must be populated");
        assert_eq!(pool_cfg.max_size, 32);
        assert_eq!(pool_cfg.timeouts.wait, Some(Duration::from_secs(15)));
        assert_eq!(pool_cfg.timeouts.create, Some(Duration::from_secs(15)));
        assert_eq!(pool_cfg.timeouts.recycle, Some(Duration::from_secs(120)));

        // 2. DATABASE_URL fallback when DB_* are unset
        let url_vars = HashMap::from([(
            "DATABASE_URL",
            "postgresql://url_user:url_pass@db.internal:5434/url_rips?sslmode=disable",
        )]);
        let from_url =
            DatabaseConfig::from_vars(|k| url_vars.get(k).map(|v| (*v).to_string())).unwrap();
        assert_eq!(from_url.host, "db.internal");
        assert_eq!(from_url.port, 5434);
        assert_eq!(from_url.database, "url_rips");
        assert_eq!(from_url.username, "url_user");
        assert_eq!(from_url.password, "url_pass");
        assert_eq!(from_url.ssl_mode, "disable");
    }

    #[tokio::test]
    async fn test_ssl_mode_fails_closed_when_tls_required() {
        for mode in ["require", "verify-ca", "verify-full"] {
            let err = DatabaseConfig::from_vars(|k| match k {
                "DB_SSL_MODE" => Some(mode.to_string()),
                "DB_PASSWORD" => Some("secret".to_string()),
                _ => None,
            })
            .unwrap_err();
            assert!(
                matches!(err, DatabaseError::ConfigError(_)),
                "mode={mode}: expected ConfigError, got {err:?}"
            );

            let cfg = DatabaseConfig {
                ssl_mode: mode.to_string(),
                ..Default::default()
            };
            let Err(mgr_err) = DatabaseManager::new(cfg).await else {
                panic!("mode={mode}: expected ConfigError from DatabaseManager::new");
            };
            assert!(matches!(mgr_err, DatabaseError::ConfigError(_)));
        }
    }

    #[test]
    fn test_connection_url_building() {
        let config = DatabaseConfig {
            host: "localhost".to_string(),
            port: 5432,
            database: "test_db".to_string(),
            username: "test_user".to_string(),
            password: "test_pass".to_string(),
            ssl_mode: "require".to_string(),
            ..Default::default()
        };

        let url = config.connection_url();
        assert!(url.contains("postgresql://test_user:test_pass@localhost:5432/test_db"));
        assert!(url.contains("sslmode=require"));

        let safe_url = config.safe_connection_url();
        assert!(safe_url.contains("***"));
        assert!(!safe_url.contains("test_pass"));
    }
}
