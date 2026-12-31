package web

import (
	"context"
	"embed"
	"encoding/json"
	"fmt"
	"html/template"
	"log/slog"
	"path/filepath"
	"strings"
	"sync/atomic"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgxpool"
	"golang.org/x/sync/singleflight"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/contractsource"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

//go:embed templates/*.html templates/partials/*.html
var templateFS embed.FS

// Per-page template sets (layout + page-specific template).
var (
	dashboardTmpl              *template.Template
	jobDetailTmpl              *template.Template
	productDetailTmpl          *template.Template
	assumptionDetailTmpl       *template.Template
	bundleDetailTmpl           *template.Template
	tableDetailTmpl            *template.Template
	fileViewerTmpl             *template.Template
	lineageDetailTmpl          *template.Template
	comparisonTmpl             *template.Template
	basisPanelTmpl             *template.Template // HTMX partial (no layout)
	runsTmpl                   *template.Template
	runDetailTmpl              *template.Template
	runVerifyTmpl              *template.Template
	runResultsTmpl             *template.Template
	runAuditTmpl               *template.Template
	runDirChangesTmpl          *template.Template
	runDirChangesCompareTmpl   *template.Template
	runDirChangesTrendTmpl     *template.Template
	runDirChangesPatternsTmpl  *template.Template
	runDiagnosticsTmpl         *template.Template
	runLedgerTmpl              *template.Template
	runLedgerAccountTmpl       *template.Template
	runDiagnosticsPatternsTmpl *template.Template
	workersTmpl                *template.Template
	performanceTmpl            *template.Template
	runAttributionTmpl         *template.Template
	scenarioResultsTmpl        *template.Template
	runCompareTmpl             *template.Template
	runAssuranceTmpl           *template.Template
	jobNewTmpl                 *template.Template
	jobNewSetTmpl              *template.Template
	runTraceTmpl               *template.Template
	catalogTmpl                *template.Template
	terminalPreviewTmpl        *template.Template
	blocksTmpl                 *template.Template
	extractsTmpl               *template.Template
	runTrailTmpl               *template.Template
	errorsRunsTmpl             *template.Template
	errorsSystemTmpl           *template.Template
)

var funcMap = template.FuncMap{
	// toJSON marshals an arbitrary value to JSON and returns it as
	// template.JS so html/template trusts the output and doesn't escape
	// it inside a <script> block. Used by the job detail template to
	// embed the tornado payload for the Chart.js renderer.
	"toJSON": func(v any) template.JS {
		b, err := json.Marshal(v)
		if err != nil {
			return template.JS("null")
		}
		return template.JS(b)
	},
	"add": func(a, b int) int { return a + b },
	"deref": func(v any) any {
		switch p := v.(type) {
		case *string:
			if p != nil {
				return *p
			}
			return ""
		case *int:
			if p != nil {
				return *p
			}
			return 0
		case *int64:
			if p != nil {
				return *p
			}
			return int64(0)
		case *float64:
			if p != nil {
				return *p
			}
			return float64(0)
		default:
			return v
		}
	},
	// derefFloat dereferences a *float64 for use in template pipelines that
	// feed into typed helpers such as formatMoney.  Returns 0 when the pointer
	// is nil so templates never need an explicit nil-check before calling it.
	"derefFloat": func(p *float64) float64 {
		if p == nil {
			return 0
		}
		return *p
	},
	"mul100": func(v float64) float64 {
		return v * 100.0
	},
	"pctRatio": func(r float64) string { return fmt.Sprintf("%.1f%%", r*100.0) },
	"resultQualityTone": func(v string) string {
		if v == "completed" {
			return "pos"
		} else if v == "completed_with_warnings" {
			return "amber"
		} else if v == "incomplete" || v == "failed" {
			return "red"
		}
		return "slate"
	},
	"publicationStatusTone": func(v string) string {
		if v == "eligible" {
			return "pos"
		} else if v == "eligible_with_disclosures" {
			return "amber"
		} else if v == "research_only" {
			return "violet"
		} else if v == "blocked" {
			return "red"
		}
		return "slate"
	},
	"formatTime": func(t time.Time) string {
		return t.Format("2006-01-02 15:04:05")
	},
	"formatMs": func(ms int64) string {
		if ms < 1000 {
			return fmt.Sprintf("%dms", ms)
		}
		return fmt.Sprintf("%.1fs", float64(ms)/1000.0)
	},
	"string": func(v any) string {
		return fmt.Sprintf("%v", v)
	},
	"truncHash": func(h string) string {
		if len(h) > 12 {
			return h[:12]
		}
		return h
	},
	// truncate clips a string to at most n characters. Used by error-page
	// templates to cap long messages at 200 characters without needing
	// the built-in slice function (which does not work on strings in all
	// Go template versions).
	"truncate": func(s string, n int) string {
		if len(s) <= n {
			return s
		}
		return s[:n]
	},
	"formatRunMs": func(ms int64) string {
		if ms < 1000 {
			return fmt.Sprintf("%dms", ms)
		}
		return fmt.Sprintf("%.1fs", float64(ms)/1000.0)
	},
	"formatCurrency": func(v float64) string {
		return fmt.Sprintf("%.2f", v)
	},
	"div": func(a, b uint32) uint32 {
		if b == 0 {
			return 0
		}
		return a / b
	},
	// percentInt returns 100*completed/total clamped to [0,100] with a
	// safe zero for total<=0. Used anywhere a progress bar or text cell
	// needs an integer percent from two counters.
	"percentInt": func(completed, total int) int {
		if total <= 0 {
			return 0
		}
		p := (completed * 100) / total
		if p < 0 {
			return 0
		}
		if p > 100 {
			return 100
		}
		return p
	},
	// heartbeatAge formats a worker's most-recent heartbeat as a short
	// relative string ("3s", "1m", "42m", "3h"). Returns "—" if t is
	// the zero value. Uses humanDuration so the dashboard and any
	// future worker-detail page agree on phrasing.
	"heartbeatAge": func(t time.Time) string {
		if t.IsZero() {
			return "—"
		}
		return humanDuration(time.Since(t))
	},
	// icontains is a case-insensitive substring check used by filter
	// boxes in the master-detail catalog pages. Returns true for an
	// empty query so callers can skip the filter check entirely.
	"icontains": func(haystack, needle string) bool {
		if needle == "" {
			return true
		}
		return strings.Contains(strings.ToLower(haystack), strings.ToLower(needle))
	},
	// productFamily is the template-level companion to the Go helper
	// productFamilyFromType — coarse-bucket mapping used by the blocks
	// and extracts views so a raw inforce_policies.product_type gets
	// a readable family label.
	"productFamily": productFamilyFromType,
	// systemColor / systemGlyph map a trail-event "system" lane
	// (job / lineage / product / assumption / table / aggregation) to
	// a terminal-palette color + glyph. Lets the ledger template stay
	// declarative — no per-row conditional stack in the markup.
	"systemColor": func(sys string) string {
		switch sys {
		case "job":
			return "var(--tm-amber)"
		case "lineage":
			return "var(--tm-violet)"
		case "product":
			return "var(--tm-cyan)"
		case "assumption":
			return "var(--tm-lime)"
		case "table":
			return "var(--tm-orange)"
		case "aggregation":
			return "var(--tm-magenta)"
		}
		return "var(--tm-ink-dim)"
	},
	"systemGlyph": func(sys string) string {
		switch sys {
		case "job":
			return "▶"
		case "lineage":
			return "❖"
		case "product":
			return "▢"
		case "assumption":
			return "◆"
		case "table":
			return "▦"
		case "aggregation":
			return "●"
		}
		return "·"
	},
	// fanY maps a raw scenario terminal value onto the 0..200 SVG y
	// coordinate used by the dashboard fan panel. Top of the chart is
	// the Max value, bottom is Min, so y grows downward as values
	// shrink — standard chart convention for a "better is up" metric.
	// 20px top and bottom padding keeps markers off the edge.
	"fanY": func(v float64, f *dashboardFan) float64 {
		if f == nil || f.Max == f.Min {
			return 100
		}
		t := (v - f.Min) / (f.Max - f.Min)
		return 180 - t*160 // top margin 20, plot height 160
	},
	// fanBandH returns the absolute pixel height between two fan
	// values (order agnostic) so a <rect> can shade the band between
	// two percentiles without needing negative-height math.
	"fanBandH": func(hi, lo float64, f *dashboardFan) float64 {
		if f == nil || f.Max == f.Min {
			return 0
		}
		th := (hi - f.Min) / (f.Max - f.Min)
		tl := (lo - f.Min) / (f.Max - f.Min)
		y1 := 180 - th*160
		y2 := 180 - tl*160
		if y2 < y1 {
			y1, y2 = y2, y1
		}
		return y2 - y1
	},
	// fanPoints renders the sorted scenario curve as a points="…"
	// string for <polyline>. X spans [40, 370] (left gutter 40 for the
	// percentile ladder, right edge 370 = 380 viewBox - 10 padding).
	"fanPoints": func(f *dashboardFan) string {
		if f == nil || len(f.Points) == 0 {
			return ""
		}
		var b strings.Builder
		for i, p := range f.Points {
			if i > 0 {
				b.WriteByte(' ')
			}
			x := 40 + p.X*330
			y := 180 - p.Y*160
			fmt.Fprintf(&b, "%.1f,%.1f", x, y)
		}
		return b.String()
	},
	// fanFmt renders a large dollar value compactly ("$1.28 B",
	// "$412 K", "$12"). Used for the percentile readout strip.
	"fanFmt": func(v float64) string {
		a := v
		if a < 0 {
			a = -a
		}
		sign := ""
		if v < 0 {
			sign = "-"
		}
		switch {
		case a >= 1e9:
			return fmt.Sprintf("%s$%.2fB", sign, a/1e9)
		case a >= 1e6:
			return fmt.Sprintf("%s$%.1fM", sign, a/1e6)
		case a >= 1e3:
			return fmt.Sprintf("%s$%.0fK", sign, a/1e3)
		}
		return fmt.Sprintf("%s$%.0f", sign, a)
	},
	// fanTicks packages the p5/p25/p50/p75/p95 labels with their
	// y coords and palette colors so the template can render them
	// with a single range — avoids five near-identical lines of
	// markup inline.
	"fanTicks": func(f *dashboardFan) []map[string]any {
		if f == nil {
			return nil
		}
		yFor := func(v float64) float64 {
			if f.Max == f.Min {
				return 100
			}
			return 180 - ((v - f.Min) / (f.Max - f.Min) * 160)
		}
		return []map[string]any{
			{"Label": "p95", "Y": yFor(f.P95), "Color": "var(--tm-pos)"},
			{"Label": "p75", "Y": yFor(f.P75), "Color": "var(--tm-lime)"},
			{"Label": "p50", "Y": yFor(f.P50), "Color": "var(--tm-cyan)"},
			{"Label": "p25", "Y": yFor(f.P25), "Color": "var(--tm-amber)"},
			{"Label": "p5", "Y": yFor(f.P5), "Color": "var(--tm-neg)"},
		}
	},
	// fundStripArgs packages the arguments for the fund_strip_row template
	// so a single `{{template ...}}` call can pass walk + metadata.
	"fundStripArgs": func(walk traceFundWalk, eomInforce float64, label, note string) map[string]any {
		return map[string]any{
			"Walk":       walk,
			"EomInforce": eomInforce,
			"Label":      label,
			"Note":       note,
		}
	},
	// formatMoney is the commafied currency helper for the Fund Movement
	// Trace landing view. Adds thousands separators and trims trailing
	// ".00" so whole-dollar walks scan cleanly (42,350 instead of 42350.00).
	// Non-zero cents are preserved (42,350.75 stays as-is).
	"formatMoney": func(v float64) string {
		if v == 0 {
			return "0"
		}
		s := fmt.Sprintf("%.2f", v)
		neg := false
		if s[0] == '-' {
			neg = true
			s = s[1:]
		}
		dot := strings.IndexByte(s, '.')
		intPart, frac := s[:dot], s[dot:]
		var b strings.Builder
		n := len(intPart)
		for i := 0; i < n; i++ {
			if i > 0 && (n-i)%3 == 0 {
				b.WriteByte(',')
			}
			b.WriteByte(intPart[i])
		}
		out := b.String() + frac
		out = strings.TrimSuffix(out, ".00")
		if neg {
			out = "-" + out
		}
		return out
	},
	// traceLink renders a numeric cell as a clickable drill-down link
	// into the calculation-trace field view. Keeps the audit template
	// tidy — avoids repeating the anchor markup in every column.
	"traceLink": func(runID, policyID string, month uint32, field, label string) template.HTML {
		// URLs are natural-key and shareable. The label passed in is
		// already HTML-escape-safe (produced by formatCurrency).
		return template.HTML(fmt.Sprintf(
			`<a href="/runs/%s/policy/%s/trace/%d/field/%s" class="mono">%s</a>`,
			template.URLQueryEscaper(runID),
			template.URLQueryEscaper(policyID),
			month,
			template.URLQueryEscaper(field),
			template.HTMLEscapeString(label),
		))
	},
	// formatValue renders a trace-record value with enough precision for
	// rates (small monthly COI rates need 6+ decimals) and enough
	// readability for currency (trailing zeros hidden).
	"formatValue": func(v float64) string {
		a := v
		if a < 0 {
			a = -a
		}
		switch {
		case a == 0:
			return "0"
		case a < 0.0001:
			return fmt.Sprintf("%.8f", v)
		case a < 1:
			return fmt.Sprintf("%.6f", v)
		case a < 1000:
			return fmt.Sprintf("%.4f", v)
		default:
			return fmt.Sprintf("%.2f", v)
		}
	},
	"pctRate": func(v float64) float64 {
		return v * 100.0
	},
	"hasCgDetail": func(periods []catalog.AuditMonthlyPeriod) bool {
		for i := range periods {
			if periods[i].CgDetail != nil {
				return true
			}
		}
		return false
	},
	"workerBadge": func(status jobs.WorkerStatus) string {
		switch status {
		case jobs.WorkerOnline:
			return "completed"
		case jobs.WorkerOffline:
			return "failed"
		case jobs.WorkerDraining:
			return "queued"
		default:
			return "pending"
		}
	},
	"capacityPct": func(w jobs.Worker) int {
		if w.Capacity <= 0 {
			return 0
		}
		pct := w.ActiveJobs * 100 / w.Capacity
		if pct > 100 {
			return 100
		}
		return pct
	},
	"sub": func(a, b float64) float64 {
		return a - b
	},
	"dec": func(i int) int {
		return i - 1
	},
	"int64": func(v uint64) int64 {
		return int64(v)
	},
	// assetVersion returns a per-process token used to bust browser
	// caches on CSS/JS edits. Changes every time the server restarts,
	// so a rebuild + restart guarantees the next page load fetches the
	// fresh stylesheet — no hard-refresh required. See
	// `templates/layout.html` for the consumer.
	"assetVersion": func() string { return assetVersion },
	// base returns the last element of a file path (e.g.
	// "projection-assumptions/foo.toml" → "foo.toml"). Used to
	// display filenames without directory prefixes.
	"base": filepath.Base,
}

// assetVersion stamps every static asset URL so browsers re-fetch
// CSS/JS after a server restart instead of serving the cached copy.
// `time.Now()` at process start is the simplest token that's unique
// per restart without needing build-time flags.
var assetVersion = fmt.Sprintf("%d", time.Now().Unix())

func init() {
	dashboardTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/dashboard.html"),
	)
	jobDetailTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/job_detail.html"),
	)
	productDetailTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/product_detail.html"),
	)
	assumptionDetailTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/assumption_detail.html"),
	)
	bundleDetailTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/bundle_detail.html"),
	)
	tableDetailTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/table_detail.html"),
	)
	fileViewerTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/file_viewer.html"),
	)
	lineageDetailTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/lineage_detail.html"),
	)
	comparisonTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/comparison.html"),
	)
	basisPanelTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/partials/basis_panel.html"),
	)
	runsTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/runs.html"),
	)
	runDetailTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_detail.html"),
	)
	runVerifyTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_verify.html"),
	)
	runAssuranceTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_assurance.html"),
	)
	runResultsTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_results.html"),
	)
	runAuditTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_audit.html"),
	)
	runDirChangesTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_direction_changes.html"),
	)
	runDirChangesCompareTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_direction_changes_compare.html"),
	)
	runDirChangesTrendTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_direction_changes_trend.html"),
	)
	runDirChangesPatternsTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_direction_changes_patterns.html"),
	)
	runDiagnosticsTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_diagnostics.html"),
	)
	runLedgerTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_ledger.html"),
	)
	runLedgerAccountTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_ledger_account.html"),
	)
	runDiagnosticsPatternsTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_diagnostics_patterns.html"),
	)
	workersTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/workers.html"),
	)
	performanceTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/performance.html"),
	)
	runAttributionTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_attribution.html"),
	)
	scenarioResultsTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/scenario_results.html"),
	)
	runCompareTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_compare.html"),
	)
	jobNewTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html",
			"templates/partials/_job_form_fields.html",
			"templates/job_new.html"),
	)
	jobNewSetTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html",
			"templates/partials/_job_form_fields.html",
			"templates/job_new_set.html"),
	)
	runTraceTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_trace.html"),
	)
	catalogTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/catalog.html"),
	)
	terminalPreviewTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/terminal_preview.html"),
	)
	blocksTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/blocks.html"),
	)
	extractsTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/extracts.html"),
	)
	runTrailTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/run_trail.html"),
	)
	errorsRunsTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/errors_runs.html"),
	)
	errorsSystemTmpl = template.Must(
		template.New("").Funcs(funcMap).ParseFS(templateFS,
			"templates/layout.html", "templates/errors_system.html"),
	)
}

