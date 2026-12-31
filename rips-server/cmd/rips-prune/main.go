// rips-prune: dev-time tool for managing projection-run output across
// PostgreSQL, ClickHouse, and the local output directory.
//
// At a moderate iteration rate, every fully-traced run leaves ~10–15 MiB
// behind on ClickHouse. After a few hundred runs the working set spans
// gigabytes. This tool gives you two operations to keep that bounded:
//
//	show-size          read-only snapshot of per-table footprint across both stores
//	prune              delete old runs, keeping the most-recent N (dry-run by default)
//	prune-engine-runs  delete runs with no jobs row (made by `rips-engine run`
//	                   directly: gates, audits, verification runs) older than N days
//
// Connection details come from the same environment variables the server
// reads (DB_HOST / DB_PORT / DB_NAME / DB_USERNAME / DB_PASSWORD plus
// CLICKHOUSE_URL / CLICKHOUSE_DATABASE / CLICKHOUSE_USERNAME /
// CLICKHOUSE_PASSWORD). Run with the .env loaded — the `make prune` and
// `make prune-show-size` Makefile targets do this for you.
//
// Examples:
//
//	rips-prune show-size
//	rips-prune prune --keep 20                    # dry-run; lists candidates
//	rips-prune prune --keep 20 --execute          # actually deletes
//	rips-prune prune-engine-runs --older-than-days 14            # dry-run
//	rips-prune prune-engine-runs --older-than-days 14 --execute
package main

import (
	"context"
	"flag"
	"fmt"
	"log/slog"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/rips-rs/rips/rips-server/internal/config"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/prune"
)

func main() {
	if len(os.Args) < 2 {
		usage()
		os.Exit(2)
	}
	switch os.Args[1] {
	case "show-size":
		os.Exit(runShowSize(os.Args[2:]))
	case "prune":
		os.Exit(runPrune(os.Args[2:]))
	case "prune-engine-runs":
		os.Exit(runPruneEngineRuns(os.Args[2:]))
	case "-h", "--help", "help":
		usage()
		os.Exit(0)
	default:
		fmt.Fprintf(os.Stderr, "unknown subcommand: %q\n\n", os.Args[1])
		usage()
		os.Exit(2)
	}
}

func usage() {
	fmt.Fprint(os.Stderr, `rips-prune — manage projection-run storage

USAGE:
  rips-prune <COMMAND> [OPTIONS]

COMMANDS:
  show-size         Print per-table row counts and disk usage
  prune             Delete old run output (Postgres + ClickHouse + filesystem)
  prune-engine-runs Delete runs that have no jobs row, older than N days

PRUNE OPTIONS:
  --keep N          Keep most-recent N non-preserved runs (required)
  --execute         Actually delete (default is dry-run)

PRUNE-ENGINE-RUNS OPTIONS:
  --older-than-days N  Delete runs first written more than N days ago (required)
  --protect-file F     Run ids, or prefixes of 8+ characters, never to delete
                       (one per line; # starts a comment)
  --execute            Actually delete (default is dry-run)

`)
}

func runShowSize(_ []string) int {
	ctx, cancel := signalContext()
	defer cancel()

	pruner, cleanup, err := openPruner(ctx)
	if err != nil {
		fmt.Fprintf(os.Stderr, "open: %v\n", err)
		return 1
	}
	defer cleanup()

	rows, err := pruner.Sizes(ctx)
	if err != nil {
		fmt.Fprintf(os.Stderr, "show-size: %v\n", err)
		return 1
	}

	fmt.Printf("%-12s  %-32s  %12s  %12s\n", "SOURCE", "TABLE", "ROWS", "SIZE")
	fmt.Println("─────────────────────────────────────────────────────────────────────────────")
	for _, r := range rows {
		fmt.Printf("%-12s  %-32s  %12d  %12s\n", r.Source, r.Table, r.Rows, r.Size)
	}
	return 0
}

func runPrune(args []string) int {
	fs := flag.NewFlagSet("prune", flag.ContinueOnError)
	keep := fs.Int("keep", -1, "Keep this many most-recent non-preserved runs")
	execute := fs.Bool("execute", false, "Actually delete (default: dry-run)")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	if *keep < 0 {
		fmt.Fprintln(os.Stderr, "prune: --keep N is required (use 0 to delete everything not preserved)")
		return 2
	}

	ctx, cancel := signalContext()
	defer cancel()

	pruner, cleanup, err := openPruner(ctx)
	if err != nil {
		fmt.Fprintf(os.Stderr, "open: %v\n", err)
		return 1
	}
	defer cleanup()

	plan, err := pruner.Plan(ctx, *keep)
	if err != nil {
		fmt.Fprintf(os.Stderr, "plan: %v\n", err)
		return 1
	}

	fmt.Printf("Plan summary: keep %d, delete %d (preserved-or-in-window: %d)\n\n",
		*keep, len(plan.Delete), len(plan.Keep))

	if len(plan.Delete) == 0 {
		fmt.Println("Nothing to delete.")
		return 0
	}

	fmt.Printf("%-38s  %-10s  %-25s  %-22s  %s\n", "JOB ID", "STATUS", "CREATED", "RUN_ID", "RUN NAME")
	fmt.Println("───────────────────────────────────────────────────────────────────────────────────────────────────────────")
	for _, c := range plan.Delete {
		runIDStr := "<none>"
		if c.RunID != nil {
			runIDStr = c.RunID.String()
		}
		fmt.Printf("%-38s  %-10s  %-25s  %-22s  %s\n",
			c.JobID, c.Status,
			c.CreatedAt.Format("2006-01-02T15:04:05"),
			runIDStr,
			c.RunName,
		)
	}
	fmt.Println()

	if !*execute {
		fmt.Println("Dry run — pass --execute to actually delete.")
		return 0
	}

	deleted, err := pruner.Execute(ctx, plan)
	if err != nil {
		fmt.Fprintf(os.Stderr, "execute: %v\n", err)
		return 1
	}
	fmt.Printf("Deleted %d / %d candidates.\n", deleted, len(plan.Delete))
	return 0
}

