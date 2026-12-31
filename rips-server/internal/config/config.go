// Package config provides server configuration loaded from environment variables.
//
// Reuses the same DB_HOST, DB_PORT, etc. environment variables as the Rust side
// so both services connect to the same PostgreSQL instance.
package config

import (
	"fmt"
	"net/url"
	"os"
	"strconv"
)

// WorkerMode controls how the server handles job execution.
type WorkerMode string

const (
	// WorkerModeLocal runs embedded workers in the server process (default, backward-compatible).
	WorkerModeLocal WorkerMode = "local"
	// WorkerModeRemote disables local execution; only remote workers claim jobs.
	WorkerModeRemote WorkerMode = "remote"
	// WorkerModeHybrid runs embedded workers AND accepts remote workers.
	WorkerModeHybrid WorkerMode = "hybrid"
)

// Valid reports whether m is one of the recognized worker modes.
func (m WorkerMode) Valid() bool {
	return m == WorkerModeLocal || m == WorkerModeRemote || m == WorkerModeHybrid
}

// DBConfig holds shared PostgreSQL connection parameters used by both
// rips-server and rips-worker.
type DBConfig struct {
	DBHost     string
	DBPort     int
	DBName     string
	DBUser     string
	DBPassword string
	DBSSLMode  string
}

// LoadDBConfig reads PostgreSQL connection parameters from environment
// variables matching the Rust side (insurance-core/src/database/mod.rs).
func LoadDBConfig() DBConfig {
	return DBConfig{
		DBHost:     EnvOrDefault("DB_HOST", "localhost"),
		DBPort:     EnvIntOrDefault("DB_PORT", 5432),
		DBName:     EnvOrDefault("DB_NAME", "rips"),
		DBUser:     EnvOrDefault("DB_USERNAME", "rips"),
		DBPassword: EnvOrDefault("DB_PASSWORD", "rips_test"),
		DBSSLMode:  EnvOrDefault("DB_SSL_MODE", "prefer"),
	}
}

// DSN returns a PostgreSQL connection string with URL-escaped credentials.
func (c DBConfig) DSN() string {
	return fmt.Sprintf(
		"postgres://%s:%s@%s:%d/%s?sslmode=%s",
		url.PathEscape(c.DBUser),
		url.PathEscape(c.DBPassword),
		c.DBHost, c.DBPort, c.DBName, c.DBSSLMode,
	)
}

// Config holds all server configuration.
type Config struct {
	DBConfig

	// HTTP server
	BindAddr string

	// Engine
	EngineBinary      string     // Path to rips-engine binary
	DataDir           string     // Path to data directory
	OutputDir         string     // Path to output directory
	WorkerConcurrency int        // Max concurrent rips-engine processes (local/hybrid mode)
	WorkerMode        WorkerMode // local, remote, or hybrid
	WarmWorkers       bool       // Reuse persistent `rips-engine serve-jobs` processes (RIPS_WARM_WORKERS)
	InternalAPIKey    string     // Shared secret for /api/internal/* endpoints

	// ClickHouse (for ledger aggregation)
	CHUrl        string // CLICKHOUSE_URL — operator's HTTP URL, also used by chmcp
	CHDatabase   string // CLICKHOUSE_DATABASE
	CHUsername   string // CLICKHOUSE_USERNAME
	CHPassword   string // CLICKHOUSE_PASSWORD
	CHNativePort int    // CLICKHOUSE_NATIVE_PORT — native TCP port, default 9000

	// Ledger aggregation (ClickHouse → PostgreSQL)
	AggregationEnabled bool // RIPS_AGGREGATION_ENABLED

	// Auto-prune: when AutoPruneKeep > 0, the manager runs a prune sweep
	// after each successful job completion to keep at most N most-recent
	// non-preserved jobs. Disabled (0) by default. Requires CH connectivity
	// — without CH, auto-prune is silently disabled at startup so we don't
	// leave orphan ClickHouse partitions.
	AutoPruneKeep int // RIPS_AUTO_PRUNE_KEEP
}

// Load reads configuration from environment variables with sensible defaults.
// Defaults match the Rust side (insurance-core/src/database/mod.rs).
func Load() *Config {
	return &Config{
		DBConfig: LoadDBConfig(),

		BindAddr: EnvOrDefault("RIPS_BIND", "0.0.0.0:8080"),

		EngineBinary:      EnvOrDefault("RIPS_ENGINE_BINARY", "target/release/rips-engine"),
		DataDir:           EnvOrDefault("RIPS_DATA_DIR", "data"),
		OutputDir:         EnvOrDefault("RIPS_OUTPUT_DIR", "output"),
		WorkerConcurrency: EnvIntOrDefault("RIPS_WORKER_CONCURRENCY", 2),
		WorkerMode:        WorkerMode(EnvOrDefault("RIPS_WORKER_MODE", "local")),
		WarmWorkers:       EnvOrDefault("RIPS_WARM_WORKERS", "true") != "false",
		InternalAPIKey:    os.Getenv("RIPS_INTERNAL_API_KEY"),

		CHUrl:        EnvOrDefault("CLICKHOUSE_URL", "http://localhost:8123"),
		CHDatabase:   EnvOrDefault("CLICKHOUSE_DATABASE", "projections"),
		CHUsername:   EnvOrDefault("CLICKHOUSE_USERNAME", "rips"),
		CHPassword:   EnvOrDefault("CLICKHOUSE_PASSWORD", "rips_test"),
		CHNativePort: EnvIntOrDefault("CLICKHOUSE_NATIVE_PORT", 9000),

		AggregationEnabled: EnvOrDefault("RIPS_AGGREGATION_ENABLED", "false") == "true",

		AutoPruneKeep: EnvIntOrDefault("RIPS_AUTO_PRUNE_KEEP", 0),
	}
}

// Validate checks server configuration invariants so typos (such as an unknown
// RIPS_WORKER_MODE) fail loudly at startup rather than silently enabling hybrid
// worker dispatch.
func (c *Config) Validate() error {
	if !c.WorkerMode.Valid() {
		return fmt.Errorf("invalid RIPS_WORKER_MODE %q: must be one of %q, %q, or %q",
			c.WorkerMode, WorkerModeLocal, WorkerModeRemote, WorkerModeHybrid)
	}
	return nil
}

// EnvOrDefault returns os.Getenv(key) when non-empty, or fallback otherwise.
func EnvOrDefault(key, fallback string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return fallback
}

// EnvIntOrDefault parses os.Getenv(key) as an integer, returning fallback when
// unset or unparseable.
func EnvIntOrDefault(key string, fallback int) int {
	if v := os.Getenv(key); v != "" {
		if n, err := strconv.Atoi(v); err == nil {
			return n
		}
	}
	return fallback
}