// jobReadStore is the narrow read-model subset of *jobs.Store invoked by
// pageHandlers. Depending on an interface rather than concrete *jobs.Store
// lets HTML handler tests run against an in-memory stub without PostgreSQL (#603).
type jobReadStore interface {
	ListJobs(ctx context.Context, status string, owner string, limit int) ([]jobs.Job, error)
	GetJob(ctx context.Context, id uuid.UUID) (*jobs.Job, error)
	GetJobByRunID(ctx context.Context, runID uuid.UUID) (*jobs.Job, error)
	ListChildJobs(ctx context.Context, parentID uuid.UUID) ([]jobs.Job, error)
	JobIDsByRunID(ctx context.Context, runIDs []uuid.UUID) (map[uuid.UUID]uuid.UUID, error)
	SearchJobs(ctx context.Context, q string, limit int) ([]jobs.JobSearchHit, error)
	ListJobsByContractSnapshot(ctx context.Context, snapshotID string, limit int) ([]jobs.Job, error)
	ListWorkers(ctx context.Context) ([]jobs.Worker, error)
	GetWorker(ctx context.Context, id uuid.UUID) (*jobs.Worker, error)
	ListBlocks(ctx context.Context) ([]jobs.BlockSummary, error)
	GetBlockLoads(ctx context.Context, productType string) ([]jobs.InforceLoadRef, error)
	ListInforceLoads(ctx context.Context) ([]jobs.InforceLoad, error)
	GetInforceLoad(ctx context.Context, loadID int64) (*jobs.InforceLoad, error)
	ListControlAttempts(ctx context.Context, jobID uuid.UUID) ([]jobs.JobControlAttempt, error)
}

