// Package ledger aggregates projection transactions from ClickHouse (working
// ledger) into PostgreSQL (books of record) as balanced double-entry
// accounting entries.
//
// The package's `CHClient` also serves as the read-only ClickHouse handle
// for non-ledger projection-data queries (e.g. direction-change history) so
// the server keeps a single CH connection rather than one per consumer.
// Functionally these reads have nothing to do with double-entry accounting,
// but giving them their own connection-management package would just
// duplicate `NewCHClient`.
package ledger

import (
	"context"
	"fmt"
	"net/url"
	"strings"
	"time"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
	"github.com/shopspring/decimal"
)

// CHConfig holds ClickHouse connection parameters.
// Environment variables match the Rust engine (CLICKHOUSE_*).
type CHConfig struct {
	URL      string // e.g. "http://localhost:8123" — operator's HTTP URL; kept consistent with chmcp / Rust engine env
	Database string // e.g. "projections"
	Username string
	Password string
	// NativePort is the port for the native TCP protocol, used by this
	// Go client (HTTP stays on `URL` for chmcp / curl / Tabix). 0 falls
	// back to 9000, the ClickHouse default. Override via
	// CLICKHOUSE_NATIVE_PORT for non-default deployments.
	NativePort int
}

// CHClient wraps a ClickHouse connection for reading aggregated projection data.
type CHClient struct {
	conn clickhouse.Conn
}

// NewCHClient opens a connection to ClickHouse over the native TCP
// protocol (default port 9000). Native is chosen over HTTP because:
//
//   - ~2–3× faster bulk inserts (binary columnar wire format vs
//     line-based HTTP)
//   - Streaming aggregation results — the client can iterate rows as
//     they arrive instead of buffering the full response
//
// HTTP (port 8123) stays available on the CH server for `chmcp`,
// curl, Tabix, and other ad-hoc admin tools — this client just
// doesn't use it.
//
// `DialTimeout: 5s` is set explicitly because the clickhouse-go
// default is 30s — too long for a server-startup ping when CH is
// briefly unreachable (restart, network blip, misconfigured env).
// The connection is created unconditionally at server startup and a
// 30s block delays readiness probes / restart loops.
//
// Address resolution: `cfg.URL` is the operator's HTTP URL (kept that
// way for env-var consistency with `chmcp` and the Rust engine). The
// native port is derived as `host:CLICKHOUSE_NATIVE_PORT` (default
// 9000). Operators with a custom native port set the env var
// directly.
func NewCHClient(cfg CHConfig) (*CHClient, error) {
	addr, err := nativeAddr(cfg.URL, cfg.NativePort)
	if err != nil {
		return nil, fmt.Errorf("derive native address: %w", err)
	}
	conn, err := clickhouse.Open(&clickhouse.Options{
		Addr: []string{addr},
		Auth: clickhouse.Auth{
			Database: cfg.Database,
			Username: cfg.Username,
			Password: cfg.Password,
		},
		Protocol:    clickhouse.Native,
		DialTimeout: 5 * time.Second,
		Compression: &clickhouse.Compression{
			// LZ4 matches the Rust engine's default — keeps the wire
			// format consistent across writers and reduces bandwidth on
			// the network link without measurable CPU overhead.
			Method: clickhouse.CompressionLZ4,
		},
	})
	if err != nil {
		return nil, fmt.Errorf("open clickhouse (native %s): %w", addr, err)
	}
	if err := conn.Ping(context.Background()); err != nil {
		_ = conn.Close()
		return nil, fmt.Errorf("ping clickhouse (native %s): %w", addr, err)
	}
	return &CHClient{conn: conn}, nil
}

// nativeAddr derives the native-protocol `host:port` from the
// operator's HTTP URL plus an optional override port. Strips the
// `http://` / `https://` scheme and any path; replaces the port with
// the native one (default 9000).
func nativeAddr(httpURL string, overridePort int) (string, error) {
	if httpURL == "" {
		return "", fmt.Errorf("CLICKHOUSE_URL is empty")
	}
	// url.Parse is happy with bare host:port too, but we want to
	// strip an http:// scheme if present.
	u, err := url.Parse(httpURL)
	if err != nil {
		return "", fmt.Errorf("parse CLICKHOUSE_URL %q: %w", httpURL, err)
	}
	host := u.Hostname()
	if host == "" {
		// Bare "host:port" passed without scheme — Parse stuffs it
		// into Path. Recover by treating the original input as a
		// host[:port] pair.
		host, _, _ = strings.Cut(httpURL, ":")
	}
	if host == "" {
		return "", fmt.Errorf("could not extract host from CLICKHOUSE_URL %q", httpURL)
	}
	port := overridePort
	if port == 0 {
		port = 9000
	}
	return fmt.Sprintf("%s:%d", host, port), nil
}

