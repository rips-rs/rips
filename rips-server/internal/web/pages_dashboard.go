package web

import (
	"fmt"
	"log/slog"
	"net/http"
	"sort"
	"strings"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// dashboardData is the template data for the dashboard page.
//
// The dashboard is organized as a quadrant of panels on top of a KPI
// strip. Each panel gets its data pre-shaped here so the template stays
// dumb: sort/filter/count happen in Go, the template just iterates.
type dashboardData struct {
	Jobs    []jobs.Job
	Workers []jobs.Worker
	Catalog *catalog.InspectCatalog // nil if catalog unavailable

	// Derived panel payloads
	KPIs           dashboardKPIs
	ActiveJob      *jobs.Job // the first currently-running job, or nil
	ActiveWorker   *jobs.Worker
	ActiveProgress int // 0..100 percent for the active job
	Attention      []dashboardAttentionItem
	RecentEvents   []dashboardEvent
	Fan            *dashboardFan // nil when no scenario run is available
	FanOptions     []fanOption   // all completed runs with scenario results, newest first
}

// fanOption is one entry in the scenario-fan picker dropdown. The handler
// walks the catalog once per render and emits one of these per completed
// run that has scenario results on disk; the template renders them inside
// a <select> that submits ?fan=<run_id> via plain GET.
type fanOption struct {
	RunID         string
	RunName       string
	ScenarioCount int
	IsSelected    bool
}

// dashboardFan is the percentile summary the dashboard's scenario-fan
// panel renders when a completed scenario run is available. We don't
// persist a per-month percentile path — only per-scenario terminal
// aggregates — so the fan is a distribution of terminal AVs with a
// ladder at p5/p25/p50/p75/p95. Honest to the data shape we actually
// have while the real per-month percentile pipeline is future work.
type dashboardFan struct {
	RunID    string
	JobID    string // jobs.id for /jobs/{id} link; empty when no matching jobs row
	RunName  string
	N        int // number of scenarios
	Min      float64
	Max      float64
	P5, P25  float64
	P50      float64
	P75, P95 float64
	// Points are unit-space (x, y) in [0,1] for inline SVG rendering
	// — sorted terminal values normalized to [min,max] on y and
	// [0, N-1] on x. The template renders them directly without
	// further math.
	Points []fanPoint
}

type fanPoint struct {
	X float64 // 0..1 along scenario index
	Y float64 // 0..1 normalized terminal value (0 = min, 1 = max)
}

// dashboardKPIs are the cluster-state headline numbers rendered in the
// top strip. All counts come from the same Jobs + Workers snapshot the
// handler already pulls, so there's no extra DB round-trip.
type dashboardKPIs struct {
	Running       int
	Queued        int
	WorkersOnline int
	WorkersTotal  int
	CapacityUsed  int // Σ ActiveJobs across online workers
	CapacityTotal int // Σ Capacity
	Failed24h     int
	CatalogItems  int // products + assumptions + tables
}

// dashboardAttentionItem is one row in the Attention panel.
//
// Severity is one of "err" (offline/failed), "warn" (stale heartbeat,
// cancelled), "info" (queued/pending). Action is a short verb rendered
// as a link-styled cell; Href is where it goes. The shape maps 1:1 to
// the template's row layout so adding a category later is just a new
// case in the handler and no template change.
type dashboardAttentionItem struct {
	Severity string // "err" | "warn" | "info"
	Code     string // e.g. "J-a1b2" | "wrk-07"
	Title    string
	Detail   string
	Action   string // e.g. "view" | "drain"
	Href     string
}

// dashboardEvent is a line in the "Recent Notable" log-style panel.
// Derived from the jobs list (failures, completions) + workers
// (offline transitions). Not a live SSE tail — just a summarized view.
type dashboardEvent struct {
	When  time.Time
	Level string // "info" | "warn" | "error"
	Src   string // "jobs" | "worker" | "sched"
	Msg   string
}

// dashboard renders GET /.
//
// Shows the 10 most recent jobs as a quick "what's happening" pane;
// the full unbounded list lives at `/runs`. Catalog summary moved to
// `/catalog` so the dashboard stays focused on live cluster state.
//
// Panel data (KPIs, active job, attention, events) is derived from the
// same Jobs + Workers snapshot so the page reflects one consistent
// moment. Do not add per-panel DB calls here without good reason — we
// want the dashboard render to stay bounded to two queries.
func (p *pageHandlers) dashboard(w http.ResponseWriter, r *http.Request) {
	const dashboardJobLimit = 10
	jobList, err := p.store.ListJobs(r.Context(), "", "", dashboardJobLimit)
	if err != nil {
		slog.Error("failed to list jobs for dashboard", "error", err)
		http.Error(w, "Internal error", http.StatusInternalServerError)
		return
	}
	for i := range jobList {
		jobList[i].ApplyLegacyAssuranceState()
	}

	workers, err := p.store.ListWorkers(r.Context())
	if err != nil {
		slog.Warn("failed to list workers for dashboard", "error", err)
	}

	cat := p.currentCatalog()
	fan, fanOptions := pickDashboardFan(p.outputDir, cat, r.URL.Query().Get("fan"))
	data := dashboardData{
		Jobs:         jobList,
		Workers:      activeDashboardWorkers(workers),
		Catalog:      cat,
		KPIs:         deriveDashboardKPIs(jobList, workers, cat),
		Attention:    deriveDashboardAttention(jobList, workers),
		RecentEvents: deriveDashboardEvents(jobList, workers),
		Fan:          fan,
		FanOptions:   fanOptions,
	}
	if data.Fan != nil {
		if rid, err := uuid.Parse(data.Fan.RunID); err == nil {
			if j, err := p.store.GetJobByRunID(r.Context(), rid); err == nil {
				data.Fan.JobID = j.ID.String()
			}
		}
	}
	data.ActiveJob, data.ActiveWorker, data.ActiveProgress = pickActiveJob(jobList, workers)

	renderTemplate(w, p.errWriter, r, dashboardTmpl, "layout", "dashboard.html", data)
}

// deriveDashboardKPIs collapses the jobs + workers snapshot into the
// top-strip counters. All lookups are O(n) over the already-paged job
// list; no additional I/O. Recent Failures counts only the most recent
// 10 jobs — the full 24h window needs a scoped query that we'd add in
// a later pass if/when the single-snapshot approximation feels wrong.
func deriveDashboardKPIs(js []jobs.Job, ws []jobs.Worker, cat *catalog.InspectCatalog) dashboardKPIs {
	// WorkersTotal counts distinct machines (by Name), not registry rows.
	// Worker IDs change on every restart, so a single live machine can
	// accumulate many offline rows from prior processes. The dashboard's
	// "X / Y" counter should reflect machines, not history.
	distinctNames := make(map[string]struct{}, len(ws))
	for _, wk := range ws {
		distinctNames[wk.Name] = struct{}{}
	}
	k := dashboardKPIs{WorkersTotal: len(distinctNames)}
	now := time.Now()
	for _, j := range js {
		switch j.Status {
		case jobs.StatusRunning:
			k.Running++
		case jobs.StatusQueued, jobs.StatusPending:
			k.Queued++
		case jobs.StatusFailed:
			if j.CompletedAt != nil && now.Sub(*j.CompletedAt) < 24*time.Hour {
				k.Failed24h++
			}
		}
	}
	for _, wk := range ws {
		if wk.Status == jobs.WorkerOnline {
			k.WorkersOnline++
			k.CapacityTotal += wk.Capacity
			k.CapacityUsed += wk.ActiveJobs
		}
	}
	if cat != nil {
		k.CatalogItems = len(cat.Products) + len(cat.Assumptions) + len(cat.RateTables)
	}
	return k
}

// pickActiveJob returns the oldest-started running job (so a long-lived
// job stays pinned to the panel through multiple refreshes) and its
// assigned worker if any. Progress is derived from
// PoliciesCompleted/Total when available, falling back to
// BlocksCompleted/Total, then 0 so the bar renders empty.
func pickActiveJob(js []jobs.Job, ws []jobs.Worker) (*jobs.Job, *jobs.Worker, int) {
	var best *jobs.Job
	for i, j := range js {
		if j.Status != jobs.StatusRunning {
			continue
		}
		if best == nil {
			best = &js[i]
			continue
		}
		if j.StartedAt != nil && best.StartedAt != nil && j.StartedAt.Before(*best.StartedAt) {
			best = &js[i]
		}
	}
	if best == nil {
		return nil, nil, 0
	}
	var wk *jobs.Worker
	if best.WorkerID != nil {
		for i := range ws {
			if ws[i].ID == *best.WorkerID {
				wk = &ws[i]
				break
			}
		}
	}
	progress := 0
	if best.PoliciesTotal != nil && *best.PoliciesTotal > 0 {
		progress = (best.PoliciesCompleted * 100) / *best.PoliciesTotal
	} else if best.BlocksTotal != nil && *best.BlocksTotal > 0 {
		progress = (best.BlocksCompleted * 100) / *best.BlocksTotal
	}
	if progress > 100 {
		progress = 100
	}
	return best, wk, progress
}

// deriveDashboardAttention summarizes things an operator should look at:
// recent failures, offline workers, and workers whose heartbeat is
// stale. The list is capped and ordered most-important-first (errors,
// warnings, info) so the panel degrades gracefully in dense clusters.
func deriveDashboardAttention(js []jobs.Job, ws []jobs.Worker) []dashboardAttentionItem {
	const maxItems = 6
	out := make([]dashboardAttentionItem, 0, maxItems)
	now := time.Now()

	// Offline workers — highest severity. Uses registered name as the
	// short code; falls back to ID prefix if the name is empty.
	for i := range ws {
		wk := &ws[i]
		if wk.Status == jobs.WorkerOffline {
			out = append(out, dashboardAttentionItem{
				Severity: "err",
				Code:     workerShortCode(wk),
				Title:    "Worker offline",
				Detail:   fmt.Sprintf("last heartbeat %s ago", humanDuration(now.Sub(wk.HeartbeatAt))),
				Action:   "workers",
				Href:     "/workers",
			})
		}
	}

	// Failed jobs in the recent window. Capped to avoid drowning the
	// panel when a batch fails at once.
	for i := range js {
		if len(out) >= maxItems {
			break
		}
		j := &js[i]
		if j.Status != jobs.StatusFailed {
			continue
		}
		msg := "projection failed"
		if j.ErrorMessage != nil && *j.ErrorMessage != "" {
			m := *j.ErrorMessage
			if len(m) > 80 {
				m = m[:77] + "…"
			}
			msg = m
		}
		out = append(out, dashboardAttentionItem{
			Severity: "err",
			Code:     jobShortCode(j),
			Title:    msg,
			Detail:   fmt.Sprintf("%s · %s", derefString(j.RunName, jobShortCode(j)), timeAgo(now, j.CompletedAt)),
			Action:   "view",
			Href:     "/jobs/" + j.ID.String(),
		})
	}

	// Stale-heartbeat warnings for online workers that haven't pinged
	// recently (catch almost-offline conditions before they flip).
	for i := range ws {
		if len(out) >= maxItems {
			break
		}
		wk := &ws[i]
		if wk.Status != jobs.WorkerOnline {
			continue
		}
		lag := now.Sub(wk.HeartbeatAt)
		if lag > 20*time.Second && lag < 2*time.Minute {
			out = append(out, dashboardAttentionItem{
				Severity: "warn",
				Code:     workerShortCode(wk),
				Title:    "Heartbeat stale",
				Detail:   fmt.Sprintf("last ping %s ago", humanDuration(lag)),
				Action:   "workers",
				Href:     "/workers",
			})
		}
	}

	// Cancelled jobs as info-level context.
	for i := range js {
		if len(out) >= maxItems {
			break
		}
		j := &js[i]
		if j.Status != jobs.StatusCancelled {
			continue
		}
		out = append(out, dashboardAttentionItem{
			Severity: "info",
			Code:     jobShortCode(j),
			Title:    "Run cancelled",
			Detail:   fmt.Sprintf("%s · %s", derefString(j.RunName, jobShortCode(j)), timeAgo(now, j.CompletedAt)),
			Action:   "view",
			Href:     "/jobs/" + j.ID.String(),
		})
	}

	// Severity ordering: err → warn → info. Within a severity keep
	// insertion order (which is already most-recent-first for jobs).
	sevRank := func(s string) int {
		switch s {
		case "err":
			return 0
		case "warn":
			return 1
		default:
			return 2
		}
	}
	sort.SliceStable(out, func(i, j int) bool {
		return sevRank(out[i].Severity) < sevRank(out[j].Severity)
	})
	if len(out) > maxItems {
		out = out[:maxItems]
	}
	return out
}

// deriveDashboardEvents builds a short summarized log — not a live SSE
// tail. Pulls terminal transitions (completed/failed/cancelled) from
// recent jobs and worker offline events, ordered newest-first.
func deriveDashboardEvents(js []jobs.Job, ws []jobs.Worker) []dashboardEvent {
	const maxItems = 12
	out := make([]dashboardEvent, 0, maxItems)
	for i := range js {
		j := &js[i]
		if j.CompletedAt == nil {
			continue
		}
		lvl := "info"
		var msg string
		switch j.Status {
		case jobs.StatusCompleted:
			msg = fmt.Sprintf("%s completed · %d policies", derefString(j.RunName, jobShortCode(j)), derefIntZero(j.SuccessfulPolicies))
		case jobs.StatusFailed:
			lvl = "error"
			m := "engine error"
			if j.ErrorMessage != nil && *j.ErrorMessage != "" {
				m = *j.ErrorMessage
				if len(m) > 72 {
					m = m[:69] + "…"
				}
			}
			msg = fmt.Sprintf("%s failed · %s", derefString(j.RunName, jobShortCode(j)), m)
		case jobs.StatusCancelled:
			lvl = "warn"
			msg = fmt.Sprintf("%s cancelled", derefString(j.RunName, jobShortCode(j)))
		default:
			continue
		}
		out = append(out, dashboardEvent{When: *j.CompletedAt, Level: lvl, Src: "jobs", Msg: msg})
	}
	for i := range ws {
		wk := &ws[i]
		if wk.Status != jobs.WorkerOffline {
			continue
		}
		out = append(out, dashboardEvent{
			When:  wk.HeartbeatAt,
			Level: "error",
			Src:   "worker",
			Msg:   fmt.Sprintf("%s offline", workerShortCode(wk)),
		})
	}
	sort.SliceStable(out, func(i, j int) bool { return out[i].When.After(out[j].When) })
	if len(out) > maxItems {
		out = out[:maxItems]
	}
	return out
}

// activeDashboardWorkers returns the worker rows for the dashboard panel:
// online (or draining) only, deduped by name keeping the most recent
// heartbeat. The /workers detail page renders the full registry; this
// shaping is just for the dashboard's at-a-glance "what's running right
// now" view, where stale offline registrations from prior worker
// processes (network restart, OS reboot, build redeploy) and same-
// machine duplicates only add noise. KPIs.WorkersTotal still reflects
// the full registry because deriveDashboardKPIs receives the raw slice.
func activeDashboardWorkers(workers []jobs.Worker) []jobs.Worker {
	if len(workers) == 0 {
		return workers
	}
	byName := make(map[string]jobs.Worker, len(workers))
	for _, w := range workers {
		if w.Status != jobs.WorkerOnline && w.Status != jobs.WorkerDraining {
			continue
		}
		if existing, ok := byName[w.Name]; !ok || w.HeartbeatAt.After(existing.HeartbeatAt) {
			byName[w.Name] = w
		}
	}
	out := make([]jobs.Worker, 0, len(byName))
	for _, w := range byName {
		out = append(out, w)
	}
	sort.SliceStable(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

// jobShortCode returns a terminal-style short identifier for a job —
// "J-XXXX" using the first 4 hex chars of its UUID. Used in attention
// rows and event lines where the full UUID would be noise.
func jobShortCode(j *jobs.Job) string {
	s := j.ID.String()
	if len(s) >= 4 {
		return "J-" + strings.ToLower(s[:4])
	}
	return "J-" + s
}

func workerShortCode(wk *jobs.Worker) string {
	if wk.Name != "" {
		return wk.Name
	}
	s := wk.ID.String()
	if len(s) >= 6 {
		return "wrk-" + s[:6]
	}
	return "wrk-" + s
}

func derefString(p *string, fallback string) string {
	if p != nil && *p != "" {
		return *p
	}
	return fallback
}

func derefIntZero(p *int) int {
	if p == nil {
		return 0
	}
	return *p
}

// humanDuration formats a Duration as a short terminal-style string:
// "3s", "1m", "42m", "3h", "2d". Coarse — precision beyond this tier
// isn't useful on a dashboard.
func humanDuration(d time.Duration) string {
	if d < 0 {
		d = 0
	}
	switch {
	case d < time.Minute:
		return fmt.Sprintf("%ds", int(d.Seconds()))
	case d < time.Hour:
		return fmt.Sprintf("%dm", int(d.Minutes()))
	case d < 24*time.Hour:
		return fmt.Sprintf("%dh", int(d.Hours()))
	default:
		return fmt.Sprintf("%dd", int(d.Hours()/24))
	}
}

// timeAgo returns "Ns ago" / "—" so an attention row can show recency
// without parsing times in the template.
func timeAgo(now time.Time, t *time.Time) string {
	if t == nil {
		return "—"
	}
	return humanDuration(now.Sub(*t)) + " ago"
}

// terminalPreviewData is the template payload for /terminal-preview.
// Hard-coded sample data so the page renders every primitive regardless
// of DB state — it exists to QA the design system, not to surface live
// data. If you need to extend the page, add fields here and references
// in terminal_preview.html; do not pull from the store.
type terminalPreviewData struct {
	Palette   []terminalPreviewSwatch
	BlockRows []terminalPreviewBlockRow
	BmCells   []terminalPreviewBmCell
}

type terminalPreviewSwatch struct {
	Name string
	Hex  string
	Role string
}

type terminalPreviewBlockRow struct {
	ID         string
	State      string
	Dot        string
	Pulse      bool
	Active     bool
	Recipe     string
	Policies   string
	Face       string
	Month      string
	Throughput string
	DriftTag   string
	DriftColor string
	ETA        string
}

type terminalPreviewBmCell struct {
	Label string
	Value string
	Sub   string
}

// terminalPreview renders GET /terminal-preview — a design-system QA
// page showing every primitive (typography, palette, tags, KPIs,
// progress bars, tables, log rows, etc.) side-by-side. Used during
// the terminal-theme migration as a gate before per-page rework.
func (p *pageHandlers) terminalPreview(w http.ResponseWriter, r *http.Request) {
	data := terminalPreviewData{
		Palette: []terminalPreviewSwatch{
			{"CYAN", "#4cc9f0", "primary accent"},
			{"VIOLET", "#b892ff", "secondary accent"},
			{"LIME", "#a7e05e", "pos data"},
			{"AMBER", "#f9c846", "warn / highlight"},
			{"MAGENTA", "#ff5d8f", "data series 4"},
			{"ORANGE", "#ff9f47", "data series 6"},
		},
		BlockRows: []terminalPreviewBlockRow{
			{ID: "VUL-A", State: "RUN", Dot: "cyan", Pulse: true, Active: true,
				Recipe: "ASM-Q1-v3", Policies: "184,210", Face: "42.1B",
				Month: "287 / 360", Throughput: "412 p/s",
				DriftTag: "FRESH", DriftColor: "pos", ETA: "12:04"},
			{ID: "IUL-A", State: "RUN", Dot: "cyan",
				Recipe: "ASM-Q1-v3", Policies: "96,044", Face: "18.7B",
				Month: "301 / 360", Throughput: "387 p/s",
				DriftTag: "FRESH", DriftColor: "pos", ETA: "09:41"},
			{ID: "IUL-C", State: "WARN", Dot: "amber",
				Recipe: "ASM-Q1-v2", Policies: "42,910", Face: "8.2B",
				Month: "117 / 360", Throughput: "294 p/s",
				DriftTag: "STALE 2d", DriftColor: "amber", ETA: "22:18"},
			{ID: "TERM-10", State: "OK", Dot: "lime",
				Recipe: "ASM-Q1-v3", Policies: "211,808", Face: "61.4B",
				Month: "360 / 360", Throughput: "—",
				DriftTag: "", DriftColor: "", ETA: "done"},
			{ID: "ANN-VAR", State: "QUE", Dot: "slate",
				Recipe: "ASM-Q1-v3", Policies: "58,117", Face: "11.9B",
				Month: "— / 360", Throughput: "—",
				DriftTag: "STALE 5d", DriftColor: "red", ETA: "queued"},
		},
		BmCells: func() []terminalPreviewBmCell {
			out := make([]terminalPreviewBmCell, 0, 24)
			vals := []string{"1.28B", "1.29B", "1.30B", "1.31B", "1.32B", "1.34B",
				"1.35B", "1.36B", "1.38B", "1.39B", "1.41B", "1.42B",
				"1.44B", "1.45B", "1.47B", "1.48B", "1.50B", "1.52B",
				"1.53B", "1.55B", "1.57B", "1.58B", "1.60B", "1.62B"}
			subs := []string{"+0.42%", "+0.81%", "+0.61%", "+0.77%", "+0.38%", "+1.20%",
				"+0.75%", "+0.74%", "+1.34%", "+0.72%", "+1.28%", "+0.71%",
				"+1.27%", "+0.70%", "+1.26%", "+0.69%", "+1.25%", "+1.24%",
				"+0.67%", "+1.23%", "+1.22%", "+0.64%", "+1.21%", "+1.20%"}
			for i := 0; i < 24; i++ {
				out = append(out, terminalPreviewBmCell{
					Label: fmt.Sprintf("m%02d", i),
					Value: vals[i],
					Sub:   subs[i],
				})
			}
			return out
		}(),
	}
	renderTemplate(w, p.errWriter, r, terminalPreviewTmpl, "layout", "terminal_preview.html", data)
}
