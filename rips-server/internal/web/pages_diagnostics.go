package web

import (
	"log/slog"
	"net/http"
	"strconv"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"
	"golang.org/x/sync/errgroup"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

// ── Direction-change history viewer ──────────────────────────────

type runDirectionChangesData struct {
	RunID      string
	Available  bool   // false when ClickHouse is unreachable
	ErrorMsg   string // populated only when a query failed
	Events     []ledger.DirectionChangeRow
	KindCounts map[string]int // for the filter dropdown / summary header
}

// runDirectionChanges renders GET /runs/{id}/direction-changes.
//
// Reads from the `direction_changes` ClickHouse table populated by the
// rips-engine binary at the end of each run. Three states the template
// distinguishes:
//
//  1. ClickHouse unreachable          (`Available = false`)
//  2. Query failed                     (`Available = true`, `ErrorMsg != ""`)
//  3. No events for this run           (`Events` is empty — common for runs
//     without `direction_change_detection.enabled`)
//  4. Events present                   (table renders normally)
func (p *pageHandlers) runDirectionChanges(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	data := runDirectionChangesData{RunID: id}

	if p.chClient == nil {
		// ClickHouse not connected at server startup — render an
		// "unavailable" page rather than 500.
		renderTemplate(w, p.errWriter, r, runDirChangesTmpl, "layout", "run_dir_changes.html", data)
		return
	}

	runUUID, err := uuid.Parse(id)
	if err != nil {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	events, err := p.chClient.FetchDirectionChanges(r.Context(), runUUID)
	if err != nil {
		slog.Error("fetch direction_changes failed", "run_id", id, "error", err)
		data.Available = true
		data.ErrorMsg = err.Error()
	} else {
		data.Available = true
		data.Events = events
		data.KindCounts = make(map[string]int, 8)
		for _, e := range events {
			data.KindCounts[e.Kind]++
		}
	}

	renderTemplate(w, p.errWriter, r, runDirChangesTmpl, "layout", "run_dir_changes.html", data)
}

// runDirectionChangesCompareData drives the cross-run comparison page.
// `Available` and `ErrorMsg` follow the same convention as the single-run
// viewer so the template can branch on the same shape.
type runDirectionChangesCompareData struct {
	BaseRunID  string
	OtherRunID string
	Available  bool
	ErrorMsg   string
	Diff       *ledger.CrossRunDiff
	// AllRuns powers the "compare against another run" picker — used both
	// when the page is loaded without `?other=` (so the user picks one)
	// and on the result page (so they can swap the comparison run).
	AllRuns []runPickerEntry
}

// runPickerEntry is a minimal projection of a run for picker dropdowns.
// Avoids leaking the full RunView shape into compare templates that only
// need id + display name.
type runPickerEntry struct {
	ID   string
	Name string
}

// runDirectionChangesCompare renders GET /runs/{id}/direction-changes/compare?other={id}.
//
// When `other` is missing the page renders a picker that lets the user
// choose a second run. When `other` is set, the page renders the diff:
// only-in-base, only-in-other, in-both-with-shift (sorted by descending
// magnitude shift). Same four-state convention as the single-run viewer
// (CH unavailable / query failed / no events / events present).
func (p *pageHandlers) runDirectionChangesCompare(w http.ResponseWriter, r *http.Request) {
	baseID := chi.URLParam(r, "id")
	otherID := r.URL.Query().Get("other")

	data := runDirectionChangesCompareData{
		BaseRunID:  baseID,
		OtherRunID: otherID,
		AllRuns:    p.collectRunPickerEntries(baseID),
	}

	if p.chClient == nil {
		renderTemplate(w, p.errWriter, r, runDirChangesCompareTmpl, "layout", "run_dir_changes_compare.html", data)
		return
	}

	if otherID == "" {
		// No second run picked yet — render just the picker. `Available`
		// stays false so the template knows to show the picker only,
		// not the diff sections.
		renderTemplate(w, p.errWriter, r, runDirChangesCompareTmpl, "layout", "run_dir_changes_compare.html", data)
		return
	}

	baseUUID, err := uuid.Parse(baseID)
	if err != nil {
		http.Error(w, "Invalid base run id", http.StatusBadRequest)
		return
	}
	otherUUID, err := uuid.Parse(otherID)
	if err != nil {
		http.Error(w, "Invalid other run id", http.StatusBadRequest)
		return
	}

	diff, err := p.chClient.FetchAndCompareDirectionChanges(r.Context(), baseUUID, otherUUID)
	if err != nil {
		slog.Error("compare direction_changes failed", "base", baseID, "other", otherID, "error", err)
		data.Available = true
		data.ErrorMsg = err.Error()
	} else {
		data.Available = true
		data.Diff = diff
	}

	renderTemplate(w, p.errWriter, r, runDirChangesCompareTmpl, "layout", "run_dir_changes_compare.html", data)
}

// runDirectionChangesTrendData drives the trend viewer page that plots
// a single `(block_id, month, kind)` natural key's percentage_change
// across recent runs. Same four-state convention (CH unavailable /
// query failed / no rows / rows present) as the single-run viewer.
type runDirectionChangesTrendData struct {
	BaseRunID string
	BlockID   string
	Month     uint32
	Kind      string
	Available bool
	ErrorMsg  string
	Points    []ledger.DirectionChangeTrendPoint
	// MinPct, MaxPct are the absolute bounds of `PercentageChange` across
	// all returned points, used by the SVG sparkline to scale the y-axis.
	// Zero when `Points` is empty.
	MinPct float64
	MaxPct float64
	// CurrentRunPos is the index in `Points` matching the run the user
	// arrived from, or -1 when the current run isn't in the trend (e.g.
	// arriving from a query for an old run that's been pruned). The
	// template uses this to highlight the active point on the sparkline.
	CurrentRunPos int
	// Plot is the per-point sparkline geometry pre-computed in Go so the
	// template stays declarative (no float arithmetic in template). One
	// entry per Point; populated only when Points is non-empty.
	Plot []sparklinePoint
	// ZeroLineY is the y-coordinate of the y=0 baseline in the
	// sparkline's coordinate space, or -1 when zero is outside the
	// `[MinPct, MaxPct]` range (suppress the dashed line in that case).
	ZeroLineY float64
}

// sparklinePoint carries the SVG (x, y) for a single trend data point
// plus the highlight flag and a few display fields the template needs.
type sparklinePoint struct {
	X         float64
	Y         float64
	IsCurrent bool
	RunID     string
	PctValue  float64 // raw percentage_change for the title attribute
}

// runDirectionChangesTrend renders
// GET /runs/{id}/direction-changes/trend?block=...&month=...&kind=...
//
// Plots how the `percentage_change` for a specific
// `(block_id, month, kind)` natural key has drifted across the last N
// runs. The current run is highlighted on the sparkline so the user
// sees both "is this magnitude an outlier" and "is this metric
// trending or oscillating."
func (p *pageHandlers) runDirectionChangesTrend(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	q := r.URL.Query()
	blockID := q.Get("block")
	monthStr := q.Get("month")
	kind := q.Get("kind")

	month64, err := strconv.ParseUint(monthStr, 10, 32)
	if err != nil || blockID == "" || kind == "" {
		http.Error(w, "trend requires block, month, kind query params", http.StatusBadRequest)
		return
	}
	month := uint32(month64)

	data := runDirectionChangesTrendData{
		BaseRunID:     id,
		BlockID:       blockID,
		Month:         month,
		Kind:          kind,
		CurrentRunPos: -1,
	}

	if p.chClient == nil {
		renderTemplate(w, p.errWriter, r, runDirChangesTrendTmpl, "layout", "run_dir_changes_trend.html", data)
		return
	}

	points, err := p.chClient.FetchDirectionChangeTrend(r.Context(), blockID, month, kind, 50)
	if err != nil {
		slog.Error("fetch direction_change trend failed",
			"block", blockID, "month", month, "kind", kind, "error", err)
		data.Available = true
		data.ErrorMsg = err.Error()
	} else {
		data.Available = true
		data.Points = points
		buildTrendSparkline(&data, id)
	}

	renderTemplate(w, p.errWriter, r, runDirChangesTrendTmpl, "layout", "run_dir_changes_trend.html", data)
}

// runDirectionChangesPatternsData drives the patterns viewer page,
// which shows — for every event in the current run — how many of the
// last N terminal runs also tripped the same `(block_id, month,
// kind)` natural key, plus magnitude min/max/median across those
// occurrences. Same four-state convention (CH unavailable / query
// failed / no rows / rows present) as the rest of the direction-
// change pages.
type runDirectionChangesPatternsData struct {
	RunID         string
	Available     bool
	ErrorMsg      string
	RunLimit      uint32
	Rows          []directionChangePatternRow
	TotalEvents   int
	NewEvents     int // events not seen in any other recent run
	ChronicEvents int // events that appear in ≥ half of recent runs
}

// directionChangePatternRow pairs one event from the current run
// with the cross-run aggregate for its natural key.
type directionChangePatternRow struct {
	BlockID    string
	Month      uint32
	Kind       string
	Category   *string
	ThisRunPct float64
	Detail     string

	OccurrenceCount uint64
	MinPct          float64
	MaxPct          float64
	MedianPct       float64

	// IsChronic: appears in ≥ half of the analyzed runs.
	IsChronic bool
	// IsNew: only seen in this run within the analyzed window.
	IsNew bool
}

// runDirectionChangesPatterns renders
// GET /runs/{id}/direction-changes/patterns.
//
// Two ClickHouse queries: this run's events (`FetchDirectionChanges`)
// + per-natural-key aggregates across recent runs
// (`FetchDirectionChangePatterns`). The handler joins them on
// `(block_id, month, kind)` and renders one row per current-run event
// annotated with its cross-run frequency and magnitude bounds.
func (p *pageHandlers) runDirectionChangesPatterns(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	const runLimit uint32 = 20

	data := runDirectionChangesPatternsData{RunID: id, RunLimit: runLimit}

	if p.chClient == nil {
		renderTemplate(w, p.errWriter, r, runDirChangesPatternsTmpl, "layout", "run_dir_changes_patterns.html", data)
		return
	}

	runUUID, err := uuid.Parse(id)
	if err != nil {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	var (
		events   []ledger.DirectionChangeRow
		patterns []ledger.DirectionChangePattern
	)
	g, gctx := errgroup.WithContext(r.Context())
	g.Go(func() error {
		var fetchErr error
		events, fetchErr = p.chClient.FetchDirectionChanges(gctx, runUUID)
		if fetchErr != nil {
			slog.Error("fetch direction_changes failed", "run_id", id, "error", fetchErr)
		}
		return fetchErr
	})
	g.Go(func() error {
		var fetchErr error
		patterns, fetchErr = p.chClient.FetchDirectionChangePatterns(gctx, runLimit)
		if fetchErr != nil {
			slog.Error("fetch direction_changes patterns failed", "run_id", id, "error", fetchErr)
		}
		return fetchErr
	})
	if err := g.Wait(); err != nil {
		data.Available = true
		data.ErrorMsg = err.Error()
		renderTemplate(w, p.errWriter, r, runDirChangesPatternsTmpl, "layout", "run_dir_changes_patterns.html", data)
		return
	}

	data.Available = true
	data.Rows = joinDirectionChangePatterns(events, patterns, runLimit)
	data.TotalEvents = len(data.Rows)
	for _, row := range data.Rows {
		if row.IsNew {
			data.NewEvents++
		}
		if row.IsChronic {
			data.ChronicEvents++
		}
	}

	renderTemplate(w, p.errWriter, r, runDirChangesPatternsTmpl, "layout", "run_dir_changes_patterns.html", data)
}

// patternKey is the natural-key tuple used to index pattern
// aggregates by `(block_id, month, kind)`.
type patternKey struct {
	blockID string
	month   uint32
	kind    string
}

// joinDirectionChangePatterns merges this run's events with the
// per-natural-key aggregates fetched across recent runs. One output
// row per current-run event, in projection-time order (matches
// `FetchDirectionChanges`'s ORDER BY: month, block_id, kind).
//
// `IsNew` (occurrence_count == 1) and `IsChronic` (occurrence_count
// ≥ ceil(runLimit / 2)) are computed here so the template can
// highlight without doing arithmetic.
func joinDirectionChangePatterns(
	events []ledger.DirectionChangeRow,
	patterns []ledger.DirectionChangePattern,
	runLimit uint32,
) []directionChangePatternRow {
	idx := make(map[patternKey]ledger.DirectionChangePattern, len(patterns))
	for _, p := range patterns {
		idx[patternKey{blockID: p.BlockID, month: p.Month, kind: p.Kind}] = p
	}

	chronicThreshold := (runLimit + 1) / 2 // ceil(runLimit / 2)

	out := make([]directionChangePatternRow, 0, len(events))
	for _, e := range events {
		row := directionChangePatternRow{
			BlockID:    e.BlockID,
			Month:      e.Month,
			Kind:       e.Kind,
			Category:   e.Category,
			ThisRunPct: e.PercentageChange,
			Detail:     e.Detail,
		}
		if pat, ok := idx[patternKey{blockID: e.BlockID, month: e.Month, kind: e.Kind}]; ok {
			row.OccurrenceCount = pat.OccurrenceCount
			row.MinPct = pat.MinPct
			row.MaxPct = pat.MaxPct
			row.MedianPct = pat.MedianPct
			if pat.OccurrenceCount == 1 {
				row.IsNew = true
			}
			if pat.OccurrenceCount >= uint64(chronicThreshold) {
				row.IsChronic = true
			}
		} else {
			// Defensive: aggregate didn't include this key (current
			// run outside the recent window, or empty result). Treat
			// as new.
			row.OccurrenceCount = 1
			row.MinPct = e.PercentageChange
			row.MaxPct = e.PercentageChange
			row.MedianPct = e.PercentageChange
			row.IsNew = true
		}
		out = append(out, row)
	}
	return out
}

// ============================================================================
// Per-policy diagnostics (block-aggregated)
// ============================================================================
//
// Sibling of the direction-change pages but on the diagnostics surface.
// Reads from the `block_diagnostic_counts` ClickHouse table written by
// the engine at run completion (one row per `(run_id, block_id, month,
// category)`). The single-run viewer lists every aggregated row for
// the run; the patterns viewer rolls up across the last N terminal
// runs to surface chronic vs new diagnostic hot-spots.

// runDiagnosticsData drives the single-run diagnostics viewer.
type runDiagnosticsData struct {
	RunID          string
	Available      bool
	ErrorMsg       string
	Rows           []ledger.BlockDiagnosticRow
	CategoryCounts map[string]uint64 // total Count summed by category
	SeverityCounts map[string]int    // row-count by severity badge
	// ThresholdBreaches lists the per-category rate-threshold
	// breaches recorded on this run's manifest. Empty when the run
	// had no `error_thresholds` config or no thresholds were
	// exceeded; the template renders a red banner when non-empty.
	ThresholdBreaches []catalog.ThresholdBreach
}

// runDiagnostics renders GET /runs/{id}/diagnostics.
//
// Reads from `block_diagnostic_counts` for the given run and renders a
// table grouped by month / block / category. Same four-state convention
// (CH unavailable / query failed / no rows / rows present) as the
// direction-change viewer.
func (p *pageHandlers) runDiagnostics(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	data := runDiagnosticsData{RunID: id}

	// Pull threshold breaches from the catalog's run snapshot — this
	// is independent of ClickHouse availability so the banner shows
	// even when CH is down (the breaches live in the run manifest on
	// disk, populated at run completion by the engine).
	if p.catalogRefreshedAt.Load() == 0 {
		p.refreshCatalog(r.Context())
	}
	if cat := p.currentCatalog(); cat != nil {
		for i := range cat.Runs {
			if cat.Runs[i].RunID == id {
				data.ThresholdBreaches = cat.Runs[i].ThresholdBreaches
				break
			}
		}
	}

	if p.chClient == nil {
		renderTemplate(w, p.errWriter, r, runDiagnosticsTmpl, "layout", "run_diagnostics.html", data)
		return
	}

	runUUID, err := uuid.Parse(id)
	if err != nil {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	rows, err := p.chClient.FetchBlockDiagnostics(r.Context(), runUUID)
	if err != nil {
		slog.Error("fetch block_diagnostic_counts failed", "run_id", id, "error", err)
		data.Available = true
		data.ErrorMsg = err.Error()
	} else {
		data.Available = true
		data.Rows = rows
		data.CategoryCounts = make(map[string]uint64, 8)
		data.SeverityCounts = make(map[string]int, 4)
		for _, row := range rows {
			data.CategoryCounts[row.Category] += uint64(row.Count)
			data.SeverityCounts[row.Severity]++
		}
	}

	renderTemplate(w, p.errWriter, r, runDiagnosticsTmpl, "layout", "run_diagnostics.html", data)
}

// runDiagnosticsPatternsData drives the diagnostics patterns viewer.
// Same shape as runDirectionChangesPatternsData but for the
// `(block_id, month, category)` natural key on the diagnostics side.
type runDiagnosticsPatternsData struct {
	RunID         string
	Available     bool
	ErrorMsg      string
	RunLimit      uint32
	Rows          []diagnosticsPatternRow
	TotalEvents   int
	NewEvents     int
	ChronicEvents int
}

// diagnosticsPatternRow is one row joining this run's events to the
// cross-run aggregate.
type diagnosticsPatternRow struct {
	BlockID         string
	Month           uint32
	Category        string
	Severity        string
	ThisRunCount    uint32
	SamplePolicyIDs string

	OccurrenceCount uint64
	SumCount        uint64
	MaxCount        uint64
	MedianCount     float64

	IsChronic bool
	IsNew     bool
}

// runDiagnosticsPatterns renders
// GET /runs/{id}/diagnostics/patterns.
func (p *pageHandlers) runDiagnosticsPatterns(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	const runLimit uint32 = 20

	data := runDiagnosticsPatternsData{RunID: id, RunLimit: runLimit}

	if p.chClient == nil {
		renderTemplate(w, p.errWriter, r, runDiagnosticsPatternsTmpl, "layout", "run_diagnostics_patterns.html", data)
		return
	}

	runUUID, err := uuid.Parse(id)
	if err != nil {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	var (
		events   []ledger.BlockDiagnosticRow
		patterns []ledger.BlockDiagnosticPattern
	)
	g, gctx := errgroup.WithContext(r.Context())
	g.Go(func() error {
		var fetchErr error
		events, fetchErr = p.chClient.FetchBlockDiagnostics(gctx, runUUID)
		if fetchErr != nil {
			slog.Error("fetch block_diagnostic_counts failed", "run_id", id, "error", fetchErr)
		}
		return fetchErr
	})
	g.Go(func() error {
		var fetchErr error
		patterns, fetchErr = p.chClient.FetchBlockDiagnosticPatterns(gctx, runLimit)
		if fetchErr != nil {
			slog.Error("fetch block_diagnostic_counts patterns failed", "run_id", id, "error", fetchErr)
		}
		return fetchErr
	})
	if err := g.Wait(); err != nil {
		data.Available = true
		data.ErrorMsg = err.Error()
		renderTemplate(w, p.errWriter, r, runDiagnosticsPatternsTmpl, "layout", "run_diagnostics_patterns.html", data)
		return
	}

	data.Available = true
	data.Rows = joinDiagnosticPatterns(events, patterns, runLimit)
	data.TotalEvents = len(data.Rows)
	for _, row := range data.Rows {
		if row.IsNew {
			data.NewEvents++
		}
		if row.IsChronic {
			data.ChronicEvents++
		}
	}

	renderTemplate(w, p.errWriter, r, runDiagnosticsPatternsTmpl, "layout", "run_diagnostics_patterns.html", data)
}

// diagnosticsPatternKey is the natural-key tuple for diagnostic
// pattern aggregation. Mirrors the direction-change patternKey but
// keyed on `category` instead of `kind`.
type diagnosticsPatternKey struct {
	blockID  string
	month    uint32
	category string
}

// joinDiagnosticPatterns merges this run's diagnostic rows with the
// per-natural-key aggregates fetched across recent runs. Same
// new/chronic semantics as joinDirectionChangePatterns: IsNew when
// this run is the only run carrying the key in the recent window;
// IsChronic when the key appears in ≥ ceil(runLimit / 2) runs.
func joinDiagnosticPatterns(
	events []ledger.BlockDiagnosticRow,
	patterns []ledger.BlockDiagnosticPattern,
	runLimit uint32,
) []diagnosticsPatternRow {
	idx := make(map[diagnosticsPatternKey]ledger.BlockDiagnosticPattern, len(patterns))
	for _, p := range patterns {
		idx[diagnosticsPatternKey{blockID: p.BlockID, month: p.Month, category: p.Category}] = p
	}

	chronicThreshold := (runLimit + 1) / 2

	out := make([]diagnosticsPatternRow, 0, len(events))
	for _, e := range events {
		row := diagnosticsPatternRow{
			BlockID:         e.BlockID,
			Month:           e.Month,
			Category:        e.Category,
			Severity:        e.Severity,
			ThisRunCount:    e.Count,
			SamplePolicyIDs: e.SamplePolicyIDs,
		}
		if pat, ok := idx[diagnosticsPatternKey{blockID: e.BlockID, month: e.Month, category: e.Category}]; ok {
			row.OccurrenceCount = pat.OccurrenceCount
			row.SumCount = pat.SumCount
			row.MaxCount = pat.MaxCount
			row.MedianCount = pat.MedianCount
			if pat.OccurrenceCount == 1 {
				row.IsNew = true
			}
			if pat.OccurrenceCount >= uint64(chronicThreshold) {
				row.IsChronic = true
			}
		} else {
			row.OccurrenceCount = 1
			row.SumCount = uint64(e.Count)
			row.MaxCount = uint64(e.Count)
			row.MedianCount = float64(e.Count)
			row.IsNew = true
		}
		out = append(out, row)
	}
	return out
}

// buildTrendSparkline populates `data.MinPct`, `data.MaxPct`,
// `data.CurrentRunPos`, `data.Plot`, and `data.ZeroLineY` from the
// already-loaded `data.Points`. Coordinate space:
//
//	plot region: [marginX, marginX + plotWidth] × [marginY, marginY + plotHeight]
//	x-axis: oldest run on the left, newest on the right
//	y-axis: MaxPct at top (small Y), MinPct at bottom (large Y)
//
// A 10 % padding is added above MaxPct and below MinPct so the sparkline
// doesn't kiss the edges. When all points are equal (degenerate range)
// the y-axis is centered.
func buildTrendSparkline(data *runDirectionChangesTrendData, currentRunID string) {
	const (
		marginX    = 10.0
		marginY    = 10.0
		plotWidth  = 700.0
		plotHeight = 100.0
	)
	if len(data.Points) == 0 {
		data.CurrentRunPos = -1
		data.ZeroLineY = -1
		return
	}

	// Compute bounds + locate current run.
	data.MinPct = data.Points[0].PercentageChange
	data.MaxPct = data.Points[0].PercentageChange
	data.CurrentRunPos = -1
	for i, pt := range data.Points {
		if pt.PercentageChange < data.MinPct {
			data.MinPct = pt.PercentageChange
		}
		if pt.PercentageChange > data.MaxPct {
			data.MaxPct = pt.PercentageChange
		}
		if pt.RunID.String() == currentRunID {
			data.CurrentRunPos = i
		}
	}

	// 10 % padding so the points don't touch the bounding box; when
	// the range is exactly zero (all points identical), pad ±0.5 so
	// the sparkline shows a single horizontal line at the center.
	rng := data.MaxPct - data.MinPct
	if rng == 0 {
		data.MinPct -= 0.5
		data.MaxPct += 0.5
	} else {
		pad := rng * 0.10
		data.MinPct -= pad
		data.MaxPct += pad
	}
	rng = data.MaxPct - data.MinPct

	// Project each percentage to a Y in the plot region.
	pctToY := func(pct float64) float64 {
		// Top of plot is MaxPct (small Y), bottom is MinPct.
		return marginY + ((data.MaxPct - pct) / rng * plotHeight)
	}

	count := len(data.Points)
	data.Plot = make([]sparklinePoint, count)
	for i, pt := range data.Points {
		var x float64
		if count == 1 {
			x = marginX + plotWidth/2
		} else {
			x = marginX + (float64(i) / float64(count-1) * plotWidth)
		}
		data.Plot[i] = sparklinePoint{
			X:         x,
			Y:         pctToY(pt.PercentageChange),
			IsCurrent: i == data.CurrentRunPos,
			RunID:     pt.RunID.String(),
			PctValue:  pt.PercentageChange,
		}
	}

	// Zero baseline: only render when zero is in [MinPct, MaxPct].
	if data.MinPct <= 0 && data.MaxPct >= 0 {
		data.ZeroLineY = pctToY(0)
	} else {
		data.ZeroLineY = -1
	}
}

// collectRunPickerEntries builds the dropdown options for the compare
// picker. Pulls from the cached catalog, skips the base run itself so
// the picker can't compare a run to itself.
func (p *pageHandlers) collectRunPickerEntries(excludeID string) []runPickerEntry {
	cat := p.currentCatalog()
	if cat == nil {
		return nil
	}
	out := make([]runPickerEntry, 0, len(cat.Runs))
	for _, run := range cat.Runs {
		if run.RunID == excludeID {
			continue
		}
		name := run.RunName
		if name == "" {
			// Use a short prefix of the UUID so the dropdown isn't a wall
			// of identical-looking IDs. The full ID is still in the value.
			if len(run.RunID) >= 8 {
				name = run.RunID[:8]
			} else {
				name = run.RunID
			}
		}
		out = append(out, runPickerEntry{ID: run.RunID, Name: name})
	}
	return out
}