var _ jobReadStore = (*jobs.Store)(nil)

// pageHandlers serves server-rendered HTML pages.
type pageHandlers struct {
	store        jobReadStore
	mgr          *jobs.Manager
	dataDir      string
	outputDir    string
	engineBinary string
	// serverEngineBuild is the BuildInfo of the currently-deployed
	// engine binary, captured once at server startup via
	// `rips-engine version --json`. Drives the verify-page drift check
	// (Phase 5 of the build-info plan): comparing a run's recorded
	// engine_build against this value tells the operator whether a
	// recompute today would still reproduce the run's binary identity.
	// nil when the probe fails — the verify page degrades to "drift
	// check not available" rather than blocking page render.
	serverEngineBuild *catalog.EngineBuild
	// catalog is an atomic pointer so the runs listing handler can refresh
	// it in place without synchronizing every read site. Load() returns the
	// current snapshot; Store() installs a fresh one.
	catalog              atomic.Pointer[catalog.InspectCatalog]
	catalogGroup         singleflight.Group
	catalogRefreshedAt   atomic.Int64 // unix nanos of last successful LoadCatalog; 0 = invalidated
	catalogMissRefreshAt atomic.Int64 // unix nanos of last 404-triggered reload; rate-limits 404 storms
	loadCatalogFn        func(ctx context.Context, engineBinary, dataDir, outputDir string) (*catalog.InspectCatalog, error)
	hashCache            catalog.DirectoryHashCache
	contractSource       contractsource.Source // optional database source (nil = CSV only)
	// chClient is the read-only ClickHouse handle for the direction-change
	// viewer (and future cross-run analyzers). Nil when ClickHouse is
	// unreachable — handlers must check and render an "unavailable" state.
	chClient *ledger.CHClient
	// chFetcher is the errorFetcher interface used by errorsRunsPage and
	// errorsSystemPage. It is set to chClient when ClickHouse is available,
	// and nil otherwise. Injected as an interface to enable unit testing
	// without a live ClickHouse connection.
	chFetcher errorFetcher
	// tbFetcher is the trialBalanceFetcher interface used by runLedger. Set to
	// chClient in production; injected in unit tests without ClickHouse.
	tbFetcher trialBalanceFetcher
	// accountMetaFn overrides PostgreSQL chart_of_accounts lookup in unit tests.
	accountMetaFn func() map[string]ledger.AccountMeta
	// errWriter captures template render failures and other web-layer errors
	// to the system_errors ClickHouse table (REQ-018). Nil when ClickHouse is
	// unreachable — writeTemplateError is nil-safe via ErrorWriter.
	errWriter *ledger.ErrorWriter
	// dbPool puts names on account codes for the ledger pages. Nil when the
	// server has no PostgreSQL handle; the pages then show codes alone.
	dbPool *pgxpool.Pool
}

