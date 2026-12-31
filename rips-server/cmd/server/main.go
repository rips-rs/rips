// rips-server is the Go coordination service for RIPS.
//
// It provides a web UI and API for creating projection runs, managing job
// lifecycle, and streaming live progress from the Rust calculation engine.
//
// Usage:
//
//	rips-server
//
// Configuration is via environment variables (see internal/config).
package main

import (
	"context"
	"log/slog"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"

	"github.com/joho/godotenv"
	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/config"
	"github.com/rips-rs/rips/rips-server/internal/contractsource"
	"github.com/rips-rs/rips/rips-server/internal/data"
	"github.com/rips-rs/rips/rips-server/internal/database"
	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/prune"
	"github.com/rips-rs/rips/rips-server/internal/sse"
	"github.com/rips-rs/rips/rips-server/internal/web"
)

// version is set at build time via -ldflags.
var version = "dev"

func main() {
	// Structured logging to stderr
	logger := slog.New(slog.NewTextHandler(os.Stderr, &slog.HandlerOptions{
		Level: slog.LevelInfo,
	}))
	slog.SetDefault(logger)

	// Load .env if present (silent no-op if missing; env vars take precedence)
	_ = godotenv.Load()

	cfg := config.Load()
	if err := cfg.Validate(); err != nil {
		slog.Error("invalid server configuration", "error", err)
		os.Exit(1)
	}
	slog.Info("starting rips-server",
		"version", version,
		"bind", cfg.BindAddr,
		"db_host", cfg.DBHost,
		"db_name", cfg.DBName,
		"workers", cfg.WorkerConcurrency,
		"worker_mode", cfg.WorkerMode,
		"engine", cfg.EngineBinary,
	)

	// Production readiness warnings
	if cfg.InternalAPIKey == "" {
		slog.Warn("RIPS_INTERNAL_API_KEY not set — worker endpoints are unauthenticated")
	}
	defaultPasswords := []string{"rips_test", "password", "postgres", ""}
	for _, dp := range defaultPasswords {
		if cfg.DBPassword == dp {
			slog.Warn("using default/empty database password — not suitable for production", "password_hint", dp)
			break
		}
	}

	// Connect to PostgreSQL
	ctx := context.Background()
	pool, err := database.Connect(ctx, cfg.DSN())
	if err != nil {
		slog.Error("failed to connect to database", "error", err)
		os.Exit(1)
	}
	defer pool.Close()
	slog.Info("connected to PostgreSQL")

	// Apply migrations
	if err := database.Migrate(ctx, pool); err != nil {
		slog.Error("failed to apply migrations", "error", err)
		os.Exit(1)
	}

	// Mark any stale running or pre-boot queued jobs as failed (crash recovery)
	store := jobs.NewStore(pool)
	if stale, err := store.MarkStaleRunningJobs(ctx); err != nil {
		slog.Error("failed to mark stale jobs", "error", err)
	} else if stale > 0 {
		slog.Warn("marked stale running jobs as failed", "count", stale)
	}
	if staleQueued, err := store.MarkStaleQueuedJobs(ctx); err != nil {
		slog.Error("failed to mark stale queued jobs", "error", err)
	} else if staleQueued > 0 {
		slog.Warn("marked stale queued jobs as failed", "count", staleQueued)
	}

	// Set up engine runner
	runner := &engine.Runner{
		EngineBinary: cfg.EngineBinary,
		DataDir:      cfg.DataDir,
		OutputDir:    cfg.OutputDir,
	}

	// Load data catalog from rips-engine inspect
	var dataCatalog *catalog.InspectCatalog
	cat, err := catalog.LoadCatalog(ctx, cfg.EngineBinary, cfg.DataDir, cfg.OutputDir)
	if err != nil {
		slog.Warn("failed to load data catalog (audit portal pages will be empty)", "error", err)
	} else {
		dataCatalog = cat
		slog.Info("loaded data catalog",
			"products", len(dataCatalog.Products),
			"assumptions", len(dataCatalog.Assumptions),
			"rate_tables", len(dataCatalog.RateTables),
			"lineages", len(dataCatalog.Lineages),
			"runs", len(dataCatalog.Runs),
		)
	}

	// Set up SSE broker and job manager
	broker := sse.NewBroker()
	localConcurrency := cfg.WorkerConcurrency
	if cfg.WorkerMode == config.WorkerModeRemote {
		localConcurrency = 0
		slog.Info("remote worker mode: local execution disabled")
	}

	// Enable warm persistent engine workers when local execution is active.
	if cfg.WarmWorkers && localConcurrency > 0 {
		runner.WarmPool = engine.NewWarmPool(cfg.EngineBinary, localConcurrency)
		slog.Info("warm engine worker pool enabled", "capacity", localConcurrency)
	}
	defer runner.Close()
	// Remote workers are honored only in remote and hybrid modes.
	// In local mode the embedded pool owns every job — preventing
	// dual-pickup races against any remote workers that happen to
	// be registered (e.g. a development machine left online).
	acceptsRemoteWorkers := cfg.WorkerMode != config.WorkerModeLocal
	mgr := jobs.NewManager(store, runner, localConcurrency, broker, acceptsRemoteWorkers)
	if dataCatalog != nil && dataCatalog.ControlCatalog != nil {
		mgr.SetControlCatalog(dataCatalog.ControlCatalog)
	}

	// ClickHouse client. Single connection shared between the optional
	// ledger aggregation pipeline and the read-only views (currently the
	// direction-change history viewer; future cross-run analyzers will
	// reuse this handle). Connection failure is non-fatal — server runs
	// without CH-backed pages, which render an "unavailable" state.
	chClient, err := ledger.NewCHClient(ledger.CHConfig{
		URL:        cfg.CHUrl,
		Database:   cfg.CHDatabase,
		Username:   cfg.CHUsername,
		Password:   cfg.CHPassword,
		NativePort: cfg.CHNativePort,
	})
	if err != nil {
		slog.Warn("ClickHouse connection failed; CH-backed views will report unavailable", "error", err)
		chClient = nil
	} else {
		defer chClient.Close()
	}

	// Error capture facade — non-fatal ClickHouse writes for run and system
	// errors (REQ-020 through REQ-022). Nil CHClient produces a no-op writer.
	errWriter := ledger.NewErrorWriter(chClient)
	mgr.SetErrorWriter(errWriter)

	// Optional: set up ClickHouse → PostgreSQL ledger aggregation
	if cfg.AggregationEnabled {
		if chClient == nil {
			slog.Warn("ledger aggregation requested but ClickHouse is unreachable; aggregation disabled")
		} else {
			aggregator := ledger.NewAggregator(chClient, pool)
			mgr.SetAggregator(aggregator)
			slog.Info("ledger aggregation enabled")
		}
	}

	mgr.Start(ctx)

	// Set up data bundler for remote workers
	bundler := data.NewBundler(cfg.DataDir)
	if _, err := bundler.Refresh(); err != nil {
		slog.Warn("failed to build initial data bundle", "error", err)
	}

	// Start worker reaper (detects dead workers, fails orphaned jobs, evicts
	// ResultCache, and closes SSE streams for reaped jobs).
	jobs.StartReaper(ctx, store, errWriter, mgr.ResultCache, broker)

	// PostgreSQL contract source for the new-run form's "Database" option.
	// Lists inforce_loads snapshots; the Rust engine reads inforce_policies directly.
	contractSrc := contractsource.NewPostgresContractSource(pool)

	// Pruner powers per-run delete via the UI. Only built when both
	// PostgreSQL and ClickHouse are reachable — without CH we can't
	// guarantee a clean delete (orphan CH partitions would accumulate)
	// so the delete endpoint refuses with 503 in that mode.
	var pruner *prune.Pruner
	if chClient != nil {
		pruner = &prune.Pruner{
			PG:        pool,
			CH:        chClient.Conn(),
			OutputDir: cfg.OutputDir,
		}
	}

	// Optional: auto-prune sweeps after every successful job completion.
	// Requires the pruner (which requires ClickHouse). Disabled by default
	// — opt-in via RIPS_AUTO_PRUNE_KEEP=N.
	if cfg.AutoPruneKeep > 0 {
		if pruner == nil {
			slog.Warn("auto-prune requested but pruner unavailable; auto-prune disabled",
				"keep", cfg.AutoPruneKeep)
		} else {
			mgr.SetAutoPrune(pruner, cfg.AutoPruneKeep)
			slog.Info("auto-prune enabled", "keep", cfg.AutoPruneKeep)
		}
	}

	// Set up HTTP router
	router := web.NewRouter(web.RouterConfig{
		Store:          store,
		Manager:        mgr,
		Broker:         broker,
		DataDir:        cfg.DataDir,
		OutputDir:      cfg.OutputDir,
		EngineBinary:   cfg.EngineBinary,
		Bundler:        bundler,
		InternalAPIKey: cfg.InternalAPIKey,
		Catalog:        dataCatalog,
		ContractSource: contractSrc,
		CHClient:       chClient,
		Pruner:         pruner,
		ErrorWriter:    errWriter,
		DBPool:         pool,
	})

	// HTTP server with timeouts
	srv := &http.Server{
		Addr:         cfg.BindAddr,
		Handler:      router,
		ReadTimeout:  15 * time.Second,
		WriteTimeout: 60 * time.Second,
		IdleTimeout:  120 * time.Second,
	}

	// Graceful shutdown
	done := make(chan struct{})
	go func() {
		sigCh := make(chan os.Signal, 1)
		signal.Notify(sigCh, syscall.SIGINT, syscall.SIGTERM)
		sig := <-sigCh
		slog.Info("received signal, shutting down", "signal", sig)

		// Stop accepting new jobs, drain workers, then shut down warm engine processes.
		mgr.Stop()
		runner.Close()

		shutdownCtx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		defer cancel()

		if err := srv.Shutdown(shutdownCtx); err != nil {
			slog.Error("server shutdown error", "error", err)
		}
		errWriter.Close(shutdownCtx)
		close(done)
	}()

	slog.Info("listening", "addr", cfg.BindAddr)
	if err := srv.ListenAndServe(); err != nil && err != http.ErrServerClosed {
		slog.Error("server error", "error", err)
		os.Exit(1)
	}

	<-done
	slog.Info("server stopped")
}
