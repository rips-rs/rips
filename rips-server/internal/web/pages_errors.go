package web

// pages_errors.go — handlers for GET /errors/runs and GET /errors/system.
//
// Both pages query ClickHouse for recent error rows and render them in a plain
// HTML table. When ClickHouse is unreachable or the query fails, the page renders
// with an unavailability banner and HTTP 200 (REQ-040, REQ-042). This is
// consistent with the direction-change and diagnostics viewers — observability
// pages degrade gracefully rather than returning 5xx.

import (
	"context"
	"log/slog"
	"net/http"
	"strconv"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

// errorFetcher is the test seam for the run_errors / system_errors read paths.
// *ledger.CHClient satisfies this interface in production. Tests inject a stub
// so the handlers can be exercised without a live ClickHouse connection.
type errorFetcher interface {
	FetchRunErrors(ctx context.Context, f ledger.RunErrorFilter) ([]ledger.RunErrorRow, error)
	FetchSystemErrors(ctx context.Context, f ledger.SystemErrorFilter) ([]ledger.SystemErrorRow, error)
}

// parseTimeParam parses an ISO 8601 / RFC 3339 time string from a query
// parameter. Returns nil on empty string or any parse failure — bad params
// are treated as absent, not as errors (REQ-038).
func parseTimeParam(s string) *time.Time {
	if s == "" {
		return nil
	}
	// Try RFC 3339 first (most common from URL params), then date-only.
	for _, layout := range []string{time.RFC3339, "2006-01-02"} {
		if t, err := time.Parse(layout, s); err == nil {
			u := t.UTC()
			return &u
		}
	}
	return nil
}

// parseIntParam parses a string to an int, applying [1, maxVal] bounds.
// Returns defaultVal on empty or invalid input. Clamping is inclusive so
// callers can use it for limit parameters that must stay within [1, 1000].
func parseIntParam(s string, defaultVal, maxVal int) int {
	if s == "" {
		return defaultVal
	}
	v, err := strconv.Atoi(s)
	if err != nil || v <= 0 {
		return defaultVal
	}
	if v > maxVal {
		return maxVal
	}
	return v
}

// errorsRunsPageData is the template data for errors_runs.html.
type errorsRunsPageData struct {
	Rows        []ledger.RunErrorRow
	Filter      ledger.RunErrorFilter
	Unavailable bool
}

// errorsSystemPageData is the template data for errors_system.html.
type errorsSystemPageData struct {
	Rows        []ledger.SystemErrorRow
	Filter      ledger.SystemErrorFilter
	Unavailable bool
}

// errorsRunsPage serves GET /errors/runs.
//
// Parses filter parameters from the query string, fetches matching rows from
// run_errors via ClickHouse, and renders errors_runs.html. On CH unavailability
// or query failure, renders the page with an unavailability banner and HTTP 200
// — never HTTP 500 (REQ-040).
func (p *pageHandlers) errorsRunsPage(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()

	runID := uuid.Nil
	if s := q.Get("run_id"); s != "" {
		if parsed, err := uuid.Parse(s); err == nil {
			runID = parsed
		}
		// Invalid UUID is silently treated as absent per REQ-038.
	}

	filter := ledger.RunErrorFilter{
		RunID:    runID,
		Source:   q.Get("source"),
		Severity: q.Get("severity"),
		Since:    parseTimeParam(q.Get("since")),
		Until:    parseTimeParam(q.Get("until")),
		Limit:    parseIntParam(q.Get("limit"), 100, 1000),
	}

	var rows []ledger.RunErrorRow
	unavailable := false

	if p.chFetcher != nil {
		var err error
		rows, err = p.chFetcher.FetchRunErrors(r.Context(), filter)
		if err != nil {
			slog.Warn("run_errors fetch failed", "error", err)
			unavailable = true
		}
	} else {
		unavailable = true
	}

	data := errorsRunsPageData{
		Rows:        rows,
		Filter:      filter,
		Unavailable: unavailable,
	}

	renderTemplate(w, p.errWriter, r, errorsRunsTmpl, "layout", "errors_runs.html", data)
}

// errorsSystemPage serves GET /errors/system.
//
// Symmetric with errorsRunsPage, reading from system_errors via
// SystemErrorFilter and rendering errors_system.html. CH unavailability
// renders an empty page with banner at HTTP 200 (REQ-042).
func (p *pageHandlers) errorsSystemPage(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()

	filter := ledger.SystemErrorFilter{
		Source:    q.Get("source"),
		Severity:  q.Get("severity"),
		Component: q.Get("component"),
		Since:     parseTimeParam(q.Get("since")),
		Until:     parseTimeParam(q.Get("until")),
		Limit:     parseIntParam(q.Get("limit"), 100, 1000),
	}

	var rows []ledger.SystemErrorRow
	unavailable := false

	if p.chFetcher != nil {
		var err error
		rows, err = p.chFetcher.FetchSystemErrors(r.Context(), filter)
		if err != nil {
			slog.Warn("system_errors fetch failed", "error", err)
			unavailable = true
		}
	} else {
		unavailable = true
	}

	data := errorsSystemPageData{
		Rows:        rows,
		Filter:      filter,
		Unavailable: unavailable,
	}

	renderTemplate(w, p.errWriter, r, errorsSystemTmpl, "layout", "errors_system.html", data)
}