// currentCatalog returns the latest catalog snapshot, or nil if the server
// hasn't managed to load one yet. All catalog-reading handlers should pull
// this into a local and check for nil before dereferencing.
func (p *pageHandlers) currentCatalog() *catalog.InspectCatalog {
	return p.catalog.Load()
}

const catalogRefreshTTL = 15 * time.Second

// InvalidateCatalog marks the cached catalog snapshot stale so the next
// refreshCatalog or findRun miss immediately reloads from disk.
func (p *pageHandlers) InvalidateCatalog() {
	p.catalogRefreshedAt.Store(0)
	p.catalogMissRefreshAt.Store(0)
}

// refreshCatalog re-runs `rips-engine inspect` and atomically swaps the
// cached catalog, coalescing concurrent callers via singleflight and skipping
// redundant subprocess spawns within catalogRefreshTTL unless invalidated.
func (p *pageHandlers) refreshCatalog(ctx context.Context) {
	if p.engineBinary == "" && p.loadCatalogFn == nil {
		return // engine binary path not configured; catalog is whatever was initially loaded
	}
	if last := p.catalogRefreshedAt.Load(); last > 0 && time.Since(time.Unix(0, last)) < catalogRefreshTTL {
		return
	}
	p.doRefreshCatalog(ctx, false)
}

