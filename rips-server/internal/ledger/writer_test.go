package ledger

import (
	"context"
	"errors"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgtype"
	"github.com/shopspring/decimal"
)

type fakeBoolRow struct {
	val bool
}

func (r fakeBoolRow) Scan(dest ...any) error {
	*(dest[0].(*bool)) = r.val
	return nil
}

type fakeLedgerDB struct {
	mu             sync.Mutex
	lockMu         sync.Mutex
	aggregatedRuns map[uuid.UUID]bool
	txnInserts     int
	copyCalls      int
	copiedRows     [][]any
}

type fakeWriteTx struct {
	db          *fakeLedgerDB
	locked      bool
	stagedRunID *uuid.UUID
	stagedTxns  int
	stagedCopy  [][]any
	done        bool
}

func (db *fakeLedgerDB) beginTx(_ context.Context) (ledgerWriteTx, error) {
	return &fakeWriteTx{db: db}, nil
}

func (tx *fakeWriteTx) Exec(_ context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
	if strings.Contains(sql, "pg_advisory_xact_lock") {
		if !tx.locked {
			tx.db.lockMu.Lock()
			tx.locked = true
		}
		return pgconn.NewCommandTag("SELECT 1"), nil
	}
	if !tx.locked {
		return pgconn.CommandTag{}, errors.New("write executed before pg_advisory_xact_lock")
	}
	if strings.Contains(sql, "INSERT INTO journal_entries") {
		return pgconn.CommandTag{}, errors.New("per-row INSERT INTO journal_entries must be replaced by tx.CopyFrom")
	}
	if strings.Contains(sql, "INSERT INTO transactions") {
		return pgconn.CommandTag{}, errors.New("per-row INSERT INTO transactions must be replaced by tx.CopyFrom")
	}
	return pgconn.NewCommandTag("INSERT 0 1"), nil
}

func (tx *fakeWriteTx) QueryRow(_ context.Context, sql string, args ...any) pgx.Row {
	if !tx.locked {
		panic("alreadyAggregated called outside pg_advisory_xact_lock")
	}
	if strings.Contains(sql, "FROM transactions") {
		runID := args[0].(uuid.UUID)
		tx.db.mu.Lock()
		exists := tx.db.aggregatedRuns[runID]
		tx.db.mu.Unlock()
		return fakeBoolRow{val: exists}
	}
	return fakeBoolRow{}
}

func (tx *fakeWriteTx) CopyFrom(_ context.Context, table pgx.Identifier, cols []string, src pgx.CopyFromSource) (int64, error) {
	if !tx.locked {
		return 0, errors.New("CopyFrom called before pg_advisory_xact_lock")
	}
	if len(table) != 1 || (table[0] != "journal_entries" && table[0] != "transactions") {
		return 0, errors.New("unexpected CopyFrom table")
	}
	if len(cols) != 5 {
		return 0, errors.New("unexpected CopyFrom column count")
	}

	// Validate binary OID encoding on every CopyFrom column via pgtype.NewMap()
	// so any type mismatch (e.g. shopspring/decimal -> NUMERIC, time.Time -> DATE)
	// fails immediately in unit tests.
	m := pgtype.NewMap()
	var oids []uint32
	if table[0] == "transactions" {
		oids = []uint32{pgtype.UUIDOID, pgtype.UUIDOID, pgtype.DateOID, pgtype.TextOID, pgtype.TextOID}
	} else {
		oids = []uint32{pgtype.UUIDOID, pgtype.UUIDOID, pgtype.NumericOID, pgtype.NumericOID, pgtype.TextOID}
	}

	var n int64
	for src.Next() {
		vals, err := src.Values()
		if err != nil {
			return n, err
		}
		for i, v := range vals {
			if _, err := m.Encode(oids[i], pgx.BinaryFormatCode, v, nil); err != nil {
				return n, err
			}
		}
		if table[0] == "transactions" {
			runID := vals[1].(uuid.UUID)
			tx.stagedRunID = &runID
			tx.stagedTxns++
		} else {
			cp := append([]any(nil), vals...)
			tx.stagedCopy = append(tx.stagedCopy, cp)
		}
		n++
	}
	return n, src.Err()
}