// Close releases the ClickHouse connection.
func (c *CHClient) Close() error {
	return c.conn.Close()
}

// Conn returns the underlying ClickHouse connection.
// Used by audit handlers that call catalog.BuildAuditFromClickhouse directly
// rather than going through the CHClient wrapper methods.
func (c *CHClient) Conn() clickhouse.Conn {
	return c.conn
}

// AggregatedEntry is one row of the monthly-by-account aggregation.
type AggregatedEntry struct {
	MonthStart  time.Time
	AccountCode string
	AccountType int8 // 1=Asset, 2=Liability, 3=Equity, 4=Revenue, 5=Expense
	TotalDebit  decimal.Decimal
	TotalCredit decimal.Decimal
}

// FetchAggregated reads projection transactions for a run, aggregated to
// monthly totals per account code. Returns entries ordered by month then
// account code.
//
// Reads the `v_run_account_monthly` materialized view (Plan 5 follow-up
// to the demoted Plan 4 — pre-aggregates `projection_transactions` on
// insert). The view's underlying SummingMergeTree merges are
// background-asynchronous, so we still GROUP BY at read time to collapse
// any unmerged duplicates. The MV's row count is bounded by
// chart-of-accounts × months (a few hundred per run) regardless of
// policy count, so this query is dramatically smaller than the previous
// direct-GROUP-BY against projection_transactions.
func (c *CHClient) FetchAggregated(ctx context.Context, runID uuid.UUID) ([]AggregatedEntry, error) {
	rows, err := c.conn.Query(ctx, `
		SELECT
			month_start,
			account_code,
			account_type,
			sum(total_debit)  AS total_debit,
			sum(total_credit) AS total_credit
		FROM v_run_account_monthly
		WHERE projection_run_id = $1
		GROUP BY month_start, account_code, account_type
		HAVING total_debit != 0 OR total_credit != 0
		ORDER BY month_start, account_code
	`, runID)
	if err != nil {
		return nil, fmt.Errorf("query aggregated transactions: %w", err)
	}
	defer rows.Close()

	var entries []AggregatedEntry
	for rows.Next() {
		var e AggregatedEntry
		var debitRaw, creditRaw decimal.Decimal
		if err := rows.Scan(&e.MonthStart, &e.AccountCode, &e.AccountType, &debitRaw, &creditRaw); err != nil {
			return nil, fmt.Errorf("scan aggregated row: %w", err)
		}
		e.TotalDebit = debitRaw
		e.TotalCredit = creditRaw
		entries = append(entries, e)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate aggregated rows: %w", err)
	}
	return entries, nil
}

// DirectionChangeRow is one row of the `direction_changes` ClickHouse table,
// the persistent counterpart to the in-memory `jobs.DirectionChangeEntry`.
// Pointer fields are NULL-able in the schema; an empty Extras stays as the
// `"{}"` default, so callers can blindly JSON-parse without nil-checking.
type DirectionChangeRow struct {
	BlockID          string
	Month            uint32
	Kind             string
	Detail           string
	PercentageChange float64
	PrevValue        *float64
	NewValue         *float64
	Category         *string
	Extras           string
	InsertTime       time.Time
}

// DirectionChangeTrendPoint is one occurrence of a specific
// `(block_id, month, kind)` natural key on a specific run, paired with
// the magnitude that tripped the threshold. Used to render a sparkline
// of how a recurring direction-change has drifted across runs.
type DirectionChangeTrendPoint struct {
	RunID            uuid.UUID
	PercentageChange float64
	PrevValue        *float64
	NewValue         *float64
	Detail           string
	InsertTime       time.Time
}

// FetchDirectionChangeTrend returns up to `limit` occurrences of the
// given `(block_id, month, kind)` natural key across all persisted
// runs, ordered chronologically by ClickHouse insert_time (oldest
// first). Used by the trend viewer to plot magnitude history for a
// recurring direction-change pattern.
//
// Returns an empty slice (not an error) when no rows match. The
// natural key is the same one used by `DiffDirectionChanges` so a row
// pulled by this query joins cleanly to the corresponding row on the
// single-run view.
func (c *CHClient) FetchDirectionChangeTrend(
	ctx context.Context,
	blockID string,
	month uint32,
	kind string,
	limit uint32,
) ([]DirectionChangeTrendPoint, error) {
	if limit == 0 {
		limit = 50
	}
	rows, err := c.conn.Query(ctx, `
		SELECT
			run_id,
			percentage_change,
			prev_value,
			new_value,
			detail,
			insert_time
		FROM direction_changes
		WHERE block_id = $1 AND month = $2 AND kind = $3
		ORDER BY insert_time ASC
		LIMIT $4
	`, blockID, month, kind, limit)
	if err != nil {
		return nil, fmt.Errorf("query direction_changes trend: %w", err)
	}
	defer rows.Close()

	var out []DirectionChangeTrendPoint
	for rows.Next() {
		var p DirectionChangeTrendPoint
		if err := rows.Scan(
			&p.RunID,
			&p.PercentageChange,
			&p.PrevValue,
			&p.NewValue,
			&p.Detail,
			&p.InsertTime,
		); err != nil {
			return nil, fmt.Errorf("scan direction_change trend row: %w", err)
		}
		out = append(out, p)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate direction_change trend rows: %w", err)
	}
	return out, nil
}

