// rips-worker is a standalone agent that claims and executes projection jobs
// from the rips-server coordination service.
//
// It connects to PostgreSQL to claim jobs (FOR UPDATE SKIP LOCKED) and to
// the rips-server HTTP API for progress reporting, data bundle download,
// and output upload.
//
// Configuration is via environment variables (see internal/worker/config.go).
//
// Usage:
//
//	rips-worker
package main

import (
	"context"
	"log/slog"
	"os"
	"os/signal"
	"syscall"

	"github.com/joho/godotenv"
	"github.com/rips-rs/rips/rips-server/internal/database"
	"github.com/rips-rs/rips/rips-server/internal/worker"
)

// version is set at build time via -ldflags.
var version = "dev"

func main() {
	logger := slog.New(slog.NewTextHandler(os.Stderr, &slog.HandlerOptions{
		Level: slog.LevelInfo,
	}))
	slog.SetDefault(logger)

	// Load .env if present (silent no-op if missing; env vars take precedence)
	_ = godotenv.Load()

	cfg := worker.Load()
	worker.Version = version

	slog.Info("starting rips-worker",
		"version", version,
		"name", cfg.WorkerName,
		"capacity", cfg.Capacity,
		"server", cfg.ServerURL,
		"engine", cfg.EngineBinary,
		"db_host", cfg.DBHost,
		"db_name", cfg.DBName,
	)

	// Ensure cache directory exists
	if err := os.MkdirAll(cfg.CacheDir, 0755); err != nil {
		slog.Error("failed to create cache directory", "path", cfg.CacheDir, "error", err)
		os.Exit(1)
	}

	// Connect to PostgreSQL (for job claiming and LISTEN/NOTIFY)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	pool, err := database.Connect(ctx, cfg.DSN())
	if err != nil {
		slog.Error("failed to connect to database", "error", err)
		os.Exit(1)
	}
	defer pool.Close()
	slog.Info("connected to PostgreSQL")

	// Create and start agent
	agent := worker.NewAgent(cfg, pool)

	// Graceful shutdown on signal
	go func() {
		sigCh := make(chan os.Signal, 1)
		signal.Notify(sigCh, syscall.SIGINT, syscall.SIGTERM)
		sig := <-sigCh
		slog.Info("received signal, shutting down", "signal", sig)
		cancel()
	}()

	if err := agent.Run(ctx); err != nil {
		slog.Error("worker agent error", "error", err)
		os.Exit(1)
	}

	slog.Info("rips-worker stopped")
}