// refreshCatalogForced coalesces a single reload through singleflight even when
// catalogRefreshedAt is still within catalogRefreshTTL. Callers must gate this
// (e.g. via catalogMissRefreshAt) so 404 storms cannot trigger unbounded spawns.
func (p *pageHandlers) refreshCatalogForced(ctx context.Context) {
	if p.engineBinary == "" && p.loadCatalogFn == nil {
		return
	}
	p.doRefreshCatalog(ctx, true)
}

func (p *pageHandlers) doRefreshCatalog(ctx context.Context, force bool) {
	_, _, _ = p.catalogGroup.Do("catalog", func() (any, error) {
		if !force {
			if last := p.catalogRefreshedAt.Load(); last > 0 && time.Since(time.Unix(0, last)) < catalogRefreshTTL {
				return nil, nil
			}
		}
		loadFn := p.loadCatalogFn
		if loadFn == nil {
			loadFn = catalog.LoadCatalog
		}
		loadCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 30*time.Second)
		defer cancel()
		fresh, err := loadFn(loadCtx, p.engineBinary, p.dataDir, p.outputDir)
		if err != nil {
			slog.Warn("catalog refresh failed", "error", err)
			return nil, err
		}
		if fresh != nil {
			p.catalog.Store(fresh)
			if p.dataDir != "" && len(fresh.FileHashes) > 0 {
				p.hashCache.SeedFromCatalog(p.dataDir, fresh.FileHashes)
			}
			p.catalogRefreshedAt.Store(time.Now().UnixNano())
		}
		return fresh, nil
	})
}

