package ledger

// error_client.go — CHClient methods for reading and writing error rows.
//
// InsertRunErrors and InsertSystemErrors use the native binary batch
// protocol even for N=1 rows because it is cheaper than per-row Exec
// (columnar wire format, fewer round-trips). Callers are responsible for
// non-fatal handling: on CH unavailability, log via slog and continue.
//
// FetchRunErrors and FetchSystemErrors are read paths used by the PR-4
// read surface. Both accept a filter struct and produce a dynamic WHERE
// clause with positional parameters.

import (
	"context"
	"fmt"
	"strings"
	"time"

	"github.com/google/uuid"
)

// InsertRunErrors writes a batch of run-scoped error rows to the
// `run_errors` ClickHouse table. The batch API is used even for N=1
// rows because the binary columnar wire format is cheaper than repeated
// per-row Exec round-trips. Callers must handle the returned error
// non-fatally — consistent with every other tracestore writer in this
// codebase.
func (c *CHClient) InsertRunErrors(ctx context.Context, rows []RunErrorRow) error {
	// Explicit column list omits the server-defaulted `insert_time`
	// (DEFAULT now64(3)); without it, clickhouse-go expects every table
	// column and AppendStruct fails on the missing `insert_time` field.
	batch, err := c.conn.PrepareBatch(ctx, "INSERT INTO run_errors "+
		"(run_id, job_id, occurred_at, source, phase, severity, message, details, engine_version, worker_id)")
	if err != nil {
		return fmt.Errorf("prepare run_errors batch: %w", err)
	}
	for _, r := range rows {
		if err := batch.AppendStruct(&r); err != nil {
			_ = batch.Abort()
			return fmt.Errorf("append run_error row: %w", err)
		}
	}
	return batch.Send()
}

// InsertSystemErrors writes a batch of system-level error rows to the
// `system_errors` ClickHouse table. Same batch semantics as InsertRunErrors.
// Callers log and discard on error — writes are best-effort observability data.
func (c *CHClient) InsertSystemErrors(ctx context.Context, rows []SystemErrorRow) error {
	// Explicit column list omits the server-defaulted `insert_time`
	// (DEFAULT now64(3)) — see InsertRunErrors for the rationale.
	batch, err := c.conn.PrepareBatch(ctx, "INSERT INTO system_errors "+
		"(occurred_at, source, severity, message, details, component)")
	if err != nil {
		return fmt.Errorf("prepare system_errors batch: %w", err)
	}
	for _, r := range rows {
		if err := batch.AppendStruct(&r); err != nil {
			_ = batch.Abort()
			return fmt.Errorf("append system_error row: %w", err)
		}
	}
	return batch.Send()
}

// RunErrorFilter defines optional predicates for FetchRunErrors.
// Zero value produces an unfiltered query ordered by occurred_at DESC
// with Limit defaulting to 100.
type RunErrorFilter struct {
	RunID    uuid.UUID  // zero UUID = no filter
	Source   string     // empty = no filter
	Severity string     // empty = no filter
	Since    *time.Time // inclusive lower bound on occurred_at
	Until    *time.Time // inclusive upper bound on occurred_at
	Limit    int        // 0 = default 100; clamped to 1000
}

// SystemErrorFilter defines optional predicates for FetchSystemErrors.
// Zero value produces an unfiltered query ordered by occurred_at DESC
// with Limit defaulting to 100.
type SystemErrorFilter struct {
	Source    string     // empty = no filter
	Severity  string     // empty = no filter
	Component string     // empty = no filter
	Since     *time.Time // inclusive lower bound on occurred_at
	Until     *time.Time // inclusive upper bound on occurred_at
	Limit     int        // 0 = default 100; clamped to 1000
}

// clampLimit applies bounds to a caller-supplied limit: 0 → 100,
// > 1000 → 1000. The returned value is always in [1, 1000].
func clampLimit(limit int) int {
	if limit <= 0 {
		return 100
	}
	if limit > 1000 {
		return 1000
	}
	return limit
}

