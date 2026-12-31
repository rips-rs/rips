package database

import (
	"context"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"testing/fstest"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

type fakeMigRow struct {
	count int
}

func (r fakeMigRow) Scan(dest ...any) error {
	*(dest[0].(*int)) = r.count
	return nil
}

type fakeMigDB struct {
	mu          sync.Mutex
	txMu        sync.Mutex
	applied     map[string]bool
	execHistory []string
	failOnSQL   string
	commits     int
	rollbacks   int
}

type fakeMigTx struct {
	db        *fakeMigDB
	locked    bool
	stagedSQL []string
	stagedAdd []string
	finished  bool
}

func (db *fakeMigDB) BeginTx(_ context.Context) (migrationTx, error) {
	return &fakeMigTx{db: db}, nil
}

func (tx *fakeMigTx) Exec(_ context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
	if strings.Contains(sql, "pg_advisory_xact_lock") {
		if !tx.locked {
			tx.db.txMu.Lock()
			tx.locked = true
		}
		return pgconn.NewCommandTag("SELECT 1"), nil
	}
	if !tx.locked {
		return pgconn.CommandTag{}, errors.New("DDL/DML executed outside pg_advisory_xact_lock")
	}
	if tx.db.failOnSQL != "" && strings.Contains(sql, tx.db.failOnSQL) {
		return pgconn.CommandTag{}, errors.New("simulated migration failure")
	}
	if strings.HasPrefix(strings.TrimSpace(sql), "INSERT INTO applied_migrations") {
		tx.stagedAdd = append(tx.stagedAdd, args[0].(string))
		return pgconn.NewCommandTag("INSERT 0 1"), nil
	}
	tx.stagedSQL = append(tx.stagedSQL, sql)
	return pgconn.NewCommandTag("OK"), nil
}

func (tx *fakeMigTx) QueryRow(_ context.Context, _ string, args ...any) pgx.Row {
	name := args[0].(string)
	tx.db.mu.Lock()
	defer tx.db.mu.Unlock()
	if tx.db.applied[name] {
		return fakeMigRow{count: 1}
	}
	return fakeMigRow{count: 0}
}

func (tx *fakeMigTx) Commit(_ context.Context) error {
	if tx.finished {
		return nil
	}
	tx.finished = true
	tx.db.mu.Lock()
	tx.db.execHistory = append(tx.db.execHistory, tx.stagedSQL...)
	for _, name := range tx.stagedAdd {
		tx.db.applied[name] = true
	}
	tx.db.commits++
	tx.db.mu.Unlock()
	if tx.locked {
		tx.db.txMu.Unlock()
	}
	return nil
}

func (tx *fakeMigTx) Rollback(_ context.Context) error {
	if tx.finished {
		return nil
	}
	tx.finished = true
	tx.db.mu.Lock()
	tx.db.rollbacks++
	tx.db.mu.Unlock()
	if tx.locked {
		tx.db.txMu.Unlock()
	}
	return nil
}

var _ pgx.Row = fakeMigRow{}

func TestMigrate_AdvisoryLockedTransactionsAndRollbackOnFailure(t *testing.T) {
	ctx := context.Background()
	memFS := fstest.MapFS{
		"migrations/001_first.sql":  {Data: []byte("CREATE TABLE t1 (id INT);")},
		"migrations/002_broken.sql": {Data: []byte("ALTER TABLE t1 BROKEN;")},
	}

	db := &fakeMigDB{
		applied:   make(map[string]bool),
		failOnSQL: "BROKEN",
	}

	if err := migrateWithFS(ctx, db, memFS, "migrations"); err == nil {
		t.Fatal("expected error from broken 002 migration")
	}
	if !db.applied["001_first.sql"] {
		t.Error("expected 001_first.sql to be committed")
	}
	if db.applied["002_broken.sql"] {
		t.Error("002_broken.sql must be rolled back and not recorded in applied_migrations")
	}

	// Fix 002 and run two concurrent Migrate calls: 002 must apply once total.
	db.failOnSQL = ""
	var wg sync.WaitGroup
	wg.Add(2)
	for range 2 {
		go func() {
			defer wg.Done()
			if err := migrateWithFS(ctx, db, memFS, "migrations"); err != nil {
				t.Errorf("concurrent migrateWithFS: %v", err)
			}
		}()
	}
	wg.Wait()

	if !db.applied["002_broken.sql"] {
		t.Error("expected 002_broken.sql applied after fix")
	}
	var count002 int
	for _, sql := range db.execHistory {
		if strings.Contains(sql, "ALTER TABLE t1") {
			count002++
		}
	}
	if count002 != 1 {
		t.Errorf("002 SQL executed %d times across concurrent callers, want 1", count002)
	}
}

func TestEmbeddedGoMigrations_DecoupledAndNoManualBeginCommit(t *testing.T) {
	entries, err := fs.ReadDir(migrationsFS, "migrations")
	if err != nil {
		t.Fatalf("ReadDir embedded migrations: %v", err)
	}
	has014 := false
	for _, e := range entries {
		if strings.HasPrefix(e.Name(), "014_") {
			has014 = true
		}
		raw, err := fs.ReadFile(migrationsFS, "migrations/"+e.Name())
		if err != nil {
			t.Fatalf("ReadFile %s: %v", e.Name(), err)
		}
		sql := string(raw)
		for _, line := range strings.Split(sql, "\n") {
			trimmed := strings.ToUpper(strings.TrimSpace(line))
			if trimmed == "BEGIN;" || trimmed == "COMMIT;" {
				t.Errorf("migration %s contains manual top-level %s (incompatible with pgx.Tx wrapper)", e.Name(), trimmed)
			}
		}
		// Go migrations must stay decoupled from root-managed `transactions` / `journal_entries`.
		if strings.Contains(sql, "ON transactions(") || strings.Contains(sql, "ON journal_entries(") {
			t.Errorf("Go migration %s touches root-managed ledger tables; keep PG migration systems decoupled", e.Name())
		}
	}
	if !has014 {
		t.Error("expected Go migration 014 in rips-server/internal/database/migrations/")
	}

	// Verify stale rips-server/migrations/ duplicate directory is gone.
	staleDir := filepath.Join("..", "..", "migrations")
	if _, err := os.Stat(staleDir); !os.IsNotExist(err) {
		t.Errorf("stale duplicate directory %s still exists (err=%v)", staleDir, err)
	}

	// Verify Go migration 014 includes idx_jobs_run_id, idx_jobs_queued_claim, and ISWL/PAR_WL/FA/MYGA.
	raw014, err := fs.ReadFile(migrationsFS, "migrations/014_indexes_and_constraints.sql")
	if err != nil {
		t.Fatalf("read 014_indexes_and_constraints.sql: %v", err)
	}
	s014 := string(raw014)
	for _, tok := range []string{"idx_jobs_run_id", "idx_jobs_queued_claim", "'ISWL'", "'PAR_WL'", "'FA'", "'MYGA'"} {
		if !strings.Contains(s014, tok) {
			t.Errorf("014_indexes_and_constraints.sql missing %s", tok)
		}
	}

	// Verify root migration includes idx_transactions_projection_run_id and idx_transactions_ledger_agg_uniq with projection_date.
	rootMig := filepath.Join("..", "..", "..", "migrations", "20261117000000_transactions_run_indexes.sql")
	rawRoot, err := os.ReadFile(rootMig)
	if err != nil {
		t.Fatalf("read root migration: %v", err)
	}
	sRoot := string(rawRoot)
	for _, tok := range []string{
		"idx_transactions_projection_run_id",
		"idx_transactions_ledger_agg_uniq",
		"ON transactions(projection_run_id, projection_date)",
		"WHERE source = 'ledger-aggregation'",
	} {
		if !strings.Contains(sRoot, tok) {
			t.Errorf("root migration missing %q", tok)
		}
	}

	// Verify Go migration 009 is idempotent (ADD COLUMN IF NOT EXISTS).
	raw009, err := fs.ReadFile(migrationsFS, "migrations/009_add_preserve_results.sql")
	if err != nil {
		t.Fatalf("read 009_add_preserve_results.sql: %v", err)
	}
	if !strings.Contains(string(raw009), "ADD COLUMN IF NOT EXISTS preserve_results") {
		t.Errorf("009_add_preserve_results.sql missing IF NOT EXISTS")
	}

	// Verify Go migration 016 adds 'RILA', widens total_transactions to BIGINT,
	// enforces jobs_status_chk, and drops redundant idx_inforce_policies_load.
	raw016, err := fs.ReadFile(migrationsFS, "migrations/016_rila_and_schema_hardening.sql")
	if err != nil {
		t.Fatalf("read 016_rila_and_schema_hardening.sql: %v", err)
	}
	s016 := string(raw016)
	for _, tok := range []string{
		"'RILA'",
		"ALTER COLUMN total_transactions TYPE BIGINT",
		"jobs_status_chk",
		"DROP INDEX IF EXISTS idx_inforce_policies_load",
	} {
		if !strings.Contains(s016, tok) {
			t.Errorf("016_rila_and_schema_hardening.sql missing %q", tok)
		}
	}

	raw017, err := fs.ReadFile(migrationsFS, "migrations/017_add_job_quality_and_controls.sql")
	if err != nil {
		t.Fatalf("read 017_add_job_quality_and_controls.sql: %v", err)
	}
	for _, tok := range []string{"control_catalog_version", "result_quality", "publication_status", "job_control_attempts", "ON DELETE CASCADE"} {
		if !strings.Contains(string(raw017), tok) {
			t.Errorf("017_add_job_quality_and_controls.sql missing %q", tok)
		}
	}

	raw018, err := fs.ReadFile(migrationsFS, "migrations/018_add_assurance_reason.sql")
	if err != nil {
		t.Fatalf("read 018_add_assurance_reason.sql: %v", err)
	}
	for _, tok := range []string{
		"ALTER TABLE jobs ADD COLUMN IF NOT EXISTS assurance_reason TEXT",
		"ALTER TABLE job_control_attempts ADD COLUMN IF NOT EXISTS assurance_reason TEXT",
	} {
		if !strings.Contains(string(raw018), tok) {
			t.Errorf("018_add_assurance_reason.sql missing %q", tok)
		}
	}

	// Verify root ledger constraints migration adds all four constraints cleanly.
	constraintsMig := filepath.Join("..", "..", "..", "migrations", "20261208000000_add_ledger_schema_constraints.sql")
	rawConstraints, err := os.ReadFile(constraintsMig)
	if err != nil {
		t.Fatalf("read ledger constraints migration: %v", err)
	}
	sConstraints := string(rawConstraints)
	for _, tok := range []string{
		"chart_of_accounts_account_type_chk",
		"block_account_mappings_account_code_fk",
		"default_account_mappings_account_code_fk",
		"transactions_scope_chk",
		"source = 'ledger-aggregation'",
	} {
		if !strings.Contains(sConstraints, tok) {
			t.Errorf("20261208000000_add_ledger_schema_constraints.sql missing %q", tok)
		}
	}
}