func lookupRunInCatalog(cat *catalog.InspectCatalog, id string) *catalog.Run {
	if cat == nil {
		return nil
	}
	for i := range cat.Runs {
		if cat.Runs[i].RunID == id {
			return &cat.Runs[i]
		}
	}
	return nil
}

// findRun looks up a run by ID in the catalog, refreshing once on cache miss.
func (p *pageHandlers) findRun(id string) *catalog.Run {
	return p.findRunCtx(context.Background(), id)
}

func (p *pageHandlers) findRunCtx(ctx context.Context, id string) *catalog.Run {
	if run := lookupRunInCatalog(p.currentCatalog(), id); run != nil {
		return run
	}
	if p.engineBinary == "" && p.loadCatalogFn == nil {
		return nil
	}
	// Rate-limit miss-triggered refreshes so repeated 404s or missing-ID scans
	// cannot spawn unbounded `rips-engine inspect` subprocesses. When a genuine
	// run completes or is pruned, InvalidateCatalog resets catalogMissRefreshAt.
	if lastMiss := p.catalogMissRefreshAt.Load(); lastMiss > 0 && time.Since(time.Unix(0, lastMiss)) < catalogRefreshTTL {
		p.refreshCatalog(ctx)
		return lookupRunInCatalog(p.currentCatalog(), id)
	}
	p.refreshCatalogForced(ctx)
	run := lookupRunInCatalog(p.currentCatalog(), id)
	if run == nil {
		p.catalogMissRefreshAt.Store(time.Now().UnixNano())
	}
	return run
}
