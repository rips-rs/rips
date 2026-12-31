// Package web provides HTTP routing and handlers for the rips-server API.
package web

import (
	"net/http"
	"os"
	"path/filepath"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/go-chi/chi/v5"
	"github.com/go-chi/chi/v5/middleware"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/contractsource"
	"github.com/rips-rs/rips/rips-server/internal/data"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/prune"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

// RouterConfig holds configuration for the HTTP router.
type RouterConfig struct {
	Store          *jobs.Store
	Manager        *jobs.Manager
	Broker         *sse.Broker
	DataDir        string // path to the data directory for file listings
	OutputDir      string // path to the output directory for result uploads
	EngineBinary   string // path to rips-engine for on-demand catalog refresh
	Bundler        *data.Bundler
	InternalAPIKey string                  // shared secret for /api/internal/* endpoints
	Catalog        *catalog.InspectCatalog // initial data catalog from rips-engine inspect (nil if unavailable)
	ContractSource contractsource.Source   // optional database contract source (nil = CSV only)
	// CHClient is the ClickHouse handle for read-only views (direction-change
	// history and future cross-run analyzers). Nil when ClickHouse is
	// unreachable — page handlers must check and render an "unavailable"
	// state rather than panic.
	CHClient *ledger.CHClient
	// Pruner powers the per-run delete endpoint. Built from the same
	// PG pool and CH connection as the rest of the server. Nil disables
	// the delete endpoint with a 503.
	Pruner *prune.Pruner
	// ErrorWriter writes error events to ClickHouse (REQ-020 through REQ-022,
	// REQ-032). Nil-safe — pass nil or ledger.NewErrorWriter(nil) to disable
	// error capture.
	ErrorWriter *ledger.ErrorWriter
	// DBPool is the PostgreSQL handle the ledger pages use to put NAMES on
	// account codes. ClickHouse carries the code and nothing else, and the
	// chart of accounts is a book of record, not projection output.
	//
	// Queried per page load rather than cached at startup: the chart changes
	// by migration, and a cached copy would show an account that had been
	// renamed under its old name and one that had been added not at all. It
	// is seventy-odd rows. Nil degrades the page to codes without names,
	// never to an error.
	DBPool *pgxpool.Pool
}

// NewRouter creates the HTTP router with all API and page routes.
func NewRouter(cfg RouterConfig) http.Handler {
	r := chi.NewRouter()

	r.Use(middleware.Logger)
	// errorCaptureRecoverer replaces chi's middleware.Recoverer (REQ-032).
	// It captures handler panics and non-panic 5xx responses to system_errors,
	// while preserving the same panic-recovery behavior (HTTP 500, slog, nosniff).
	r.Use(errorCaptureRecoverer(cfg.ErrorWriter))

	// API handlers (JSON)
	api := &handlers{store: cfg.Store, mgr: cfg.Manager, broker: cfg.Broker, pruner: cfg.Pruner, outDir: cfg.OutputDir, engineBinary: cfg.EngineBinary}

	r.Route("/api", func(r chi.Router) {
		r.Use(middleware.SetHeader("Content-Type", "application/json"))
		r.Post("/jobs", api.createJob)
		r.Get("/jobs", api.listJobs)
		r.Get("/jobs/{id}", api.getJob)
		r.Post("/jobs/{id}/cancel", api.cancelJob)
		r.Post("/jobs/{id}/resubmit", api.resubmitJob)
		r.Post("/jobs/{id}/sensitivities", api.createSensitivities)
		r.Post("/jobs/{id}/preserve", api.setJobPreserve)
		r.Post("/jobs/{id}/delete", api.deleteJob)
		r.Get("/jobs/{id}/events", api.jobEvents)
		r.Get("/jobs/{id}/live-results", api.jobLiveResults)
		// Run-set submission and management. Literal "run-set" / "run-sets"
		// segments come before "{id}" in chi's matcher so they don't shadow
		// /api/jobs/{id}/{cancel,resubmit,sensitivities,events,...}.
		r.Post("/jobs/run-set", api.createRunSet)
		r.Post("/jobs/run-set/preview", api.previewRunSet)
		r.Post("/jobs/run-sets/{id}/cancel", api.cancelRunSet)
	})

	// Internal API for remote workers
	internal := &internalHandlers{
		store:     cfg.Store,
		mgr:       cfg.Manager,
		bundler:   cfg.Bundler,
		apiKey:    cfg.InternalAPIKey,
		outDir:    cfg.OutputDir,
		errWriter: cfg.ErrorWriter,
	}

	r.Route("/api/internal", func(r chi.Router) {
		r.Use(middleware.SetHeader("Content-Type", "application/json"))
		r.Use(internal.requireAPIKey)
		r.Post("/workers/register", internal.registerWorker)
		r.Put("/workers/{id}/heartbeat", internal.heartbeatWorker)
		r.Post("/jobs/claim", internal.claimJob)
		r.Post("/jobs/{id}/progress", internal.postProgress)
		r.Post("/jobs/{id}/output", internal.uploadOutput)
		r.Get("/data-bundle", internal.serveDataBundle)
	})

	// Public worker list endpoint
	r.Route("/api/workers", func(r chi.Router) {
		r.Use(middleware.SetHeader("Content-Type", "application/json"))
		r.Get("/", internal.listWorkers)
		r.Get("/{id}/metrics", api.workerMetrics)
	})

	// Page handlers (HTML)
	if cfg.DataDir != "" {
		catalog.SetDefaultDataDir(cfg.DataDir)
	}
	pages := &pageHandlers{
		mgr:            cfg.Manager,
		dataDir:        cfg.DataDir,
		outputDir:      cfg.OutputDir,
		engineBinary:   cfg.EngineBinary,
		contractSource: cfg.ContractSource,
		chClient:       cfg.CHClient,
		errWriter:      cfg.ErrorWriter,
		dbPool:         cfg.DBPool,
	}
	// Avoid Go's typed-nil interface trap when cfg.Store is nil (e.g. unit tests).
	if cfg.Store != nil {
		pages.store = cfg.Store
	}
	// Wire the errorFetcher interface for the errors-page handlers.
	// *ledger.CHClient satisfies errorFetcher; nil when CH is unreachable.
	if cfg.CHClient != nil {
		pages.chFetcher = cfg.CHClient
		pages.tbFetcher = cfg.CHClient
	}
	// Install the initial catalog snapshot. Subsequent refreshes happen
	// via pages.refreshCatalog() (coalesced via singleflight + short TTL)
	// and invalidated immediately on job completion, output upload, or delete.
	if cfg.Catalog != nil {
		pages.catalog.Store(cfg.Catalog)
		pages.catalogRefreshedAt.Store(time.Now().UnixNano())
		if cfg.DataDir != "" && len(cfg.Catalog.FileHashes) > 0 {
			pages.hashCache.SeedFromCatalog(cfg.DataDir, cfg.Catalog.FileHashes)
		}
	}
	api.onRunChanged = pages.InvalidateCatalog
	internal.onRunChanged = pages.InvalidateCatalog
	if cfg.Manager != nil {
		cfg.Manager.SetOnRunChanged(pages.InvalidateCatalog)
		if cfg.OutputDir != "" {
			cfg.Manager.SetOutputDir(cfg.OutputDir)
		}
		if cfg.EngineBinary != "" {
			cfg.Manager.SetEngineBinary(cfg.EngineBinary)
		}
	}
	// Phase 5 of the build-info plan: probe the server's currently-
	// deployed engine binary once at startup so the verify page can
	// flag drift between a run's recorded engine_build and what's
	// running today. Best-effort: probe failure leaves the field nil,
	// and the verify page degrades to "drift check not available."
	if cfg.EngineBinary != "" {
		pages.serverEngineBuild = probeServerEngineBuild(cfg.EngineBinary)
	}
	r.Get("/", pages.dashboard)
	r.Get("/jobs", pages.dashboard)
	r.Get("/jobs/new", pages.newJobPage)
	r.Post("/jobs", pages.createJobForm)
	r.Get("/jobs/new-set", pages.newRunSetPage)
	r.Post("/jobs/new-set", pages.createRunSetForm)
	r.Post("/jobs/new-set/preview", pages.previewRunSetForm)
	r.Post("/jobs/new-set/upload", pages.uploadRunSetForm)
	r.Get("/jobs/{id}", pages.jobDetail)

	// Data catalog landing page (lifted out of the dashboard so the
	// dashboard stays focused on live cluster state).
	r.Get("/catalog", pages.catalogPage)

	// Catalog detail pages (audit portal)
	r.Get("/products/{id}", pages.productDetail)
	r.Get("/assumptions/{group}", pages.assumptionDetail)
	r.Get("/bundles/{id}", pages.bundleDetail)
	r.Get("/tables/{name}", pages.tableDetail)

	// File viewer (TOML + CSV preview, with download fallback for
	// oversized files). The path query parameter is allowlist-checked
	// against the catalog's FileHashes map — there is no filesystem walk
	// or pattern match, so this can't become a path-traversal vector.
	r.Get("/catalog/file", pages.catalogFileView)
	r.Get("/catalog/file/raw", pages.catalogFileRaw)
	r.Get("/lineage/{group}/{basis}", pages.lineageDetail)
	r.Get("/compare", pages.compare)
	r.Get("/compare/partial/{group}/{basis}", pages.comparePartial)

	// Run pages (audit portal)
	r.Get("/runs", pages.runsList)
	r.Get("/runs/{id}", pages.runDetail)
	r.Get("/runs/{id}/trail", pages.runTrail)
	r.Get("/runs/{id}/verify", pages.runVerify)
	r.Get("/runs/{id}/assurance", pages.runAssurance)
	r.Get("/runs/{id}/assurance.json", pages.runAssuranceJSON)
	r.Get("/runs/{id}/results", pages.runResults)
	r.Get("/runs/{id}/results.csv", pages.runResultsCSV)
	r.Get("/runs/{id}/attribution", pages.runAttribution)
	r.Get("/runs/{id}/audit", pages.runAudit)
	r.Get("/runs/{id}/direction-changes", pages.runDirectionChanges)
	r.Get("/runs/{id}/direction-changes/compare", pages.runDirectionChangesCompare)
	r.Get("/runs/{id}/direction-changes/trend", pages.runDirectionChangesTrend)
	r.Get("/runs/{id}/direction-changes/patterns", pages.runDirectionChangesPatterns)
	// Ledger. The literal "ledger" segment precedes "{account}" so the
	// trial balance is not shadowed by an account named "ledger".
	r.Get("/runs/{id}/ledger", pages.runLedger)
	r.Get("/runs/{id}/ledger/{account}", pages.runLedgerAccount)
	r.Get("/runs/{id}/diagnostics", pages.runDiagnostics)
	r.Get("/runs/{id}/diagnostics/patterns", pages.runDiagnosticsPatterns)

	// Calculation trace viewer (Stage 3 of docs/planning/calculation_trace_viewer.md).
	// Natural-key URLs so audit references stay stable.
	r.Post("/runs/{id}/replay-trace", pages.runReplayTrace)
	r.Get("/runs/{id}/trace", pages.runTraceIndex)
	r.Get("/runs/{id}/policy/{pid}/trace", pages.runTracePolicy)
	r.Get("/runs/{id}/policy/{pid}/trace/{month}", pages.runTraceMonth)
	r.Get("/runs/{id}/policy/{pid}/trace/{month}/field/{field}", pages.runTraceField)
	// Asset-side trace (Phase 1). Per-holding drill-down mirrors the
	// per-policy one; block-level aggregates are read as ribbons on
	// both the policy and holding month views.
	r.Get("/runs/{id}/holding/{hid}/trace", pages.runHoldingTrace)
	r.Get("/runs/{id}/holding/{hid}/trace/{month}", pages.runHoldingTraceMonth)

	// Cluster and performance pages
	r.Get("/workers", pages.workersPage)
	r.Get("/performance", pages.performancePage)

	// Error history pages (REQ-037). CH unavailability renders empty page
	// with banner — never returns HTTP 500.
	r.Get("/errors/runs", pages.errorsRunsPage)
	r.Get("/errors/system", pages.errorsSystemPage)

	// Blocks + Extracts (read-only synthesis over inforce data). Both
	// pages use ?id=<slug> selection so deep-linking and ⌘K jumps stay
	// bookmark-friendly.
	r.Get("/blocks", pages.blocks)
	r.Get("/extracts", pages.extracts)

	// Design-system QA page — every terminal primitive side-by-side.
	// Used during the terminal-theme migration; kept as a permanent
	// reference so a future design pass can eyeball every token.
	r.Get("/terminal-preview", pages.terminalPreview)

	// Cmd-K dynamic search — JSON endpoint the palette's client-side
	// type-ahead merges on top of the static ROUTES array. Deliberately
	// outside the /api group so it doesn't inherit the always-JSON
	// middleware only to re-apply it; the handler sets its own header.
	r.Get("/api/cmdk/search", pages.cmdkSearch)

	// Scenario and comparison pages
	r.Get("/runs/{id}/scenarios", pages.scenarioResults)
	r.Get("/runs/compare", pages.runCompare)

	// Static files. CSS/JS edits should land on the next page load
	// without forcing the user to hard-refresh, so we tell the browser
	// to revalidate every fetch. Static assets are tiny and the file
	// server returns 304 Not Modified when the file is unchanged, so
	// the wire cost stays near zero.
	staticDir := findStaticDir()
	if staticDir != "" {
		fileServer := http.FileServer(http.Dir(staticDir))
		r.Handle("/static/*", http.StripPrefix("/static/", noCacheStatic(fileServer)))
	}

	// Health check
	r.Get("/healthz", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ok"))
	})

	return r
}

// noCacheStatic forces revalidation on every static asset fetch so
// CSS/JS edits show up on the next page load without a hard refresh.
// `no-cache` (vs `no-store`) lets the browser keep the file but
// revalidate with `If-Modified-Since`, so unchanged assets come back
// as a 304 — fast on the wire, fresh in the browser.
func noCacheStatic(h http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-cache, must-revalidate")
		h.ServeHTTP(w, r)
	})
}

// findStaticDir locates the static assets directory.
// Checks relative to the working directory first.
func findStaticDir() string {
	candidates := []string{
		"static",
		"rips-server/static",
	}

	for _, c := range candidates {
		abs, err := filepath.Abs(c)
		if err != nil {
			continue
		}
		if info, err := os.Stat(abs); err == nil && info.IsDir() {
			return abs
		}
	}
	return ""
}
