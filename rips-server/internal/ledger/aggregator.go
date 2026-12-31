package ledger

import (
	"context"
	"fmt"
	"log/slog"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgxpool"
)

// Aggregator reads projection transactions from ClickHouse, aggregates them
// monthly by account, and posts balanced double-entry results to PostgreSQL.
type Aggregator struct {
	ch   *CHClient
	pool *pgxpool.Pool

	// Optional test seams (nil in production).
	fetchEntries   func(ctx context.Context, runID uuid.UUID) ([]AggregatedEntry, error)
	loadAccounts   func(ctx context.Context) (map[string]uuid.UUID, error)
	beginWriteTxFn func(ctx context.Context) (ledgerWriteTx, error)
}

// NewAggregator creates an Aggregator backed by the given ClickHouse client
// and PostgreSQL pool.
func NewAggregator(ch *CHClient, pool *pgxpool.Pool) *Aggregator {
	return &Aggregator{ch: ch, pool: pool}
}

// AggregateRun reads aggregated transactions for the given projection run
// from ClickHouse and writes them to PostgreSQL.
//
// Returns:
//   - (AggregationSkipped, nil) when ClickHouse has 0 rows for the run
//   - (AggregationCompleted, nil) when aggregated rows already exist or are newly committed
func (a *Aggregator) AggregateRun(ctx context.Context, runID uuid.UUID, projDate, runName, owner string) (string, error) {
	fetch := a.fetchEntries
	if fetch == nil {
		fetch = a.ch.FetchAggregated
	}
	entries, err := fetch(ctx, runID)
	if err != nil {
		return "", fmt.Errorf("fetch from clickhouse: %w", err)
	}
	if len(entries) == 0 {
		slog.Info("no ClickHouse transactions found for run, skipping aggregation", "run_id", runID)
		return AggregationSkipped, nil
	}

	// Group by month and verify balance before opening a PG write transaction.
	groups := groupByMonth(entries)
	if err := verifyBalance(groups); err != nil {
		return "", fmt.Errorf("balance verification: %w", err)
	}

	loadAccounts := a.loadAccounts
	if loadAccounts == nil {
		loadAccounts = func(ctx context.Context) (map[string]uuid.UUID, error) {
			return loadAccountMap(ctx, a.pool)
		}
	}
	accountMap, err := loadAccounts(ctx)
	if err != nil {
		return "", fmt.Errorf("load account map: %w", err)
	}
	if len(accountMap) == 0 {
		return "", fmt.Errorf("chart_of_accounts is empty — cannot resolve account codes")
	}

	beginTx := a.beginWriteTxFn
	if beginTx == nil {
		beginTx = func(ctx context.Context) (ledgerWriteTx, error) {
			return a.pool.Begin(ctx)
		}
	}
	tx, err := beginTx(ctx)
	if err != nil {
		return "", fmt.Errorf("begin pg transaction: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	if err := acquireRunAggregationLock(ctx, tx, runID); err != nil {
		return "", err
	}

	exists, err := alreadyAggregated(ctx, tx, runID)
	if err != nil {
		return "", fmt.Errorf("idempotency check: %w", err)
	}
	if exists {
		slog.Info("aggregation already completed, skipping duplicate write", "run_id", runID)
		return AggregationCompleted, nil
	}

	if err := ensureProjectionRun(ctx, tx, runID, projDate, runName, owner); err != nil {
		return "", err
	}
	if err := writeAggregated(ctx, tx, runID, groups, accountMap); err != nil {
		return "", err
	}
	if err := tx.Commit(ctx); err != nil {
		return "", fmt.Errorf("commit pg transaction: %w", err)
	}

	slog.Info("aggregation committed",
		"run_id", runID,
		"months", len(groups),
		"entries", len(entries),
	)
	return AggregationCompleted, nil
}

// Close releases the underlying ClickHouse connection.
func (a *Aggregator) Close() error {
	return a.ch.Close()
}