func (tx *fakeWriteTx) Commit(_ context.Context) error {
	if tx.done {
		return nil
	}
	tx.done = true
	tx.db.mu.Lock()
	if tx.stagedRunID != nil {
		tx.db.aggregatedRuns[*tx.stagedRunID] = true
	}
	tx.db.txnInserts += tx.stagedTxns
	if len(tx.stagedCopy) > 0 {
		tx.db.copyCalls++
		tx.db.copiedRows = append(tx.db.copiedRows, tx.stagedCopy...)
	}
	tx.db.mu.Unlock()
	if tx.locked {
		tx.db.lockMu.Unlock()
	}
	return nil
}

func (tx *fakeWriteTx) Rollback(_ context.Context) error {
	if tx.done {
		return nil
	}
	tx.done = true
	if tx.locked {
		tx.db.lockMu.Unlock()
	}
	return nil
}

func TestAggregateRun_ZeroRowSkippedAndConcurrentCopyFromIdempotency(t *testing.T) {
	ctx := context.Background()
	db := &fakeLedgerDB{aggregatedRuns: make(map[uuid.UUID]bool)}

	accCash := uuid.New()
	accPrem := uuid.New()
	accountMap := map[string]uuid.UUID{
		"00110100": accCash,
		"30411001": accPrem, // may be inactive in PG; loadAccountMap loads all accounts
	}

	// 1. 0-row ClickHouse run returns AggregationSkipped ("skipped"), never opening a write tx.
	zeroAgg := &Aggregator{
		fetchEntries: func(_ context.Context, _ uuid.UUID) ([]AggregatedEntry, error) {
			return nil, nil
		},
		loadAccounts:   func(_ context.Context) (map[string]uuid.UUID, error) { return accountMap, nil },
		beginWriteTxFn: db.beginTx,
	}
	statusZero, err := zeroAgg.AggregateRun(ctx, uuid.New(), "2025-12-31", "empty-run", "alice")
	if err != nil {
		t.Fatalf("AggregateRun(0 rows): %v", err)
	}
	if statusZero != AggregationSkipped {
		t.Fatalf("0-row AggregateRun status = %q, want %q", statusZero, AggregationSkipped)
	}
	if db.txnInserts != 0 || db.copyCalls != 0 {
		t.Fatalf("expected 0 writes on skipped run, got txns=%d copy=%d", db.txnInserts, db.copyCalls)
	}

	// 2. Concurrent AggregateRun calls for the same runID serialize under
	// pg_advisory_xact_lock and bulk-insert journal_entries once via CopyFrom.
	runID := uuid.New()
	m1 := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	m2 := time.Date(2026, 2, 1, 0, 0, 0, 0, time.UTC)
	entries := []AggregatedEntry{
		{MonthStart: m1, AccountCode: "00110100", TotalDebit: decimal.RequireFromString("1250.5000"), TotalCredit: decimal.Zero},
		{MonthStart: m1, AccountCode: "30411001", TotalDebit: decimal.Zero, TotalCredit: decimal.RequireFromString("1250.5000")},
		{MonthStart: m2, AccountCode: "00110100", TotalDebit: decimal.RequireFromString("900.2500"), TotalCredit: decimal.Zero},
		{MonthStart: m2, AccountCode: "30411001", TotalDebit: decimal.Zero, TotalCredit: decimal.RequireFromString("900.2500")},
	}

	agg := &Aggregator{
		fetchEntries: func(_ context.Context, _ uuid.UUID) ([]AggregatedEntry, error) {
			return entries, nil
		},
		loadAccounts:   func(_ context.Context) (map[string]uuid.UUID, error) { return accountMap, nil },
		beginWriteTxFn: db.beginTx,
	}

	const callers = 8
	var wg sync.WaitGroup
	wg.Add(callers)
	for range callers {
		go func() {
			defer wg.Done()
			got, err := agg.AggregateRun(ctx, runID, "2025-12-31", "concurrent-run", "alice")
			if err != nil {
				t.Errorf("concurrent AggregateRun: %v", err)
			}
			if got != AggregationCompleted {
				t.Errorf("concurrent AggregateRun status = %q, want %q", got, AggregationCompleted)
			}
		}()
	}
	wg.Wait()

	if db.copyCalls != 1 {
		t.Fatalf("CopyFrom calls = %d across %d concurrent triggers, want 1", db.copyCalls, callers)
	}
	if db.txnInserts != 2 {
		t.Fatalf("transactions inserted = %d, want 2 (one per month)", db.txnInserts)
	}
	if len(db.copiedRows) != 4 {
		t.Fatalf("copied journal_entries = %d, want 4", len(db.copiedRows))
	}
}
