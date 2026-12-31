package ledger

import (
	"context"
	"encoding/binary"
	"fmt"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgtype"
	"github.com/jackc/pgx/v5/pgxpool"
	"github.com/shopspring/decimal"
)

// Source tag for aggregated transactions in PostgreSQL.
const aggregationSource = "ledger-aggregation"

// Aggregation outcome constants returned by Aggregator.AggregateRun.
const (
	AggregationCompleted = "completed"
	AggregationSkipped   = "skipped"
)

const ledgerAdvisoryNamespace uint64 = 0x524950534c444752 // "RIPSLDGR"

// ledgerWriteTx abstracts the subset of pgx.Tx used by ledger aggregation so
// unit tests can verify advisory locking, idempotency, and CopyFrom batching
// without a live PostgreSQL instance.
type ledgerWriteTx interface {
	Exec(ctx context.Context, sql string, arguments ...any) (pgconn.CommandTag, error)
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
	CopyFrom(ctx context.Context, tableName pgx.Identifier, columnNames []string, rowSrc pgx.CopyFromSource) (int64, error)
	Commit(ctx context.Context) error
	Rollback(ctx context.Context) error
}

// monthGroup collects aggregated entries for a single projection month.
type monthGroup struct {
	monthStart time.Time
	entries    []AggregatedEntry
}

func ledgerRunAdvisoryLockKey(runID uuid.UUID) int64 {
	hi := binary.BigEndian.Uint64(runID[:8])
	lo := binary.BigEndian.Uint64(runID[8:])
	return int64(hi ^ lo ^ ledgerAdvisoryNamespace)
}

func decimalToNumeric(d decimal.Decimal) pgtype.Numeric {
	return pgtype.Numeric{
		Int:   d.Coefficient(),
		Exp:   d.Exponent(),
		Valid: true,
	}
}

// loadAccountMap returns account_code → account_id for all accounts in
// chart_of_accounts (including inactive/retired accounts, aligned with #296
// CORE-11 ChartOfAccounts::refresh so historical ETL survives account
// retirements).
func loadAccountMap(ctx context.Context, pool *pgxpool.Pool) (map[string]uuid.UUID, error) {
	rows, err := pool.Query(ctx,
		"SELECT id, account_code FROM chart_of_accounts")
	if err != nil {
		return nil, fmt.Errorf("query chart_of_accounts: %w", err)
	}
	defer rows.Close()

	m := make(map[string]uuid.UUID)
	for rows.Next() {
		var id uuid.UUID
		var code string
		if err := rows.Scan(&id, &code); err != nil {
			return nil, fmt.Errorf("scan account: %w", err)
		}
		m[code] = id
	}
	return m, rows.Err()
}

// acquireRunAggregationLock acquires a transaction-scoped PostgreSQL advisory
// lock for runID so concurrent AggregateRun triggers serialize cleanly.
func acquireRunAggregationLock(ctx context.Context, tx ledgerWriteTx, runID uuid.UUID) error {
	_, err := tx.Exec(ctx, "SELECT pg_advisory_xact_lock($1)", ledgerRunAdvisoryLockKey(runID))
	if err != nil {
		return fmt.Errorf("acquire ledger advisory lock: %w", err)
	}
	return nil
}

// alreadyAggregated returns true if aggregated transactions already exist for
// this run inside the caller's open transaction.
func alreadyAggregated(ctx context.Context, tx ledgerWriteTx, runID uuid.UUID) (bool, error) {
	var exists bool
	err := tx.QueryRow(ctx,
		"SELECT EXISTS(SELECT 1 FROM transactions WHERE projection_run_id = $1 AND source = $2)",
		runID, aggregationSource,
	).Scan(&exists)
	return exists, err
}

// ensureProjectionRun inserts a projection_runs row if one doesn't already
// exist for this run ID. Uses the job metadata to populate fields.
func ensureProjectionRun(ctx context.Context, tx ledgerWriteTx, runID uuid.UUID, projDate string, runName string, owner string) error {
	_, err := tx.Exec(ctx, `
		INSERT INTO projection_runs (id, run_started_at, status, run_name, owner_id, projection_start_date)
		VALUES ($1, NOW(), 'completed', $2, $3, $4::date)
		ON CONFLICT (id) DO NOTHING
	`, runID, runName, owner, projDate)
	if err != nil {
		return fmt.Errorf("upsert projection_run: %w", err)
	}
	return nil
}

