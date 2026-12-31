package database

import (
	"context"
	"embed"
	"fmt"
	"io/fs"
	"log/slog"
	"sort"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
)

// migrationsFS embeds all SQL migration files at compile time.
//
//go:embed migrations/*.sql
var migrationsFS embed.FS

// migrationAdvisoryLockKey serializes concurrent database.Migrate invocations
// across server instances ("RIPS_MIG" in ASCII hex).
const migrationAdvisoryLockKey int64 = 0x524950535f4d4947

type migrationTx interface {
	Exec(ctx context.Context, sql string, arguments ...any) (pgconn.CommandTag, error)
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
	Commit(ctx context.Context) error
	Rollback(ctx context.Context) error
}

type migrationBeginner interface {
	BeginTx(ctx context.Context) (migrationTx, error)
}

type pgxPoolBeginner struct {
	pool *pgxpool.Pool
}

func (p pgxPoolBeginner) BeginTx(ctx context.Context) (migrationTx, error) {
	return p.pool.Begin(ctx)
}

// Migrate applies all pending migrations in sorted order, wrapping both the
// applied_migrations bootstrap and each individual migration file + tracking
// insert in a transaction guarded by pg_advisory_xact_lock.
func Migrate(ctx context.Context, pool *pgxpool.Pool) error {
	return migrateWithFS(ctx, pgxPoolBeginner{pool: pool}, migrationsFS, "migrations")
}

func migrateWithFS(ctx context.Context, db migrationBeginner, fsys fs.FS, dir string) error {
	// Bootstrap applied_migrations inside an advisory-locked transaction so
	// concurrent startups never race on CREATE TABLE IF NOT EXISTS.
	if err := withAdvisoryTx(ctx, db, func(tx migrationTx) error {
		_, err := tx.Exec(ctx, `
			CREATE TABLE IF NOT EXISTS applied_migrations (
				name VARCHAR(255) PRIMARY KEY,
				applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
			)
		`)
		if err != nil {
			return fmt.Errorf("create migrations table: %w", err)
		}
		return nil
	}); err != nil {
		return err
	}

	entries, err := fs.ReadDir(fsys, dir)
	if err != nil {
		return fmt.Errorf("read migrations dir: %w", err)
	}

	names := make([]string, 0, len(entries))
	for _, e := range entries {
		if !e.IsDir() {
			names = append(names, e.Name())
		}
	}
	sort.Strings(names)

	for _, name := range names {
		sqlBytes, err := fs.ReadFile(fsys, dir+"/"+name)
		if err != nil {
			return fmt.Errorf("read migration %s: %w", name, err)
		}

		if err := applySingleMigration(ctx, db, name, string(sqlBytes)); err != nil {
			return err
		}
	}

	return nil
}

func applySingleMigration(ctx context.Context, db migrationBeginner, name, sql string) error {
	tx, err := db.BeginTx(ctx)
	if err != nil {
		return fmt.Errorf("begin migration %s: %w", name, err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	if _, err := tx.Exec(ctx, "SELECT pg_advisory_xact_lock($1)", migrationAdvisoryLockKey); err != nil {
		return fmt.Errorf("lock migration %s: %w", name, err)
	}

	var count int
	if err := tx.QueryRow(ctx,
		"SELECT COUNT(*) FROM applied_migrations WHERE name = $1", name,
	).Scan(&count); err != nil {
		return fmt.Errorf("check migration %s: %w", name, err)
	}
	if count > 0 {
		return nil
	}

	slog.Info("applying migration", "name", name)

	if _, err := tx.Exec(ctx, sql); err != nil {
		return fmt.Errorf("apply migration %s: %w", name, err)
	}

	if _, err := tx.Exec(ctx,
		"INSERT INTO applied_migrations (name) VALUES ($1)", name,
	); err != nil {
		return fmt.Errorf("record migration %s: %w", name, err)
	}

	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit migration %s: %w", name, err)
	}

	slog.Info("migration applied", "name", name)
	return nil
}

func withAdvisoryTx(ctx context.Context, db migrationBeginner, fn func(tx migrationTx) error) error {
	tx, err := db.BeginTx(ctx)
	if err != nil {
		return fmt.Errorf("begin transaction: %w", err)
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	if _, err := tx.Exec(ctx, "SELECT pg_advisory_xact_lock($1)", migrationAdvisoryLockKey); err != nil {
		return fmt.Errorf("acquire migration advisory lock: %w", err)
	}
	if err := fn(tx); err != nil {
		return err
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit transaction: %w", err)
	}
	return nil
}