func runPruneEngineRuns(args []string) int {
	fs := flag.NewFlagSet("prune-engine-runs", flag.ContinueOnError)
	days := fs.Int("older-than-days", -1, "Delete runs first written more than N days ago")
	protectFile := fs.String("protect-file", "", "Run ids or prefixes never to delete")
	execute := fs.Bool("execute", false, "Actually delete (default: dry-run)")
	if err := fs.Parse(args); err != nil {
		return 2
	}
	if *days < 0 {
		fmt.Fprintln(os.Stderr, "prune-engine-runs: --older-than-days N is required")
		return 2
	}
	var protect []string
	if *protectFile != "" {
		var err error
		if protect, err = readProtectFile(*protectFile); err != nil {
			fmt.Fprintf(os.Stderr, "protect file: %v\n", err)
			return 1
		}
	}

	ctx, cancel := signalContext()
	defer cancel()
	pruner, cleanup, err := openPruner(ctx)
	if err != nil {
		fmt.Fprintf(os.Stderr, "open: %v\n", err)
		return 1
	}
	defer cleanup()

	plan, err := pruner.PlanEngineRuns(ctx, time.Duration(*days)*24*time.Hour, protect, time.Now())
	if err != nil {
		fmt.Fprintf(os.Stderr, "plan: %v\n", err)
		return 1
	}
	reasons := map[string]int{}
	for _, r := range plan.Keep {
		reasons[r.SkipReason]++
	}
	fmt.Printf("Plan summary: delete %d engine-direct runs older than %d days; keep %d %v\n\n",
		len(plan.Delete), *days, len(plan.Keep), reasons)
	if len(plan.Delete) == 0 {
		fmt.Println("Nothing to delete.")
		return 0
	}
	for _, r := range plan.Delete {
		fmt.Printf("%s  first written %s\n", r.RunID, r.FirstSeen.Format("2006-01-02T15:04:05"))
	}
	fmt.Println()
	if !*execute {
		fmt.Println("Dry run — pass --execute to actually delete.")
		return 0
	}
	fmt.Printf("Deleted %d runs.\n", pruner.ExecuteEngineRuns(ctx, plan))
	return 0
}

// readProtectFile reads one run id or prefix per line; blank lines and
// text after # are ignored.
func readProtectFile(path string) ([]string, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var out []string
	for _, line := range strings.Split(string(data), "\n") {
		if i := strings.Index(line, "#"); i >= 0 {
			line = line[:i]
		}
		if line = strings.TrimSpace(line); line != "" {
			out = append(out, line)
		}
	}
	return out, nil
}

// openPruner builds a Pruner from environment-driven config (same vars
// the server uses). Returns a cleanup that closes both connections.
func openPruner(ctx context.Context) (*prune.Pruner, func(), error) {
	cfg := config.Load()

	pool, err := pgxpool.New(ctx, cfg.DSN())
	if err != nil {
		return nil, nil, fmt.Errorf("open Postgres: %w", err)
	}

	chClient, err := ledger.NewCHClient(ledger.CHConfig{
		URL:        cfg.CHUrl,
		Database:   cfg.CHDatabase,
		Username:   cfg.CHUsername,
		Password:   cfg.CHPassword,
		NativePort: cfg.CHNativePort,
	})
	if err != nil {
		// Continue without CH so show-size still produces useful PG numbers
		// and prune still removes PG rows even when CH is unreachable. Log
		// loudly so the operator knows the CH side won't be cleaned.
		slog.Warn("ClickHouse unreachable — proceeding with Postgres-only operations", "error", err)
		chClient = nil
	}

	p := &prune.Pruner{
		PG:        pool,
		OutputDir: cfg.OutputDir,
	}
	if chClient != nil {
		p.CH = chClient.Conn()
	}

	cleanup := func() {
		pool.Close()
		if chClient != nil {
			_ = chClient.Close()
		}
	}
	return p, cleanup, nil
}

// signalContext returns a context cancelled on SIGINT/SIGTERM so a
// long-running prune can be interrupted cleanly.
func signalContext() (context.Context, context.CancelFunc) {
	ctx, cancel := context.WithCancel(context.Background())
	sigs := make(chan os.Signal, 1)
	signal.Notify(sigs, os.Interrupt, syscall.SIGTERM)
	go func() {
		<-sigs
		cancel()
	}()
	return ctx, cancel
}