// writeAggregated writes grouped entries to PostgreSQL as balanced
// double-entry transactions inside the given pgx transaction, bulk-loading all
// journal_entries via a single tx.CopyFrom stream.
func writeAggregated(ctx context.Context, tx ledgerWriteTx, runID uuid.UUID, groups []monthGroup, accountMap map[string]uuid.UUID) error {
	// Pre-size journalRows and validate every account_code before writing.
	journalRows := make([][]any, 0, len(groups)*8)
	txnIDs := make([]uuid.UUID, len(groups))

	for gi, g := range groups {
		txnID := uuid.New()
		txnIDs[gi] = txnID

		for _, e := range g.entries {
			accountID, ok := accountMap[e.AccountCode]
			if !ok {
				return fmt.Errorf("unknown account_code %q from ClickHouse (not in chart_of_accounts)", e.AccountCode)
			}

			// PG constraint: each journal_entry row has exactly one of debit/credit > 0.
			if e.TotalDebit.IsPositive() {
				journalRows = append(journalRows, []any{
					txnID,
					accountID,
					decimalToNumeric(e.TotalDebit),
					decimalToNumeric(decimal.Zero),
					e.AccountCode + " debit",
				})
			}
			if e.TotalCredit.IsPositive() {
				journalRows = append(journalRows, []any{
					txnID,
					accountID,
					decimalToNumeric(decimal.Zero),
					decimalToNumeric(e.TotalCredit),
					e.AccountCode + " credit",
				})
			}
		}
	}

	if len(groups) > 0 {
		txnRows := make([][]any, 0, len(groups))
		for gi, g := range groups {
			projDate := g.monthStart
			txnRows = append(txnRows, []any{
				txnIDs[gi],
				runID,
				projDate,
				aggregationSource,
				fmt.Sprintf("Monthly aggregated projection results for %s", projDate.Format("2006-01")),
			})
		}
		copiedTxns, err := tx.CopyFrom(
			ctx,
			pgx.Identifier{"transactions"},
			[]string{"id", "projection_run_id", "projection_date", "source", "description"},
			pgx.CopyFromRows(txnRows),
		)
		if err != nil {
			return fmt.Errorf("copy transactions: %w", err)
		}
		if int(copiedTxns) != len(txnRows) {
			return fmt.Errorf("copy transactions: copied %d rows, want %d", copiedTxns, len(txnRows))
		}
	}

	if len(journalRows) > 0 {
		copied, err := tx.CopyFrom(
			ctx,
			pgx.Identifier{"journal_entries"},
			[]string{"transaction_id", "account_id", "debit", "credit", "description"},
			pgx.CopyFromRows(journalRows),
		)
		if err != nil {
			return fmt.Errorf("copy journal_entries: %w", err)
		}
		if int(copied) != len(journalRows) {
			return fmt.Errorf("copy journal_entries: copied %d rows, want %d", copied, len(journalRows))
		}
	}

	return nil
}

// groupByMonth splits a sorted slice of aggregated entries into per-month groups.
func groupByMonth(entries []AggregatedEntry) []monthGroup {
	if len(entries) == 0 {
		return nil
	}
	var groups []monthGroup
	current := monthGroup{monthStart: entries[0].MonthStart}
	for _, e := range entries {
		if !e.MonthStart.Equal(current.monthStart) {
			groups = append(groups, current)
			current = monthGroup{monthStart: e.MonthStart}
		}
		current.entries = append(current.entries, e)
	}
	groups = append(groups, current)
	return groups
}

// verifyBalance checks that total debits equal total credits for each month group.
func verifyBalance(groups []monthGroup) error {
	for _, g := range groups {
		totalDebit := decimal.Zero
		totalCredit := decimal.Zero
		for _, e := range g.entries {
			totalDebit = totalDebit.Add(e.TotalDebit)
			totalCredit = totalCredit.Add(e.TotalCredit)
		}
		if !totalDebit.Equal(totalCredit) {
			return fmt.Errorf("balance check failed for %s: debits=%s credits=%s",
				g.monthStart.Format("2006-01"), totalDebit, totalCredit)
		}
	}
	return nil
}
