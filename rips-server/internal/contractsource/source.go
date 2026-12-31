// Package contractsource provides an abstraction for listing available
// contract/inforce data from various backends.
//
// The Go server uses this to populate UI dropdowns with available snapshots.
// The actual data reading is done by the Rust engine, which connects to
// the database directly — no intermediate copies or temp files.
//
// # Extending to other data types
//
// This pattern (Source interface + CSV/Postgres implementations) can be
// reused for any tabular input: asset holdings, rate tables, assumptions.
// The key principle: the Go server lists what's available for the UI,
// the Rust engine reads the data directly from the source system.
//
//  1. Define a Source implementation with ListSnapshots for your data type
//  2. Wire it into the dashboard form (dropdown populated from snapshots)
//  3. Pass the source type + snapshot ID through the engine config JSON
//  4. Add a database read path in the Rust engine for that data type
//
// See this package for the complete contract example.
package contractsource

import (
	"context"

	"github.com/jackc/pgx/v5/pgxpool"
)

// Source lists available data snapshots from a backend.
// The Go server uses this for UI population only — the Rust engine
// reads the actual data directly from the source.
type Source interface {
	// Name returns a human-readable name (e.g., "CSV", "PostgreSQL").
	Name() string

	// Available returns true if this source is configured and reachable.
	Available() bool

	// ListSnapshots returns available data extracts for the UI.
	ListSnapshots(ctx context.Context) ([]Snapshot, error)
}

// Snapshot represents an available data extract.
type Snapshot struct {
	// Unique identifier (file path for CSV, date/key for database).
	ID string
	// Human-readable label for the UI dropdown.
	Label string
	// Number of records (0 if unknown).
	RecordCount int
}

// NewPostgresContractSource creates a PostgreSQL source for contracts backed
// by the inforce_loads / inforce_policies tables.
func NewPostgresContractSource(pool *pgxpool.Pool) Source {
	return NewPostgresSource(pool)
}
