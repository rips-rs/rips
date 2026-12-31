// Package worker implements the remote worker agent for rips-engine execution.
package worker

import (
	"os"

	"github.com/rips-rs/rips/rips-server/internal/config"
)

// Version is set by the build process and reported during worker registration.
var Version = "dev"

// Config holds all worker agent configuration.
type Config struct {
	// Server connection
	ServerURL string // Base URL of the rips-server (e.g., http://server:8080)
	APIKey    string // Shared secret for /api/internal/* endpoints

	// Database connection (shared with rips-server via config.DBConfig)
	config.DBConfig

	// Worker identity
	WorkerName string // Human-readable name (defaults to hostname)
	Capacity   int    // Max concurrent jobs (default 2). Set to 1 on GPU workers
	// to avoid VRAM contention when inner-loop reserves run
	// simultaneously — two large reserve batches can OOM the GPU.
	// Capacity 2+ is fine for projection-only workloads (no GPU used).

	// Engine
	EngineBinary string // Path to local rips-engine binary
	CacheDir     string // Directory for cached data bundles
	WarmWorkers  bool   // Reuse persistent `rips-engine serve-jobs` processes (RIPS_WARM_WORKERS)

	// Timing
	PollInterval      int // Seconds between job claim attempts (fallback)
	HeartbeatInterval int // Seconds between heartbeats
}

// Load reads worker configuration from environment variables.
func Load() *Config {
	name := os.Getenv("RIPS_WORKER_NAME")
	if name == "" {
		name, _ = os.Hostname()
	}

	cacheDir := config.EnvOrDefault("RIPS_CACHE_DIR", os.TempDir()+"/rips-worker-cache")

	return &Config{
		ServerURL: config.EnvOrDefault("RIPS_SERVER_URL", "http://127.0.0.1:8080"),
		APIKey:    os.Getenv("RIPS_INTERNAL_API_KEY"),

		DBConfig: config.LoadDBConfig(),

		WorkerName: name,
		Capacity:   config.EnvIntOrDefault("RIPS_WORKER_CAPACITY", 2),

		EngineBinary: config.EnvOrDefault("RIPS_ENGINE_BINARY", "rips-engine"),
		CacheDir:     cacheDir,
		WarmWorkers:  config.EnvOrDefault("RIPS_WARM_WORKERS", "true") != "false",

		PollInterval:      config.EnvIntOrDefault("RIPS_POLL_INTERVAL", 2),
		HeartbeatInterval: config.EnvIntOrDefault("RIPS_HEARTBEAT_INTERVAL", 15),
	}
}