// DirectionChangePattern is the aggregate view of a single
// `(block_id, month, kind)` natural key across recent runs. Used by
// the patterns page to surface "is this a chronic problem or a one-
// off" at a glance for every event in the current run.
type DirectionChangePattern struct {
	BlockID         string
	Month           uint32
	Kind            string
	OccurrenceCount uint64
	MinPct          float64
	MaxPct          float64
	MedianPct       float64
}

// BlockDiagnosticRow is one row of the `block_diagnostic_counts`
// ClickHouse table, the Go-side mirror of the Rust
// `ClickhouseBlockDiagnosticCount` struct. Used by the per-policy
// diagnostics single-run viewer.
type BlockDiagnosticRow struct {
	BlockID         string
	Month           uint32
	Category        string
	Severity        string
	Count           uint32
	SamplePolicyIDs string
	InsertTime      time.Time
}

// FetchBlockDiagnostics reads all block-aggregated diagnostic rows for
// one run, ordered by month, then block_id, then category — the same
// projection-time ordering convention the direction-change fetcher
// uses. Returns an empty slice (not an error) when the run produced
// no diagnostics that fit the persistable categories. Returns the
// underlying ClickHouse error when the query itself fails — callers
// render an "unavailable" state.
func (c *CHClient) FetchBlockDiagnostics(ctx context.Context, runID uuid.UUID) ([]BlockDiagnosticRow, error) {
	rows, err := c.conn.Query(ctx, `
		SELECT
			block_id,
			month,
			category,
			severity,
			count,
			sample_policy_ids,
			insert_time
		FROM block_diagnostic_counts
		WHERE run_id = $1
		ORDER BY month, block_id, category
	`, runID)
	if err != nil {
		return nil, fmt.Errorf("query block_diagnostic_counts: %w", err)
	}
	defer rows.Close()

	var out []BlockDiagnosticRow
	for rows.Next() {
		var r BlockDiagnosticRow
		if err := rows.Scan(
			&r.BlockID,
			&r.Month,
			&r.Category,
			&r.Severity,
			&r.Count,
			&r.SamplePolicyIDs,
			&r.InsertTime,
		); err != nil {
			return nil, fmt.Errorf("scan block_diagnostic_counts row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate block_diagnostic_counts rows: %w", err)
	}
	return out, nil
}

// BlockDiagnosticPattern is the cross-run aggregate view of a single
// `(block_id, month, category)` natural key. Used by the patterns
// page to surface "is this run breaking something new" for diagnostics
// (parallel to the direction-change patterns view).
type BlockDiagnosticPattern struct {
	BlockID         string
	Month           uint32
	Category        string
	OccurrenceCount uint64 // number of distinct runs that hit this key
	SumCount        uint64 // total count summed across those runs
	MaxCount        uint64 // largest single-run count seen
	MedianCount     float64
}

// FetchBlockDiagnosticPatterns returns per-(block_id, month, category)
// aggregates across the last `runLimit` terminal runs. Each row gives
// the count of runs that hit the key plus sum/max/median of the
// per-run diagnostic counts. Same query shape as
// FetchDirectionChangePatterns but on the diagnostics table.
func (c *CHClient) FetchBlockDiagnosticPatterns(
	ctx context.Context,
	runLimit uint32,
) ([]BlockDiagnosticPattern, error) {
	if runLimit == 0 {
		runLimit = 20
	}
	rows, err := c.conn.Query(ctx, `
		SELECT
			block_id,
			month,
			category,
			count(*) AS occurrence_count,
			sum(count) AS sum_count,
			max(count) AS max_count,
			quantile(0.5)(count) AS median_count
		FROM block_diagnostic_counts
		WHERE run_id IN (
			SELECT id FROM projection_runs_metadata
			WHERE status IN ('completed', 'failed')
			ORDER BY coalesce(run_completed_at, run_started_at) DESC
			LIMIT $1
		)
		GROUP BY block_id, month, category
		ORDER BY month, block_id, category
	`, runLimit)
	if err != nil {
		return nil, fmt.Errorf("query block_diagnostic_counts patterns: %w", err)
	}
	defer rows.Close()

	var out []BlockDiagnosticPattern
	for rows.Next() {
		var p BlockDiagnosticPattern
		if err := rows.Scan(
			&p.BlockID,
			&p.Month,
			&p.Category,
			&p.OccurrenceCount,
			&p.SumCount,
			&p.MaxCount,
			&p.MedianCount,
		); err != nil {
			return nil, fmt.Errorf("scan block_diagnostic_counts pattern row: %w", err)
		}
		out = append(out, p)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate block_diagnostic_counts pattern rows: %w", err)
	}
	return out, nil
}

// FetchDirectionChangePatterns returns per-(block_id, month, kind)
// aggregates across the last `runLimit` terminal runs (status =
// 'completed' or 'failed'). Each row gives the count of occurrences
// plus the min/max/median magnitude across those occurrences.
//
// The query is a single ClickHouse round-trip joining
// `direction_changes` against the most-recent N rows of
// `projection_runs_metadata`. The runs subquery filters out in-flight
// runs so a still-running comparison run can't double-count its own
// events. ClickHouse's native `quantile(0.5)(...)` supplies the
// median (approximate t-digest, exact for the small N we care about
// here — typically ≤ 20 runs).
//
// Returns an empty slice (not an error) when the runs metadata is
// empty or no direction changes exist in the window. Callers join
// these aggregates with `FetchDirectionChanges(currentRunID)` to get
// a "this run's events with cross-run context" view.
func (c *CHClient) FetchDirectionChangePatterns(
	ctx context.Context,
	runLimit uint32,
) ([]DirectionChangePattern, error) {
	if runLimit == 0 {
		runLimit = 20
	}
	rows, err := c.conn.Query(ctx, `
		SELECT
			block_id,
			month,
			kind,
			count(*) AS occurrence_count,
			min(percentage_change) AS min_pct,
			max(percentage_change) AS max_pct,
			quantile(0.5)(percentage_change) AS median_pct
		FROM direction_changes
		WHERE run_id IN (
			SELECT id FROM projection_runs_metadata
			WHERE status IN ('completed', 'failed')
			ORDER BY coalesce(run_completed_at, run_started_at) DESC
			LIMIT $1
		)
		GROUP BY block_id, month, kind
		ORDER BY month, block_id, kind
	`, runLimit)
	if err != nil {
		return nil, fmt.Errorf("query direction_changes patterns: %w", err)
	}
	defer rows.Close()

	var out []DirectionChangePattern
	for rows.Next() {
		var p DirectionChangePattern
		if err := rows.Scan(
			&p.BlockID,
			&p.Month,
			&p.Kind,
			&p.OccurrenceCount,
			&p.MinPct,
			&p.MaxPct,
			&p.MedianPct,
		); err != nil {
			return nil, fmt.Errorf("scan direction_changes pattern row: %w", err)
		}
		out = append(out, p)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate direction_changes pattern rows: %w", err)
	}
	return out, nil
}

// FetchDirectionChanges reads all direction-change events for one run,
// ordered by month then block_id then kind so the table view renders in
// projection time order. Returns an empty slice (not an error) when the
// run produced no events. Returns the underlying ClickHouse error when
// the query itself fails — callers render an "unavailable" state.
func (c *CHClient) FetchDirectionChanges(ctx context.Context, runID uuid.UUID) ([]DirectionChangeRow, error) {
	rows, err := c.conn.Query(ctx, `
		SELECT
			block_id,
			month,
			kind,
			detail,
			percentage_change,
			prev_value,
			new_value,
			category,
			extras,
			insert_time
		FROM direction_changes
		WHERE run_id = $1
		ORDER BY month, block_id, kind
	`, runID)
	if err != nil {
		return nil, fmt.Errorf("query direction_changes: %w", err)
	}
	defer rows.Close()

	var out []DirectionChangeRow
	for rows.Next() {
		var r DirectionChangeRow
		if err := rows.Scan(
			&r.BlockID,
			&r.Month,
			&r.Kind,
			&r.Detail,
			&r.PercentageChange,
			&r.PrevValue,
			&r.NewValue,
			&r.Category,
			&r.Extras,
			&r.InsertTime,
		); err != nil {
			return nil, fmt.Errorf("scan direction_change row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate direction_change rows: %w", err)
	}
	return out, nil
}
