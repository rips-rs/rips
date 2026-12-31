package web

import (
	"encoding/json"
	"fmt"
	"html/template"
	"log/slog"
	"math"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// ── Run pages ───────────────────────────────────────────────────

// runsData carries the card-grid archive view payload. Everything the
// template renders is already filtered, sorted, and shaped — the page
// is self-contained HTML with no client-side filtering, so bookmarks
// with ?period=…&sort=… produce the exact view the URL describes.
type runsData struct {
	Runs           []archiveRunCard
	Periods        []archivePeriodChip
	SelectedPeriod string
	Sort           string
	TotalCount     int
	ShownCount     int
}

// archiveRunCard is one card's worth of rendered metadata, derived
// from catalog.Run. The template stays dumb and only iterates — all
// the filing-period math, basis extraction, hash truncation, etc. is
// done once in the handler.
type archiveRunCard struct {
	RunID           string
	RunName         string
	ProjectionDate  string
	CreatedAt       string
	Status          string
	TotalPolicies   int
	BlocksProcessed int
	ElapsedMs       int64
	HasMonthly      bool
	HasAudit        bool
	HasTrace        bool
	FilingPeriod    string   // derived: "2026 Q1"
	FilingPeriodID  string   // stable slug: "2026Q1" (URL friendly)
	Bases           []string // derived from LineageFingerprints + basis-indexed hash maps
	Recipe          string   // first assumption group name
	HashShort       string   // first 8 hex chars of any fingerprint
	OutputsCount    int      // len(LineageFingerprints)
	OrphanManifest  bool     // true when no jobs.run_id matches this manifest's run_id
	JobID           string   // jobs.id corresponding to manifest's run_id; empty when orphan
}

// archivePeriodChip is one entry in the top filter strip. Count is
// the number of runs in that quarter, shown beside the label so an
// operator can tell at a glance which periods actually have data.
type archivePeriodChip struct {
	ID    string // e.g. "2026Q1"
	Label string // e.g. "2026 · Q1"
	Count int
}

// runsList renders GET /runs.
//
// Refreshes the cached catalog on every visit so newly completed runs
// appear without a server restart. The dashboard reads from the jobs
// database directly (live), but /runs reads from a catalog that's built
// by scanning run manifests on disk via `rips-engine inspect`, so it
// needs an explicit refresh hook. Inspect is fast (~30 ms on the sample
// dataset) so this is inexpensive.
func (p *pageHandlers) runsList(w http.ResponseWriter, r *http.Request) {
	p.refreshCatalog(r.Context())
	cat := p.currentCatalog()
	if cat == nil {
		http.Error(w, "Data catalog not available", http.StatusServiceUnavailable)
		return
	}

	period := r.URL.Query().Get("period")
	if period == "" {
		period = "all"
	}
	sortKey := r.URL.Query().Get("sort")
	switch sortKey {
	case "recent", "duration", "scenarios":
		// supported
	default:
		sortKey = "recent"
	}

	all := make([]archiveRunCard, 0, len(cat.Runs))
	periodCounts := map[string]int{}
	periodLabel := map[string]string{}
	for i := range cat.Runs {
		card := shapeArchiveRunCard(&cat.Runs[i])
		all = append(all, card)
		if card.FilingPeriodID != "" {
			periodCounts[card.FilingPeriodID]++
			periodLabel[card.FilingPeriodID] = card.FilingPeriod
		}
	}

	// The card's RunID is the engine-generated run_id from the on-disk manifest.
	// To make the "Open" button navigate to the correct job detail page we look
	// up jobs.id by jobs.run_id. Cards whose run_id has no matching jobs row
	// are marked orphan: Trail/Verify/Audit/Trace still work (they're disk-
	// driven and read the manifest directly), but the template suppresses the
	// Open button and the title link. Non-UUID RunIDs are treated as orphans
	// (defensive — manifests always carry a UUID, so a non-parseable value
	// indicates a bad/manual write).
	runIDs := make([]uuid.UUID, 0, len(all))
	runIdx := make(map[uuid.UUID]int, len(all))
	for i := range all {
		rid, err := uuid.Parse(all[i].RunID)
		if err != nil {
			all[i].OrphanManifest = true
			continue
		}
		runIDs = append(runIDs, rid)
		runIdx[rid] = i
	}
	if len(runIDs) > 0 && p.store != nil {
		jobByRun, err := p.store.JobIDsByRunID(r.Context(), runIDs)
		if err != nil {
			slog.Warn("orphan-manifest check failed; rendering all cards as if jobs exist", "error", err)
			for rid, i := range runIdx {
				all[i].JobID = rid.String() // best-effort fallback to run_id
			}
		} else {
			for rid, i := range runIdx {
				if jid, ok := jobByRun[rid]; ok {
					all[i].JobID = jid.String()
				} else {
					all[i].OrphanManifest = true
				}
			}
		}
	} else {
		for _, i := range runIdx {
			all[i].OrphanManifest = true
		}
	}

	// Build the chip list: "all" first, then periods sorted newest-first.
	chips := make([]archivePeriodChip, 0, len(periodCounts)+1)
	chips = append(chips, archivePeriodChip{ID: "all", Label: "ALL", Count: len(all)})
	ids := make([]string, 0, len(periodCounts))
	for id := range periodCounts {
		ids = append(ids, id)
	}
	// Period IDs like "2026Q1" sort lexically in calendar order, so
	// reverse-sort gives newest first without needing date math.
	sort.Sort(sort.Reverse(sort.StringSlice(ids)))
	for _, id := range ids {
		chips = append(chips, archivePeriodChip{ID: id, Label: periodLabel[id], Count: periodCounts[id]})
	}

	// Apply the period filter.
	filtered := all
	if period != "all" {
		filtered = filtered[:0]
		for _, r := range all {
			if r.FilingPeriodID == period {
				filtered = append(filtered, r)
			}
		}
	}

	// Apply sort. Stable so same-key rows keep catalog order.
	switch sortKey {
	case "duration":
		sort.SliceStable(filtered, func(i, j int) bool { return filtered[i].ElapsedMs > filtered[j].ElapsedMs })
	case "scenarios":
		// No scenario count on catalog.Run — use blocks×policies as a
		// workload proxy until scenario metadata is persisted.
		work := func(c archiveRunCard) int64 {
			return int64(c.BlocksProcessed) * int64(c.TotalPolicies+1)
		}
		sort.SliceStable(filtered, func(i, j int) bool { return work(filtered[i]) > work(filtered[j]) })
	default: // "recent"
		sort.SliceStable(filtered, func(i, j int) bool {
			return filtered[i].CreatedAt > filtered[j].CreatedAt
		})
	}

	data := runsData{
		Runs:           filtered,
		Periods:        chips,
		SelectedPeriod: period,
		Sort:           sortKey,
		TotalCount:     len(all),
		ShownCount:     len(filtered),
	}
	renderTemplate(w, p.errWriter, r, runsTmpl, "layout", "runs.html", data)
}

// shapeArchiveRunCard maps one catalog.Run into the card-shape the
// template renders. Pure helper — no I/O. Tolerates empty/malformed
// fields (missing projection date, empty hash maps) by leaving the
// derived field blank rather than erroring.
func shapeArchiveRunCard(r *catalog.Run) archiveRunCard {
	card := archiveRunCard{
		RunID:           r.RunID,
		RunName:         r.RunName,
		ProjectionDate:  r.ProjectionStartDate,
		CreatedAt:       r.CreatedAt,
		Status:          r.Status,
		TotalPolicies:   r.TotalPolicies,
		BlocksProcessed: r.BlocksProcessed,
		ElapsedMs:       r.ElapsedMs,
		HasMonthly:      r.HasMonthlyData,
		HasAudit:        r.HasAuditData || r.HasTraceData,
		HasTrace:        r.HasTraceData,
		OutputsCount:    len(r.LineageFingerprints),
	}
	card.FilingPeriodID, card.FilingPeriod = filingPeriodFromDate(r.ProjectionStartDate)
	card.Bases = basesFromLineage(r.LineageFingerprints)
	// Use the first assumption group as the recipe label. Multi-product
	// runs can touch several groups; the card is a summary, so one is
	// enough for the glanceable view — the detail page shows them all.
	for group := range r.AssumptionHashes {
		if card.Recipe == "" || group < card.Recipe {
			card.Recipe = group
		}
	}
	card.HashShort = firstHashShort(r)
	return card
}

// filingPeriodFromDate parses a YYYY-MM-DD projection date and returns
// a period slug ("2026Q1") + display label ("2026 · Q1"). Both are
// empty strings if the date is missing or unparseable — the caller
// shouldn't let a bad date take the page down.
func filingPeriodFromDate(s string) (id, label string) {
	if len(s) < 7 {
		return "", ""
	}
	t, err := time.Parse("2006-01-02", s)
	if err != nil {
		// Fall back to year-month prefix if only YYYY-MM is present.
		if len(s) >= 7 {
			t2, err2 := time.Parse("2006-01", s[:7])
			if err2 != nil {
				return "", ""
			}
			t = t2
		} else {
			return "", ""
		}
	}
	q := (int(t.Month())-1)/3 + 1
	id = fmt.Sprintf("%04dQ%d", t.Year(), q)
	label = fmt.Sprintf("%d · Q%d", t.Year(), q)
	return
}

// basesFromLineage pulls the distinct basis labels out of the lineage
// map. Keys look like "{group}:{basis}" (catalog convention) — we
// split on the rightmost colon and dedupe. Common bases (STAT, GAAP,
// TAX) return in canonical order; anything else trails alphabetically
// so the chip row stays stable across renders.
func basesFromLineage(m map[string]string) []string {
	if len(m) == 0 {
		return nil
	}
	seen := map[string]struct{}{}
	for key := range m {
		i := strings.LastIndex(key, ":")
		var b string
		if i >= 0 && i+1 < len(key) {
			b = strings.ToUpper(strings.TrimSpace(key[i+1:]))
		} else {
			b = strings.ToUpper(strings.TrimSpace(key))
		}
		if b == "" {
			continue
		}
		seen[b] = struct{}{}
	}
	canonical := []string{"STAT", "GAAP", "TAX", "ECON", "IFRS17"}
	out := make([]string, 0, len(seen))
	for _, b := range canonical {
		if _, ok := seen[b]; ok {
			out = append(out, b)
			delete(seen, b)
		}
	}
	extras := make([]string, 0, len(seen))
	for b := range seen {
		extras = append(extras, b)
	}
	sort.Strings(extras)
	out = append(out, extras...)
	return out
}

// firstHashShort returns an 8-char prefix of any fingerprint the run
// carries, preferring lineage fingerprints (the most stable identity)
// over product/assumption/rate-table hashes. Returns empty when none
// are present so the template can hide the footer hash chip.
func firstHashShort(r *catalog.Run) string {
	pick := func(m map[string]string) string {
		// Walk in sorted-key order so the displayed hash is stable
		// across renders even though Go maps randomize iteration.
		keys := make([]string, 0, len(m))
		for k := range m {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			if v := m[k]; len(v) >= 8 {
				return v[:8]
			}
		}
		return ""
	}
	if h := pick(r.LineageFingerprints); h != "" {
		return h
	}
	if h := pick(r.ProductHashes); h != "" {
		return h
	}
	if h := pick(r.AssumptionHashes); h != "" {
		return h
	}
	return pick(r.RateTableHashes)
}

type runDetailData struct {
	Run *catalog.Run
	// ScenarioReserves are the computed CALM / SBA "unfolding" series for this
	// run (one group per block × configured name), read from
	// block_scenario_reserve. Empty when none were configured or ClickHouse is
	// unavailable. Candidate values — not necessarily the binding reserve.
	ScenarioReserves []scenarioReserveSeries
	// BlockReserves is the per-basis block reserve series with its provenance
	// (spec/reserve-carry-path FR-4): how many months were struck by a
	// firing, carried from a firing's path, or held flat, and the true-up at
	// each firing after the first as a share of the reserve. Read from
	// block_reserve_monthly; empty when the run wrote none or ClickHouse is
	// unavailable.
	BlockReserves []blockReserveSummary
	// ClickHouseWarnings lists any ClickHouse section queries that failed
	// while rendering the page so degraded sections are surfaced instead of
	// looking silently empty.
	ClickHouseWarnings []string
}

// scenarioReserveSeries groups one block's scenario-based reserve rows (one per
// valuation month) for the run-detail "unfolding" table.
type scenarioReserveSeries struct {
	BlockID         string
	Name            string
	ConsumptionMode string
	AnyTruncated    bool
	Rows            []catalog.ScenarioReserveRow
}

// blockReserveSummary is one basis's provenance summary for the run page.
type blockReserveSummary struct {
	Basis         string
	Months        int
	FiredMonths   int
	CarriedMonths int
	HeldMonths    int
	// StruckMonths counts months whose value was computed outside the carry
	// (no movement split) — a MaxOf child, a block stochastic reserve, a
	// fixed schedule, a block adjustment, a dispatch.
	StruckMonths int
	// Latest is the reserve at the last month present.
	Latest float64
	// Firings lists every firing month after the first — the months where a
	// path was trued up — with the true-up as a share of the reserve. Empty
	// when nothing was carried (every month fired), so a monthly schedule
	// does not list every month.
	Firings []blockReserveFiring
	// LargestTrueUpPct is the largest |true-up| / reserve over Firings, and
	// LargestTrueUpMonth the month it occurred; zero when there are none.
	LargestTrueUpPct   float64
	LargestTrueUpMonth uint32
	// ModelTier summarises the reserve model tier across months for this basis:
	// "full_engine", "simplified_kernel", or "mixed" (A5).
	ModelTier string
}

type blockReserveFiring struct {
	Month     uint32
	Reserve   float64
	TrueUp    float64
	TrueUpPct float64
}

// summariseBlockReserves folds the (basis, month)-ordered rows into one
// summary per basis. A basis that fired every month has no carried months
// and lists no firings.
func summariseBlockReserves(rows []catalog.BlockReserveMonthRow) []blockReserveSummary {
	var out []blockReserveSummary
	var cur *blockReserveSummary
	for _, r := range rows {
		if cur == nil || cur.Basis != r.BasisName {
			out = append(out, blockReserveSummary{Basis: r.BasisName})
			cur = &out[len(out)-1]
		}
		cur.Months++
		cur.Latest = r.Reserve
		if r.ModelTier != "" {
			if cur.ModelTier == "" {
				cur.ModelTier = r.ModelTier
			} else if cur.ModelTier != r.ModelTier {
				cur.ModelTier = "mixed"
			}
		}
		switch {
		case r.Fired:
			cur.FiredMonths++
		case r.Carried:
			cur.CarriedMonths++
		case r.Held:
			cur.HeldMonths++
		case r.Struck:
			cur.StruckMonths++
		}
		if r.Fired && r.Month > 0 {
			f := blockReserveFiring{Month: r.Month, Reserve: r.Reserve, TrueUp: r.TrueUp}
			if r.Reserve != 0 {
				f.TrueUpPct = 100 * r.TrueUp / r.Reserve
			}
			cur.Firings = append(cur.Firings, f)
		}
	}
	for i := range out {
		b := &out[i]
		if b.CarriedMonths == 0 && b.HeldMonths == 0 {
			b.Firings = nil
			continue
		}
		for _, f := range b.Firings {
			if abs := math.Abs(f.TrueUpPct); abs > math.Abs(b.LargestTrueUpPct) {
				b.LargestTrueUpPct = f.TrueUpPct
				b.LargestTrueUpMonth = f.Month
			}
		}
	}
	return out
}

// groupScenarioReserves folds the flat (already block/name/month-ordered) rows
// into per-(block, name) series for templating.
func groupScenarioReserves(rows []catalog.ScenarioReserveRow) []scenarioReserveSeries {
	var out []scenarioReserveSeries
	for _, r := range rows {
		n := len(out)
		if n == 0 || out[n-1].BlockID != r.BlockID || out[n-1].Name != r.Name {
			out = append(out, scenarioReserveSeries{
				BlockID:         r.BlockID,
				Name:            r.Name,
				ConsumptionMode: r.ConsumptionMode,
			})
			n = len(out)
		}
		if r.Truncated {
			out[n-1].AnyTruncated = true
		}
		out[n-1].Rows = append(out[n-1].Rows, r)
	}
	return out
}

// runDetail renders GET /runs/{id}.
func (p *pageHandlers) runDetail(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	found := p.findRunCtx(r.Context(), id)
	if found == nil {
		http.Error(w, "Run not found", http.StatusNotFound)
		return
	}
	// Copy by value before mutating HasTraceData so concurrent readers of the
	// shared InspectCatalog slice (e.g. runsList) never race on cat.Runs[i].
	runVal := *found
	run := &runVal
	data := runDetailData{Run: run}

	// Query ClickHouse sections concurrently (trace existence, CALM/SBA
	// scenario reserves, and per-basis block reserve provenance). Each section
	// is independent and best-effort so the run manifest always renders, but
	// query failures are logged and surfaced in ClickHouseWarnings instead of
	// silently appearing empty.
	if p.chClient != nil {
		if runUUID, parseErr := uuid.Parse(id); parseErr == nil {
			ctx := r.Context()
			conn := p.chClient.Conn()
			var (
				hasTrace    bool
				hasTraceErr error
				srRows      []catalog.ScenarioReserveRow
				srErr       error
				brRows      []catalog.BlockReserveMonthRow
				brErr       error
				wg          sync.WaitGroup
			)
			wg.Add(3)
			go func() {
				defer wg.Done()
				hasTrace, hasTraceErr = catalog.HasTraceData(ctx, conn, runUUID)
			}()
			go func() {
				defer wg.Done()
				srRows, srErr = catalog.FetchScenarioReserves(ctx, conn, runUUID)
			}()
			go func() {
				defer wg.Done()
				brRows, brErr = catalog.FetchBlockReserveMonthly(ctx, conn, runUUID)
			}()
			wg.Wait()

			if hasTraceErr != nil {
				slog.Warn("runDetail: ClickHouse HasTraceData failed", "run_id", id, "error", hasTraceErr)
				data.ClickHouseWarnings = append(data.ClickHouseWarnings, "Trace availability check failed (ClickHouse error)")
			} else {
				run.HasTraceData = hasTrace
				if hasTrace {
					run.HasAuditData = true
				}
			}
			if srErr != nil {
				slog.Warn("runDetail: ClickHouse FetchScenarioReserves failed", "run_id", id, "error", srErr)
				data.ClickHouseWarnings = append(data.ClickHouseWarnings, "Scenario-based reserves unavailable (ClickHouse error)")
			} else {
				data.ScenarioReserves = groupScenarioReserves(srRows)
			}
			if brErr != nil {
				slog.Warn("runDetail: ClickHouse FetchBlockReserveMonthly failed", "run_id", id, "error", brErr)
				data.ClickHouseWarnings = append(data.ClickHouseWarnings, "Block reserve provenance unavailable (ClickHouse error)")
			} else {
				data.BlockReserves = summariseBlockReserves(brRows)
			}
		}
	}

	renderTemplate(w, p.errWriter, r, runDetailTmpl, "layout", "run_detail.html", data)
}

// ── Output Trail · commit-ledger provenance view ────────────

// runTrailData backs /runs/{id}/trail. The trail is a chronological
// provenance ledger: every event we can reconstruct about how this
// run's output came to exist — job lifecycle + hash pins + (if the
// job row exists in the DB) worker assignment and aggregation
// completion. Derived fields are shaped once in the handler so the
// template stays a dumb renderer.
//
// Not persisted as its own event-log table yet; we reconstruct from
// the run manifest + the jobs row. That's accurate enough for an
// audit-facing view of what went into an output, and the shape we
// design around now won't have to change when a persistent audit log
// lands — it'll just become denser.
type runTrailData struct {
	Run     *catalog.Run
	Job     *jobs.Job // nil when the run predates the jobs table
	Events  []trailEvent
	Summary trailSummary
}

// trailEvent is one commit-ledger row. Seq is the ordinal the
// template uses for the left-gutter counter. System is the "lane"
// (job | lineage | product | assumption | table); one of those drives
// the colored glyph + label. HashIn/HashOut are optional and rendered
// dim when empty. Params are k/v rows revealed by expanding a row.
type trailEvent struct {
	Seq      int
	System   string
	NodeID   string
	When     string // pre-formatted for display
	Sortable int64  // unix millis, used for chronological sort
	Actor    string
	Action   string
	HashIn   string
	HashOut  string
	Params   [][2]string // [[key, value], ...]
}

// trailSummary powers the strip above the ledger.
type trailSummary struct {
	Events    int
	Systems   int
	Actors    int
	SpanLabel string // e.g. "2h 14m"
	RootHash  string // 12-char prefix of the primary fingerprint
	FirstWhen string
	LastWhen  string
}

// runTrail renders GET /runs/{id}/trail.
func (p *pageHandlers) runTrail(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	run := p.findRunCtx(r.Context(), id)
	if run == nil {
		http.Error(w, "Run not found", http.StatusNotFound)
		return
	}

	// Best-effort jobs.Job lookup. The URL parameter is the manifest's
	// engine-generated run_id, not the job UUID, so we look up by run_id.
	// If the run predates our scheduler, the manifest was written outside
	// the worker, or the id isn't a valid UUID, we still render with the
	// manifest data alone — the UI notes the reduced detail in the summary.
	var job *jobs.Job
	if uid, err := uuid.Parse(id); err == nil {
		if j, err := p.store.GetJobByRunID(r.Context(), uid); err == nil {
			job = j
		}
	}

	events := buildTrailEvents(run, job)
	summary := summarizeTrail(run, events)

	data := runTrailData{
		Run:     run,
		Job:     job,
		Events:  events,
		Summary: summary,
	}
	renderTemplate(w, p.errWriter, r, runTrailTmpl, "layout", "run_trail.html", data)
}

// buildTrailEvents reconstructs the commit-ledger from two sources:
// the run manifest (which carries timing + pinned input hashes) and
// (when available) the job row (which adds worker assignment and
// aggregation steps). Ordering: chronological by parsed timestamp,
// with hash-pin rows sorted stably by (map key) at the end of the
// manifest-complete moment — those don't have their own timestamps
// so we surface them as evidence gathered at write-time, not as
// further events.
func buildTrailEvents(run *catalog.Run, job *jobs.Job) []trailEvent {
	var out []trailEvent
	addTimed := func(system, node, when, actor, action, hashOut string, params [][2]string) {
		if when == "" {
			return
		}
		ts, _ := time.Parse(time.RFC3339, when)
		if ts.IsZero() {
			// Some timestamps come as "YYYY-MM-DD HH:MM:SS" strings
			// from manifests. Try a couple of common shapes so we don't
			// silently drop the event.
			for _, layout := range []string{"2006-01-02 15:04:05", "2006-01-02T15:04:05Z", "2006-01-02T15:04:05.999999-07:00", "2006-01-02T15:04:05.999999999-07:00"} {
				if t2, err := time.Parse(layout, when); err == nil {
					ts = t2
					break
				}
			}
		}
		out = append(out, trailEvent{
			System:   system,
			NodeID:   node,
			When:     when,
			Sortable: ts.UnixMilli(),
			Actor:    actor,
			Action:   action,
			HashOut:  hashOut,
			Params:   params,
		})
	}

	// Job lifecycle (from the jobs row when we have it, otherwise
	// fall back to the manifest's CreatedAt).
	if job != nil {
		addTimed("job", jobShortCode(job), job.CreatedAt.Format(time.RFC3339),
			job.Owner,
			"Job queued",
			"",
			[][2]string{
				{"run_name", derefString(job.RunName, "—")},
				{"projection_date", job.ProjectionDate},
				{"owner", job.Owner},
			})
		if job.StartedAt != nil {
			actor := "scheduler"
			params := [][2]string{}
			if job.WorkerID != nil {
				actor = "scheduler → worker"
				params = append(params, [2]string{"worker_id", job.WorkerID.String()})
			}
			if job.PID != nil {
				params = append(params, [2]string{"pid", fmt.Sprintf("%d", *job.PID)})
			}
			addTimed("job", jobShortCode(job), job.StartedAt.Format(time.RFC3339),
				actor, "Dispatched to worker", "", params)
		}
		if job.CancelledAt != nil {
			addTimed("job", jobShortCode(job), job.CancelledAt.Format(time.RFC3339),
				job.Owner, "Cancellation requested", "", nil)
		}
		if job.CompletedAt != nil {
			params := [][2]string{}
			if job.ElapsedMs != nil {
				params = append(params, [2]string{"elapsed", humanDurationMs(*job.ElapsedMs)})
			}
			if job.SuccessfulPolicies != nil {
				params = append(params, [2]string{"successful", fmt.Sprintf("%d", *job.SuccessfulPolicies)})
			}
			if job.FailedPolicies != nil {
				params = append(params, [2]string{"failed", fmt.Sprintf("%d", *job.FailedPolicies)})
			}
			if job.TotalTransactions != nil {
				params = append(params, [2]string{"transactions", fmt.Sprintf("%d", *job.TotalTransactions)})
			}
			if job.ManifestPath != nil {
				params = append(params, [2]string{"manifest", *job.ManifestPath})
			}
			action := "Run completed"
			hashOut := ""
			if run != nil && run.BlocksProcessed > 0 {
				hashOut = firstHashShort(run)
			}
			switch job.Status {
			case jobs.StatusFailed:
				action = "Run failed"
				if job.ErrorMessage != nil && *job.ErrorMessage != "" {
					m := *job.ErrorMessage
					if i := strings.IndexByte(m, '\n'); i >= 0 {
						m = m[:i]
					}
					if len(m) > 160 {
						m = m[:157] + "…"
					}
					params = append(params, [2]string{"error", m})
				}
			case jobs.StatusCancelled:
				action = "Run cancelled"
			}
			addTimed("job", jobShortCode(job), job.CompletedAt.Format(time.RFC3339),
				"worker", action, hashOut, params)
		}
		if job.AggregationCompletedAt != nil {
			status := derefString(job.AggregationStatus, "completed")
			params := [][2]string{{"status", status}}
			if job.AggregationError != nil && *job.AggregationError != "" {
				params = append(params, [2]string{"error", *job.AggregationError})
			}
			addTimed("aggregation", "ledger", job.AggregationCompletedAt.Format(time.RFC3339),
				"ledger-aggregator",
				"Aggregation to PostgreSQL",
				"", params)
		}
	} else if run != nil && run.CreatedAt != "" {
		addTimed("job", "—", run.CreatedAt, "—", "Run recorded (manifest only)", "",
			[][2]string{
				{"run_id", run.RunID},
				{"run_name", run.RunName},
				{"projection_date", run.ProjectionStartDate},
			})
	}

	// Sort timed events by when.
	sort.SliceStable(out, func(i, j int) bool { return out[i].Sortable < out[j].Sortable })

	// Hash-pin events: for each fingerprint family, emit one event
	// per key. These are not timestamped separately in the manifest —
	// they're fixed at manifest-write time, so we park them after the
	// completion event using the completion time (or CreatedAt as
	// fallback) so the ledger reads continuously.
	pinTime := ""
	if job != nil && job.CompletedAt != nil {
		pinTime = job.CompletedAt.Format(time.RFC3339)
	} else if run != nil {
		pinTime = run.CreatedAt
	}

	appendPins := func(system string, pins map[string]string, buildParams func(key, hash string) [][2]string, linkTarget string) {
		if len(pins) == 0 {
			return
		}
		keys := make([]string, 0, len(pins))
		for k := range pins {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			hash := pins[k]
			short := hash
			if len(short) > 12 {
				short = short[:12]
			}
			params := buildParams(k, hash)
			if linkTarget != "" {
				params = append(params, [2]string{"link", linkTarget})
			}
			out = append(out, trailEvent{
				System:  system,
				NodeID:  k,
				When:    pinTime,
				Actor:   "manifest",
				Action:  "Pinned " + system + " hash",
				HashOut: short,
				Params:  params,
			})
		}
	}

	if run != nil {
		// Engine build provenance — Phase 4 of the build-info plan.
		// Surfaces the run's recorded BuildInfo as a single ledger row
		// so an auditor can trace the binary back to its git SHA. The
		// row sits before the hash pins because the engine identity
		// logically precedes the inputs it consumed. Pre-Phase-4 runs
		// have engine_build = nil and skip the row entirely (rather
		// than rendering a placeholder, which would suggest the data
		// is recoverable when it isn't).
		if run.EngineBuild != nil {
			eb := run.EngineBuild
			short := eb.GitShort
			if short == "" && len(eb.GitSHA) >= 8 {
				short = eb.GitSHA[:8]
			} else if short == "" {
				short = eb.GitSHA
			}
			action := "Engine build"
			if eb.GitDirty {
				action = "Engine build (dirty)"
			}
			features := "(none)"
			if len(eb.Features) > 0 {
				features = strings.Join(eb.Features, ", ")
			}
			out = append(out, trailEvent{
				System:  "engine",
				NodeID:  short,
				When:    pinTime,
				Actor:   "manifest",
				Action:  action,
				HashOut: short,
				Params: [][2]string{
					{"version", eb.Version},
					{"git_sha", eb.GitSHA},
					{"git_dirty", fmt.Sprintf("%t", eb.GitDirty)},
					{"built", eb.BuildTimestamp},
					{"rustc", eb.RustcVersion},
					{"target", eb.RustcTarget},
					{"features", features},
				},
			})
		}
		appendPins("lineage", run.LineageFingerprints, func(k, h string) [][2]string {
			return [][2]string{{"fingerprint", h}, {"basis", k}}
		}, "")
		appendPins("product", run.ProductHashes, func(k, h string) [][2]string {
			return [][2]string{{"file_hash", h}, {"product_id", k}}
		}, "")
		appendPins("assumption", run.AssumptionHashes, func(k, h string) [][2]string {
			return [][2]string{{"file_hash", h}, {"group", k}}
		}, "")
		appendPins("table", run.RateTableHashes, func(k, h string) [][2]string {
			return [][2]string{{"file_hash", h}, {"table", k}}
		}, "")
	}

	// Reassign sequence numbers after all events are present.
	for i := range out {
		out[i].Seq = i + 1
		// Chain the hash column visually: HashIn of a row is the
		// HashOut of the previous non-empty one. Gives the ledger
		// that "trust chain" feel without asserting cryptographic
		// chaining we don't actually compute.
		if i > 0 && out[i-1].HashOut != "" {
			out[i].HashIn = out[i-1].HashOut
		}
	}
	return out
}

// summarizeTrail produces the strip numbers above the ledger.
func summarizeTrail(run *catalog.Run, events []trailEvent) trailSummary {
	s := trailSummary{Events: len(events)}
	if len(events) == 0 {
		return s
	}
	actorSet := map[string]struct{}{}
	systemSet := map[string]struct{}{}
	var minTS, maxTS int64
	minTS = 1<<62 - 1
	maxTS = 0
	for i, e := range events {
		if e.Actor != "" {
			actorSet[e.Actor] = struct{}{}
		}
		if e.System != "" {
			systemSet[e.System] = struct{}{}
		}
		if e.Sortable > 0 {
			if e.Sortable < minTS {
				minTS = e.Sortable
			}
			if e.Sortable > maxTS {
				maxTS = e.Sortable
			}
		}
		if i == 0 {
			s.FirstWhen = e.When
		}
		s.LastWhen = e.When
	}
	s.Actors = len(actorSet)
	s.Systems = len(systemSet)
	if minTS > 0 && maxTS > minTS {
		s.SpanLabel = humanDurationMs(maxTS - minTS)
	} else {
		s.SpanLabel = "—"
	}
	if run != nil {
		s.RootHash = firstHashShort(run)
	}
	return s
}

type runVerifyData struct {
	Run         *catalog.Run
	Comparisons []catalog.HashComparison
	AllMatch    bool

	// Engine drift fields — Phase 5 of the build-info plan. RunBuild is
	// the BuildInfo recorded in the run's manifest (nil for pre-Phase-4
	// runs). ServerBuild is the BuildInfo of the engine deployed on the
	// server right now (nil if the startup probe failed). EngineDriftStatus
	// summarizes the comparison: "match", "drift" (different SHAs),
	// "dirty-run" (run was a dirty build — unreproducible by definition),
	// "dirty-server" (server is currently a dirty build), "no-run-info"
	// (pre-Phase-4 run), "no-server-info" (probe failed). The template
	// branches on this single tag to keep the rendering logic flat.
	RunBuild          *catalog.EngineBuild
	ServerBuild       *catalog.EngineBuild
	EngineDriftStatus string
}

// runVerify renders GET /runs/{id}/verify.
func (p *pageHandlers) runVerify(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	run := p.findRunCtx(r.Context(), id)
	if run == nil {
		http.Error(w, "Run not found", http.StatusNotFound)
		return
	}

	// Recompute current file hashes, reusing cached digests for unchanged files.
	currentHashes, err := p.hashCache.HashDirectory(p.dataDir)
	if err != nil {
		slog.Error("failed to hash data directory", "error", err)
		http.Error(w, "Failed to compute file hashes", http.StatusInternalServerError)
		return
	}

	var lineages []catalog.Lineage
	var bundles []catalog.BundleView
	if cat := p.currentCatalog(); cat != nil {
		lineages = cat.Lineages
		bundles = cat.Bundles
	}

	comparisons := catalog.CompareHashes(
		run.ProductHashes, run.AssumptionHashes,
		run.RateTableHashes, run.LineageFingerprints,
		currentHashes, lineages, bundles,
	)

	allMatch := true
	for _, c := range comparisons {
		// NotComparable rows (pre-Step-6 key scheme) are neutral — they
		// neither confirm nor break the match.
		if !c.Match && !c.NotComparable {
			allMatch = false
			break
		}
	}

	driftStatus := classifyEngineDrift(run.EngineBuild, p.serverEngineBuild)

	data := runVerifyData{
		Run:               run,
		Comparisons:       comparisons,
		AllMatch:          allMatch,
		RunBuild:          run.EngineBuild,
		ServerBuild:       p.serverEngineBuild,
		EngineDriftStatus: driftStatus,
	}
	renderTemplate(w, p.errWriter, r, runVerifyTmpl, "layout", "run_verify.html", data)
}

// classifyEngineDrift compares a run's recorded engine build against the
// server's currently-deployed build and returns a single status tag for
// the template to switch on. The tag is the only thing the template
// needs to make rendering decisions — keeps the comparison logic out of
// templates where it would be hard to test.
func classifyEngineDrift(runBuild, serverBuild *catalog.EngineBuild) string {
	if runBuild == nil {
		return "no-run-info"
	}
	if serverBuild == nil {
		return "no-server-info"
	}
	if runBuild.GitDirty {
		return "dirty-run"
	}
	if runBuild.GitSHA == serverBuild.GitSHA {
		// SHAs match; the dirty-server case is a separate concern
		// (server has been edited since deploy) but the run is still
		// reproducible against the deployed-as-tagged binary.
		if serverBuild.GitDirty {
			return "dirty-server"
		}
		return "match"
	}
	return "drift"
}

type runResultsData struct {
	Run       *catalog.Run
	Blocks    map[string][]catalog.MonthlyBlockResult
	ChartJSON template.JS
}

// chartMonthData holds aggregated data for one month across all blocks.
type chartMonthData struct {
	Month             uint32             `json:"month"`
	TotalAccountValue float64            `json:"total_account_value"`
	CreditedRate      float64            `json:"credited_rate"`
	EarnedRate        float64            `json:"earned_rate"`
	Premiums          float64            `json:"premiums"`
	DeathClaims       float64            `json:"death_claims"`
	Surrenders        float64            `json:"surrenders"`
	Expenses          float64            `json:"expenses"`
	NetCashFlow       float64            `json:"net_cash_flow"`
	AssetMarketValue  float64            `json:"asset_market_value"`
	AssetBookValue    float64            `json:"asset_book_value"`
	AssetCash         float64            `json:"asset_cash"`
	PolicyLoans       float64            `json:"policy_loans"`
	PolicyCount       int                `json:"policy_count"`
	Reserves          map[string]float64 `json:"reserves"`
}

// aggregateChartData builds per-month aggregates across all blocks.
func aggregateChartData(blocks map[string][]catalog.MonthlyBlockResult) []chartMonthData {
	monthly := make(map[uint32]*chartMonthData)

	for _, months := range blocks {
		for _, m := range months {
			agg, ok := monthly[m.Month]
			if !ok {
				agg = &chartMonthData{Month: m.Month, Reserves: make(map[string]float64)}
				monthly[m.Month] = agg
			}
			agg.TotalAccountValue += m.TotalAccountValue
			agg.CreditedRate += m.CreditedRate * float64(m.PolicyCount)
			agg.EarnedRate += m.EarnedRate * float64(m.PolicyCount)
			agg.Premiums += m.CashFlows.PremiumsReceived
			agg.DeathClaims += m.CashFlows.DeathClaimsPaid
			agg.Surrenders += m.CashFlows.SurrenderBenefitsPaid
			agg.Expenses += m.CashFlows.ExpensesPaid
			agg.NetCashFlow += m.CashFlows.NetCashFlow
			agg.PolicyLoans += m.TotalPolicyLoans
			agg.PolicyCount += m.PolicyCount
			if m.EndingAssetPortfolio != nil {
				agg.AssetMarketValue += m.EndingAssetPortfolio.MarketValue
				agg.AssetBookValue += m.EndingAssetPortfolio.BookValue
				agg.AssetCash += m.EndingAssetPortfolio.Cash
			}
			for basis, val := range m.TotalReserves {
				agg.Reserves[basis] += val
			}
		}
	}

	// Convert weighted rates to averages
	for _, agg := range monthly {
		if agg.PolicyCount > 0 {
			agg.CreditedRate /= float64(agg.PolicyCount)
			agg.EarnedRate /= float64(agg.PolicyCount)
		}
	}

	// Sort by month
	result := make([]chartMonthData, 0, len(monthly))
	for _, v := range monthly {
		result = append(result, *v)
	}
	sort.Slice(result, func(i, j int) bool { return result[i].Month < result[j].Month })
	return result
}

// runResults renders GET /runs/{id}/results.
// marshalChartJSON encodes a chart payload for embedding in an HTML <script>
// tag, logging any marshal failure and falling back to a valid JS literal so
// templates never emit a syntax-breaking empty expression.
func marshalChartJSON(label string, v any, fallback string) template.JS {
	b, err := json.Marshal(v)
	if err != nil {
		slog.Error("failed to marshal chart JSON", "chart", label, "error", err)
		return template.JS(fallback)
	}
	return template.JS(b)
}

func (p *pageHandlers) runResults(w http.ResponseWriter, r *http.Request) {
	_, id, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	run := p.findRunCtx(r.Context(), id)
	if run == nil {
		http.Error(w, "Run not found", http.StatusNotFound)
		return
	}

	blocks, err := catalog.LoadMonthlyResults(p.outputDir, id)
	if err != nil {
		slog.Error("failed to load monthly results", "run_id", id, "error", err)
		http.Error(w, "Monthly results not available", http.StatusNotFound)
		return
	}

	chartData := aggregateChartData(blocks)

	data := runResultsData{
		Run:       run,
		Blocks:    blocks,
		ChartJSON: marshalChartJSON("run_results", chartData, "[]"),
	}
	renderTemplate(w, p.errWriter, r, runResultsTmpl, "layout", "run_results.html", data)
}

// runResultsCSV serves GET /runs/{id}/results.csv.
func (p *pageHandlers) runResultsCSV(w http.ResponseWriter, r *http.Request) {
	_, id, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	blocks, err := catalog.LoadMonthlyResults(p.outputDir, id)
	if err != nil {
		http.Error(w, "Monthly results not available", http.StatusNotFound)
		return
	}

	w.Header().Set("Content-Type", "text/csv")
	w.Header().Set("Content-Disposition", fmt.Sprintf("attachment; filename=\"run_%s_results.csv\"", id))

	// Header row
	_, _ = fmt.Fprintln(w, "block_id,month,credited_rate,earned_rate,premiums,death_claims,surrenders,expenses,net_cash_flow,account_value,asset_mv,asset_bv,asset_cash,policy_loans,policy_count")

	// Sort block IDs for deterministic output
	blockIDs := make([]string, 0, len(blocks))
	for k := range blocks {
		blockIDs = append(blockIDs, k)
	}
	sort.Strings(blockIDs)

	for _, blockID := range blockIDs {
		months := blocks[blockID]
		for _, m := range months {
			mv, bv, cash := 0.0, 0.0, 0.0
			if m.EndingAssetPortfolio != nil {
				mv = m.EndingAssetPortfolio.MarketValue
				bv = m.EndingAssetPortfolio.BookValue
				cash = m.EndingAssetPortfolio.Cash
			}
			_, _ = fmt.Fprintf(w, "%s,%d,%.6f,%.6f,%.2f,%.2f,%.2f,%.2f,%.2f,%.2f,%.2f,%.2f,%.2f,%.2f,%d\n",
				blockID, m.Month,
				m.CreditedRate, m.EarnedRate,
				m.CashFlows.PremiumsReceived, m.CashFlows.DeathClaimsPaid,
				m.CashFlows.SurrenderBenefitsPaid, m.CashFlows.ExpensesPaid,
				m.CashFlows.NetCashFlow, m.TotalAccountValue,
				mv, bv, cash, m.TotalPolicyLoans, m.PolicyCount,
			)
		}
	}
}

type runAuditData struct {
	RunID        string
	Audit        *catalog.AuditOutput
	Page         int
	TotalPages   int
	PrevPage     int
	NextPage     int
	PolicyStart  int
	PolicyEnd    int
	PolicyFilter string
}

func parseAuditPageOptions(r *http.Request) catalog.AuditPageOptions {
	opts := catalog.AuditPageOptions{
		Page:     1,
		PageSize: catalog.DefaultAuditPageSize,
		PolicyID: strings.TrimSpace(r.URL.Query().Get("policy")),
	}
	if pStr := r.URL.Query().Get("page"); pStr != "" {
		if n, err := strconv.Atoi(pStr); err == nil && n > 0 {
			opts.Page = n
		}
	}
	if psStr := r.URL.Query().Get("page_size"); psStr != "" {
		if n, err := strconv.Atoi(psStr); err == nil && n > 0 {
			opts.PageSize = n
		}
	}
	return opts
}

// runAudit renders GET /runs/{id}/audit from ClickHouse tracestore tables,
// loading block-level rollforwards alongside a paginated policy-detail slice
// (?page= / ?policy=).
func (p *pageHandlers) runAudit(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	opts := parseAuditPageOptions(r)

	if p.chClient == nil {
		slog.Error("runAudit called but ClickHouse not connected", "run_id", id)
		http.Error(w, "Audit via ClickHouse not available (ClickHouse not connected)", http.StatusServiceUnavailable)
		return
	}
	runUUID, parseErr := uuid.Parse(id)
	if parseErr != nil {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	audit, err := catalog.BuildAuditFromClickhouseWithOptions(r.Context(), p.chClient.Conn(), runUUID, p.dataDir, opts)
	if err != nil {
		slog.Error("build audit from clickhouse failed", "run_id", id, "error", err)
		http.Error(w, "Audit results not available", http.StatusInternalServerError)
		return
	}

	if audit == nil {
		http.Error(w, "Audit results not available (trace not captured for this run)", http.StatusNotFound)
		return
	}

	data := buildRunAuditData(id, audit)
	renderTemplate(w, p.errWriter, r, runAuditTmpl, "layout", "run_audit.html", data)
}

func buildRunAuditData(runID string, audit *catalog.AuditOutput) runAuditData {
	page := audit.Page
	if page < 1 {
		page = 1
	}
	pageSize := audit.PageSize
	if pageSize <= 0 {
		pageSize = catalog.DefaultAuditPageSize
	}
	totalPages := audit.TotalPages
	if totalPages < 1 {
		totalPages = 1
	}
	var prevPage, nextPage int
	if page > 1 {
		prevPage = page - 1
	}
	if page < totalPages {
		nextPage = page + 1
	}
	var start, end int
	if len(audit.Policies) > 0 {
		if audit.PolicyFilter != "" {
			start = 1
			end = len(audit.Policies)
		} else {
			start = (page-1)*pageSize + 1
			end = start + len(audit.Policies) - 1
		}
	}
	return runAuditData{
		RunID:        runID,
		Audit:        audit,
		Page:         page,
		TotalPages:   totalPages,
		PrevPage:     prevPage,
		NextPage:     nextPage,
		PolicyStart:  start,
		PolicyEnd:    end,
		PolicyFilter: audit.PolicyFilter,
	}
}