// FetchRunErrors returns up to filter.Limit rows from `run_errors`
// matching the provided filter predicates. Returns an empty slice
// (not an error) when no rows match. Returns the ClickHouse error
// when the query itself fails. Results are ordered by occurred_at DESC.
//
// Limit is clamped to [1, 1000]; 0 defaults to 100.
func (c *CHClient) FetchRunErrors(ctx context.Context, f RunErrorFilter) ([]RunErrorRow, error) {
	limit := clampLimit(f.Limit)

	var (
		where  []string
		args   []any
		paramN int
	)
	nextParam := func() string {
		paramN++
		return fmt.Sprintf("$%d", paramN)
	}

	where = append(where, "1=1")

	if f.RunID != uuid.Nil {
		where = append(where, fmt.Sprintf("run_id = %s", nextParam()))
		args = append(args, f.RunID)
	}
	if f.Source != "" {
		where = append(where, fmt.Sprintf("source = %s", nextParam()))
		args = append(args, f.Source)
	}
	if f.Severity != "" {
		where = append(where, fmt.Sprintf("severity = %s", nextParam()))
		args = append(args, f.Severity)
	}
	if f.Since != nil {
		where = append(where, fmt.Sprintf("occurred_at >= %s", nextParam()))
		args = append(args, *f.Since)
	}
	if f.Until != nil {
		where = append(where, fmt.Sprintf("occurred_at <= %s", nextParam()))
		args = append(args, *f.Until)
	}

	query := fmt.Sprintf(`
		SELECT
			run_id, job_id, occurred_at, source, phase, severity,
			message, details, engine_version, worker_id
		FROM run_errors
		WHERE %s
		ORDER BY occurred_at DESC
		LIMIT %d
	`, strings.Join(where, " AND "), limit)

	rows, err := c.conn.Query(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("query run_errors: %w", err)
	}
	defer rows.Close()

	var out []RunErrorRow
	for rows.Next() {
		var r RunErrorRow
		if err := rows.Scan(
			&r.RunID, &r.JobID, &r.OccurredAt, &r.Source, &r.Phase, &r.Severity,
			&r.Message, &r.Details, &r.EngineVersion, &r.WorkerID,
		); err != nil {
			return nil, fmt.Errorf("scan run_errors row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate run_errors rows: %w", err)
	}
	return out, nil
}

// FetchSystemErrors returns up to filter.Limit rows from `system_errors`
// matching the provided filter predicates. Returns an empty slice
// (not an error) when no rows match. Results are ordered by occurred_at DESC.
//
// Limit is clamped to [1, 1000]; 0 defaults to 100.
func (c *CHClient) FetchSystemErrors(ctx context.Context, f SystemErrorFilter) ([]SystemErrorRow, error) {
	limit := clampLimit(f.Limit)

	var (
		where  []string
		args   []any
		paramN int
	)
	nextParam := func() string {
		paramN++
		return fmt.Sprintf("$%d", paramN)
	}

	where = append(where, "1=1")

	if f.Source != "" {
		where = append(where, fmt.Sprintf("source = %s", nextParam()))
		args = append(args, f.Source)
	}
	if f.Severity != "" {
		where = append(where, fmt.Sprintf("severity = %s", nextParam()))
		args = append(args, f.Severity)
	}
	if f.Component != "" {
		where = append(where, fmt.Sprintf("component = %s", nextParam()))
		args = append(args, f.Component)
	}
	if f.Since != nil {
		where = append(where, fmt.Sprintf("occurred_at >= %s", nextParam()))
		args = append(args, *f.Since)
	}
	if f.Until != nil {
		where = append(where, fmt.Sprintf("occurred_at <= %s", nextParam()))
		args = append(args, *f.Until)
	}

	query := fmt.Sprintf(`
		SELECT
			occurred_at, source, severity, message, details, component
		FROM system_errors
		WHERE %s
		ORDER BY occurred_at DESC
		LIMIT %d
	`, strings.Join(where, " AND "), limit)

	rows, err := c.conn.Query(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("query system_errors: %w", err)
	}
	defer rows.Close()

	var out []SystemErrorRow
	for rows.Next() {
		var r SystemErrorRow
		if err := rows.Scan(
			&r.OccurredAt, &r.Source, &r.Severity, &r.Message, &r.Details, &r.Component,
		); err != nil {
			return nil, fmt.Errorf("scan system_errors row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate system_errors rows: %w", err)
	}
	return out, nil
}
