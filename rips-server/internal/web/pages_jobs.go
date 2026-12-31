package web

import (
	"encoding/csv"
	"encoding/json"
	"fmt"
	"html/template"
	"io"
	"log/slog"
	"math"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/contractsource"
	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/projassumptions"
)

// jobNewData is the template data for creating a new job.
type jobNewData struct {
	ContractFiles             []string
	ContractSnapshots         []contractsource.Snapshot
	ContractSourceErr         string // populated when the DB snapshot list fails, rendered on the form
	HoldingsFiles             []string
	CreditSpreadFiles         []string
	ScenarioDirs              []string
	DirsaShockCatalog         []engine.DirsaShockCatalogEntry
	ProjectionAssumptionFiles []string // base filenames under data/projection-assumptions/
	// Bundles populates the outer-loop assumption-bundle picker (T-055),
	// sorted by id. Empty when the catalog is unavailable.
	Bundles []catalog.BundleView
	// BasisNames is the union of valuation-basis names across all products
	// (e.g. statutory, best_estimate, guaranteed_gpv), sorted — drives
	// the per-basis override selects in the Advanced block.
	BasisNames []string
}

// jobDetailData is the template data for the job detail page.
type jobDetailData struct {
	Job               *jobs.Job
	IsActive          bool // true if job is running/queued/pending
	Worker            *jobs.Worker
	Parent            *jobs.Job  // if Job is a sensitivity child, the parent it was forked from
	Children          []jobs.Job // children spawned from this job via the sensitivity endpoint
	JobType           string     // parsed from the stored run_config: "projection", "scenario", or ""
	CanRunSensitivity bool       // true when this is a completed scenario-type top-level run
	DirsaShockCatalog []engine.DirsaShockCatalogEntry
	// ProjectionAssumptions is the engine-relative path of the projection-
	// assumptions TOML file used for this run (empty when not set).
	ProjectionAssumptions string
	// Tornado is populated when this job has at least one completed
	// sensitivity child with parseable scenario aggregates. nil
	// otherwise so the template can hide the section.
	Tornado *tornadoData

	// Derived header KPIs — calculated once in the handler so the
	// template doesn't repeat the same {{if ... gt ... deref}} ladder
	// across six cells. Percent is the same "progress" the live SSE
	// updates overwrite, so a page loaded mid-run reads consistently
	// with the live bar until the first block_progress event arrives.
	Progress int // 0..100
	// RunEvents is a small, already-filtered list of notable moments
	// (status transitions, worker assignment, error) for the Notable
	// Events panel when the job is not actively running (no live SSE
	// stream to populate from). Empty slice is safe to range.
	RunEvents []runEventRow
	// IrreproducibleSettings lists retired/unknown fields or unsupported
	// options detected on a historical stored job's run_config (#630 CFG-02).
	IrreproducibleSettings []string
	DiagnosticCategories   []diagnosticCategoryRow
	NonPassingControls     []engine.ControlEvaluation
}

type diagnosticCategoryRow struct {
	Category, FirstExample                                 string
	WarningCount, ErrorCount, CriticalCount, AffectedPairs int
}

// runEventRow is a single entry in the Notable Events panel for
// completed or failed jobs. Level is "info" | "warn" | "error" (same
// vocabulary as the dashboard event log so styling is shared). Cat is
// a short category string rendered in the source column.
type runEventRow struct {
	When  time.Time
	Level string
	Cat   string
	Msg   string
}

// newJobPage renders GET /jobs/new.
func (p *pageHandlers) newJobPage(w http.ResponseWriter, r *http.Request) {
	contractFiles := listDataFiles(p.dataDir, "contracts", ".csv")
	holdingsFiles := listHoldingsFiles(p.dataDir)
	creditSpreadFiles := listDataFiles(p.dataDir, "tables/credit_spreads", ".csv")
	scenarioDirs := listScenarioDirs(p.dataDir)

	var contractSnapshots []contractsource.Snapshot
	var contractSourceErr string
	if p.contractSource != nil {
		if !p.contractSource.Available() {
			contractSourceErr = "PostgreSQL contract source unreachable (check DB_HOST / credentials)."
		} else {
			snaps, err := p.contractSource.ListSnapshots(r.Context())
			if err != nil {
				slog.Warn("ListSnapshots failed", "error", err)
				contractSourceErr = fmt.Sprintf("Could not list inforce loads: %v", err)
			} else {
				contractSnapshots = snaps
			}
		}
	}

	projAssumFiles, err := projassumptions.ListFiles(p.dataDir)
	if err != nil {
		slog.Warn("failed to list projection-assumptions files", "error", err)
	}

	// Bundle picker + per-basis override options (T-055). Sourced from the
	// inspect catalog: bundle ids for the outer-loop select, the union of
	// basis names across products for the per-basis overrides.
	var bundles []catalog.BundleView
	var basisNames []string
	if cat := p.currentCatalog(); cat != nil {
		bundles = make([]catalog.BundleView, len(cat.Bundles))
		copy(bundles, cat.Bundles)
		sort.SliceStable(bundles, func(i, j int) bool { return bundles[i].BundleID < bundles[j].BundleID })

		seen := map[string]bool{}
		for _, g := range cat.Assumptions {
			for _, b := range g.Bases {
				if !seen[b.Name] {
					seen[b.Name] = true
					basisNames = append(basisNames, b.Name)
				}
			}
		}
		sort.Strings(basisNames)
	}

	data := jobNewData{
		ContractFiles:             contractFiles,
		ContractSnapshots:         contractSnapshots,
		ContractSourceErr:         contractSourceErr,
		HoldingsFiles:             holdingsFiles,
		CreditSpreadFiles:         creditSpreadFiles,
		ScenarioDirs:              scenarioDirs,
		DirsaShockCatalog:         engine.DirsaShockCatalog,
		ProjectionAssumptionFiles: projAssumFiles,
		Bundles:                   bundles,
		BasisNames:                basisNames,
	}

	renderTemplate(w, p.errWriter, r, jobNewTmpl, "layout", "job_new.html", data)
}

// jobDetail renders GET /jobs/{id}.
func (p *pageHandlers) jobDetail(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	id, err := uuid.Parse(idStr)
	if err != nil {
		http.Error(w, "Invalid job ID", http.StatusBadRequest)
		return
	}

	job, err := p.store.GetJob(r.Context(), id)
	if err != nil {
		slog.Error("failed to get job for detail", "id", id, "error", err)
		http.Error(w, "Job not found", http.StatusNotFound)
		return
	}

	isActive := job.Status == jobs.StatusPending ||
		job.Status == jobs.StatusQueued ||
		job.Status == jobs.StatusRunning

	var worker *jobs.Worker
	if job.WorkerID != nil {
		w, err := p.store.GetWorker(r.Context(), *job.WorkerID)
		if err != nil {
			slog.Warn("failed to get worker for job", "worker_id", job.WorkerID, "error", err)
		} else {
			worker = w
		}
	}

	// Parse job type from stored run_config so the sensitivity section
	// can decide whether to render. We only need JobType, but the whole
	// request is harmlessly tiny to unmarshal.
	var storedReq jobs.CreateJobRequest
	_ = json.Unmarshal(job.RunConfig, &storedReq)

	// Fetch any sensitivity children forked from this job.
	var children []jobs.Job
	if kids, err := p.store.ListChildJobs(r.Context(), job.ID); err != nil {
		slog.Warn("failed to list child jobs", "id", id, "error", err)
	} else {
		children = kids
	}

	// If this job IS a child, fetch the parent so the template can link back.
	var parent *jobs.Job
	if job.ParentJobID != nil {
		if p2, err := p.store.GetJob(r.Context(), *job.ParentJobID); err != nil {
			slog.Warn("failed to get parent job", "parent_id", job.ParentJobID, "error", err)
		} else {
			parent = p2
		}
	}

	// A job can run sensitivities if it's a completed scenario-type
	// top-level run. Child jobs can't themselves be parents (nested
	// sensitivities make no sense) and projection-type parents don't
	// have a yield curve structure to shock.
	canRunSensitivity := job.Status == jobs.StatusCompleted &&
		storedReq.JobType == "scenario" &&
		job.ParentJobID == nil

	// Build the tornado payload if this job has completed sensitivity
	// children to display. buildTornado returns nil when the parent
	// doesn't have aggregates or no children have completed yet, which
	// is exactly what we want — the template hides the whole section.
	var tornado *tornadoData
	if len(children) > 0 && job.Status == jobs.StatusCompleted {
		tornado = buildTornado(p.outputDir, job, children)
	}

	if attempts, aErr := p.store.ListControlAttempts(r.Context(), job.ID); aErr != nil {
		slog.Warn("failed to list control attempts for job detail", "id", id, "error", aErr)
	} else {
		job.ControlAttempts = attempts
	}
	runsDir := ""
	if p.outputDir != "" {
		runsDir = filepath.Join(p.outputDir, "runs")
	}
	job.EnrichAssurance(r.Context(), runsDir, p.engineBinary)

	var diagRows []diagnosticCategoryRow
	if job.DiagnosticRollup != nil && len(job.DiagnosticRollup.Categories) > 0 {
		cats := make([]string, 0, len(job.DiagnosticRollup.Categories))
		for k := range job.DiagnosticRollup.Categories {
			cats = append(cats, k)
		}
		sort.Strings(cats)
		for _, k := range cats {
			sum := job.DiagnosticRollup.Categories[k]
			diagRows = append(diagRows, diagnosticCategoryRow{
				Category: k, FirstExample: sum.FirstExample, WarningCount: sum.WarningCount,
				ErrorCount: sum.ErrorCount, CriticalCount: sum.CriticalCount, AffectedPairs: sum.AffectedPolicyScenarioPairs,
			})
		}
	}
	var nonPassing []engine.ControlEvaluation
	if job.ControlReport != nil {
		for _, ev := range job.ControlReport.Evaluations {
			if ev.Outcome.State != "passed" && ev.Outcome.State != "not_applicable" {
				nonPassing = append(nonPassing, ev)
			}
		}
	}

	data := jobDetailData{
		Job:                    job,
		IsActive:               isActive,
		Worker:                 worker,
		Parent:                 parent,
		Children:               children,
		JobType:                storedReq.JobType,
		CanRunSensitivity:      canRunSensitivity,
		DirsaShockCatalog:      engine.DirsaShockCatalog,
		Tornado:                tornado,
		Progress:               jobProgressPercent(job),
		ProjectionAssumptions:  storedReq.ProjectionAssumptions,
		RunEvents:              deriveJobRunEvents(job, worker),
		IrreproducibleSettings: engine.InspectStoredRunConfig(job.RunConfig),
		DiagnosticCategories:   diagRows,
		NonPassingControls:     nonPassing,
	}

	renderTemplate(w, p.errWriter, r, jobDetailTmpl, "layout", "job_detail.html", data)
}

// jobProgressPercent returns 0..100 from policies_completed/total when
// available, falling back to blocks_completed/total. Terminal states
// snap to their canonical values — completed → 100, failed/cancelled
// stay at whatever the last progress update captured (0 if the job
// failed at setup) so the bar reflects how far the run actually got.
// Mirrors the SSE client-side calculation so a fresh page render
// matches the live bar until the first block_progress event updates
// it.
func jobProgressPercent(j *jobs.Job) int {
	if j == nil {
		return 0
	}
	if j.Status == jobs.StatusCompleted {
		return 100
	}
	if j.PoliciesTotal != nil && *j.PoliciesTotal > 0 {
		p := (j.PoliciesCompleted * 100) / *j.PoliciesTotal
		if p < 0 {
			return 0
		}
		if p > 100 {
			return 100
		}
		return p
	}
	if j.BlocksTotal != nil && *j.BlocksTotal > 0 {
		p := (j.BlocksCompleted * 100) / *j.BlocksTotal
		if p < 0 {
			return 0
		}
		if p > 100 {
			return 100
		}
		return p
	}
	return 0
}

// deriveJobRunEvents builds the "Notable Events" timeline for a job
// from fields we already have in the DB. For live runs the page also
// appends client-side events from the SSE stream — this handler output
// is the baseline that still renders if the run already completed or
// the browser can't reach the SSE endpoint. Newest last so the
// template's natural top-down read order matches the natural reading
// direction of a run log.
func deriveJobRunEvents(j *jobs.Job, wk *jobs.Worker) []runEventRow {
	if j == nil {
		return nil
	}
	out := make([]runEventRow, 0, 6)
	out = append(out, runEventRow{
		When:  j.CreatedAt,
		Level: "info",
		Cat:   "RUN",
		Msg:   fmt.Sprintf("Job created · %s", j.Owner),
	})
	if j.StartedAt != nil {
		lag := j.StartedAt.Sub(j.CreatedAt)
		msg := "Projection started"
		if lag > 5*time.Second {
			msg = fmt.Sprintf("Projection started · queued %s", humanDuration(lag))
		}
		out = append(out, runEventRow{When: *j.StartedAt, Level: "info", Cat: "RUN", Msg: msg})
	}
	if wk != nil && j.StartedAt != nil {
		out = append(out, runEventRow{
			When:  *j.StartedAt,
			Level: "info",
			Cat:   "WORKER",
			Msg:   fmt.Sprintf("Assigned to %s", workerShortCode(wk)),
		})
	}
	if j.CancelledAt != nil {
		out = append(out, runEventRow{
			When:  *j.CancelledAt,
			Level: "warn",
			Cat:   "RUN",
			Msg:   "Cancellation requested",
		})
	}
	if j.CompletedAt != nil {
		switch j.Status {
		case jobs.StatusCompleted:
			successful := derefIntZero(j.SuccessfulPolicies)
			failed := derefIntZero(j.FailedPolicies)
			msg := fmt.Sprintf("Run completed · %d policies", successful)
			if failed > 0 {
				msg = fmt.Sprintf("Run completed · %d / %d policies (%d failed)", successful, successful+failed, failed)
			}
			if j.ElapsedMs != nil {
				msg += fmt.Sprintf(" · %s", humanDurationMs(*j.ElapsedMs))
			}
			out = append(out, runEventRow{When: *j.CompletedAt, Level: "info", Cat: "RUN", Msg: msg})
		case jobs.StatusFailed:
			errMsg := "engine error"
			if j.ErrorMessage != nil && *j.ErrorMessage != "" {
				m := *j.ErrorMessage
				// Truncate at the first newline — the full message is
				// rendered separately in the error-detail <pre>. The
				// event row just needs a one-liner summary.
				if i := strings.IndexByte(m, '\n'); i >= 0 {
					m = m[:i]
				}
				if len(m) > 120 {
					m = m[:117] + "…"
				}
				errMsg = m
			}
			out = append(out, runEventRow{When: *j.CompletedAt, Level: "error", Cat: "RUN", Msg: errMsg})
		case jobs.StatusCancelled:
			out = append(out, runEventRow{When: *j.CompletedAt, Level: "warn", Cat: "RUN", Msg: "Run cancelled"})
		}
	}
	return out
}

// humanDurationMs formats milliseconds as a short string. Splits cleanly
// from humanDuration because the caller only has an int64 ms, not a
// Duration — saves allocating a Duration just to turn it right back
// into a string on the hot render path.
func humanDurationMs(ms int64) string {
	if ms < 1000 {
		return fmt.Sprintf("%dms", ms)
	}
	if ms < 60_000 {
		return fmt.Sprintf("%.1fs", float64(ms)/1000.0)
	}
	return humanDuration(time.Duration(ms) * time.Millisecond)
}

// jobFormError writes an HTML-escaped error box for POST /jobs form validation.
func jobFormError(w http.ResponseWriter, status int, msg string) {
	w.WriteHeader(status)
	_, _ = fmt.Fprintf(w, `<div class="error-box">%s</div>`, template.HTMLEscapeString(msg))
}

// parseBaseJobForm is the single strict form parser shared by single-job submit
// (POST /jobs), run-set submit (POST /jobs/new-set), and run-set live preview
// (POST /jobs/new-set/preview). Every numeric field uses strconv (never silent
// fmt.Sscanf) and every selected file/shock is validated up front.
func parseBaseJobForm(r *http.Request, dataDir string) (*jobs.CreateJobRequest, error) {
	var months *int
	if v := strings.TrimSpace(r.FormValue("projection_months")); v != "" {
		n, err := strconv.Atoi(v)
		if err != nil || n <= 0 {
			return nil, fmt.Errorf("invalid projection_months %q: must be a positive integer", v)
		}
		months = &n
	}

	var gradingMonths *int
	if v := strings.TrimSpace(r.FormValue("credit_spread_grading_months")); v != "" {
		n, err := strconv.Atoi(v)
		if err != nil || n < 0 {
			return nil, fmt.Errorf("invalid credit_spread_grading_months %q: must be a non-negative integer", v)
		}
		gradingMonths = &n
	}

	req := &jobs.CreateJobRequest{
		RunName:                   r.FormValue("run_name"),
		Owner:                     r.FormValue("owner"),
		ProjectionDate:            r.FormValue("projection_date"),
		ContractFile:              r.FormValue("contract_file"),
		ContractSource:            r.FormValue("contract_source"),
		ContractSnapshot:          r.FormValue("contract_snapshot"),
		ProjectionMonths:          months,
		AssetModel:                r.FormValue("asset_model"),
		HoldingsFile:              r.FormValue("holdings_file"),
		CreditSpreadFile:          r.FormValue("credit_spread_file"),
		CreditSpreadUltimateFile:  r.FormValue("credit_spread_ultimate_file"),
		CreditSpreadGradingMonths: gradingMonths,
		Attribution:               r.FormValue("attribution") == "true",
		JobType:                   r.FormValue("job_type"),
		ScenarioDir:               r.FormValue("scenario_dir"),
	}

	if v := strings.TrimSpace(r.FormValue("max_scenarios")); v != "" {
		n, err := strconv.Atoi(v)
		if err != nil || n <= 0 {
			return nil, fmt.Errorf("invalid max_scenarios %q: must be a positive integer", v)
		}
		req.MaxScenarios = &n
	}

	parseOptionalFloat := func(field string) (*float64, error) {
		v := strings.TrimSpace(r.FormValue(field))
		if v == "" {
			return nil, nil
		}
		f, err := strconv.ParseFloat(v, 64)
		if err != nil || math.IsNaN(f) || math.IsInf(f, 0) {
			return nil, fmt.Errorf("invalid %s %q: must be a finite number", field, v)
		}
		return &f, nil
	}

	var err error
	if req.CreditedRateOverride, err = parseOptionalFloat("credited_rate_override"); err != nil {
		return nil, err
	}
	if req.MortalityMultiplier, err = parseOptionalFloat("mortality_multiplier"); err != nil {
		return nil, err
	}
	if req.LapseScale, err = parseOptionalFloat("lapse_scale"); err != nil {
		return nil, err
	}

	// DIRSA modifier shock on scenario jobs.
	if req.JobType == "scenario" {
		if id := strings.TrimSpace(r.FormValue("rate_shock_id")); id != "" {
			entry := engine.LookupShock(id)
			if entry == nil {
				return nil, fmt.Errorf("unknown rate_shock_id %q", id)
			}
			shock := entry.Shock
			req.RateShock = &shock
		}
	}

	// Direction-change detection (opt-in).
	if r.FormValue("direction_change") == "true" {
		enabled := true
		req.DirectionChangeDetection = &engine.DirectionChangeDetectionSpec{Enabled: &enabled}
	}

	if audit := buildAuditConfig(r); audit != nil {
		req.Audit = audit
	}

	if name := strings.TrimSpace(r.FormValue("projection_assumptions")); name != "" {
		if !projassumptions.ValidateName(dataDir, name) {
			return nil, fmt.Errorf("invalid projection assumptions file: %q. Select a file from the dropdown.", name)
		}
		req.ProjectionAssumptions = projassumptions.EnginePath(name)
	}

	if v := strings.TrimSpace(r.FormValue("outer_loop_bundle")); v != "" {
		req.OuterLoopAssumptionBundle = &v
	}
	for key, vals := range r.Form {
		if !strings.HasPrefix(key, "basis_override[") || !strings.HasSuffix(key, "]") || len(vals) == 0 {
			continue
		}
		bundleID := strings.TrimSpace(vals[0])
		if bundleID == "" {
			continue
		}
		basis := strings.TrimSuffix(strings.TrimPrefix(key, "basis_override["), "]")
		if basis == "" {
			continue
		}
		if req.BasisOverrides == nil {
			req.BasisOverrides = map[string]string{}
		}
		req.BasisOverrides[basis] = bundleID
	}

	req.Tracestore = tracestoreFromForm(r)
	if issues := req.ValidateSettings(); len(issues) > 0 {
		return nil, fmt.Errorf("%s", strings.Join(issues, "; "))
	}
	return req, nil
}

// createJobForm handles POST /jobs (form submission from dashboard).
// Parses form data, creates a job, and returns an HTMX snippet that redirects
// to the job detail page.
func (p *pageHandlers) createJobForm(w http.ResponseWriter, r *http.Request) {
	if err := r.ParseForm(); err != nil {
		jobFormError(w, http.StatusBadRequest, "Bad form data")
		return
	}

	req, err := parseBaseJobForm(r, p.dataDir)
	if err != nil {
		jobFormError(w, http.StatusBadRequest, err.Error())
		return
	}

	if req.Owner == "" || req.ProjectionDate == "" {
		jobFormError(w, http.StatusBadRequest, "Owner and projection date are required.")
		return
	}

	// Validate contract source
	if req.ContractSource == "database" {
		if req.ContractSnapshot == "" {
			jobFormError(w, http.StatusBadRequest, "Database snapshot is required when using database source.")
			return
		}
	} else if req.ContractFile == "" {
		jobFormError(w, http.StatusBadRequest, "Contract file is required when using CSV source.")
		return
	}

	job, err := p.mgr.Enqueue(r.Context(), req)
	if err != nil {
		slog.Error("failed to enqueue job from form", "error", err)
		jobFormError(w, http.StatusInternalServerError, "Failed to create job.")
		return
	}

	// Return HTMX redirect to job detail page
	w.Header().Set("HX-Redirect", fmt.Sprintf("/jobs/%s", job.ID))
	w.WriteHeader(http.StatusCreated)
}

// newRunSetPage renders GET /jobs/new-set. The page reuses the same
// catalog scaffolding as /jobs/new (contracts, holdings, credit spreads,
// scenario directories) so the base-config partial finds the values it
// expects.
func (p *pageHandlers) newRunSetPage(w http.ResponseWriter, r *http.Request) {
	contractFiles := listDataFiles(p.dataDir, "contracts", ".csv")
	holdingsFiles := listHoldingsFiles(p.dataDir)
	creditSpreadFiles := listDataFiles(p.dataDir, "tables/credit_spreads", ".csv")
	scenarioDirs := listScenarioDirs(p.dataDir)

	var contractSnapshots []contractsource.Snapshot
	var contractSourceErr string
	if p.contractSource != nil {
		if !p.contractSource.Available() {
			contractSourceErr = "PostgreSQL contract source unreachable (check DB_HOST / credentials)."
		} else {
			snaps, err := p.contractSource.ListSnapshots(r.Context())
			if err != nil {
				slog.Warn("ListSnapshots failed", "error", err)
				contractSourceErr = fmt.Sprintf("Could not list inforce loads: %v", err)
			} else {
				contractSnapshots = snaps
			}
		}
	}

	projAssumFiles2, err2 := projassumptions.ListFiles(p.dataDir)
	if err2 != nil {
		slog.Warn("failed to list projection-assumptions files", "error", err2)
	}

	data := jobNewData{
		ContractFiles:             contractFiles,
		ContractSnapshots:         contractSnapshots,
		ContractSourceErr:         contractSourceErr,
		HoldingsFiles:             holdingsFiles,
		CreditSpreadFiles:         creditSpreadFiles,
		ScenarioDirs:              scenarioDirs,
		DirsaShockCatalog:         engine.DirsaShockCatalog,
		ProjectionAssumptionFiles: projAssumFiles2,
	}

	renderTemplate(w, p.errWriter, r, jobNewSetTmpl, "layout", "job_new_set.html", data)
}

// createRunSetForm handles POST /jobs/new-set (form submission). Parses the
// multipart form, builds a CreateRunSetRequest from the parallel
// variant_name[]/variant_overrides[] fields plus the base config inputs,
// and dispatches via Manager.EnqueueRunSet. On success redirects (via
// HX-Redirect) to the first child job's detail page, with the run-set ID
// on the query string for a future "part of run-set X" banner.
// parseRunSetForm parses POST /jobs/new-set and POST /jobs/new-set/preview form
// bodies through parseBaseJobForm into a typed CreateRunSetRequest.
func parseRunSetForm(r *http.Request, dataDir string) (*jobs.CreateRunSetRequest, error) {
	if err := r.ParseForm(); err != nil {
		return nil, fmt.Errorf("invalid form data")
	}

	runSetName := strings.TrimSpace(r.FormValue("run_set_name"))
	if runSetName == "" {
		return nil, fmt.Errorf("Run-set name is required.")
	}
	if len(runSetName) > 255 {
		return nil, fmt.Errorf("Run-set name exceeds 255 characters.")
	}

	names := r.Form["variant_name[]"]
	overs := r.Form["variant_overrides[]"]
	if len(names) == 0 {
		return nil, fmt.Errorf("At least one variant is required.")
	}
	if len(names) != len(overs) {
		return nil, fmt.Errorf("Variant name/overrides count mismatch — refresh and re-submit.")
	}
	if len(names) > 5 {
		return nil, fmt.Errorf("Variant cap is 5.")
	}

	base, err := parseBaseJobForm(r, dataDir)
	if err != nil {
		return nil, err
	}

	variants := make([]jobs.VariantSpec, 0, len(names))
	for i := range names {
		vName := strings.TrimSpace(names[i])
		if vName == "" {
			return nil, fmt.Errorf("Variant %d: name is required.", i+1)
		}
		raw := strings.TrimSpace(overs[i])
		var parsed map[string]any
		if raw != "" {
			if err := json.Unmarshal([]byte(raw), &parsed); err != nil {
				return nil, fmt.Errorf("Variant %q: overrides must be valid JSON object — %s", vName, err.Error())
			}
		}
		if parsed == nil {
			parsed = map[string]any{}
		}
		variants = append(variants, jobs.VariantSpec{Name: vName, Overrides: parsed})
	}

	return &jobs.CreateRunSetRequest{
		Name:     runSetName,
		Base:     *base,
		Variants: variants,
	}, nil
}

func (p *pageHandlers) createRunSetForm(w http.ResponseWriter, r *http.Request) {
	req, err := parseRunSetForm(r, p.dataDir)
	if err != nil {
		formError(w, http.StatusBadRequest, err.Error())
		return
	}

	if err := validateRunSetRequest(req); err != nil {
		formError(w, http.StatusBadRequest, err.Error())
		return
	}

	resolved, err := resolveVariants(req)
	if err != nil {
		formError(w, http.StatusUnprocessableEntity, err.Error())
		return
	}

	rs, jobsOut, err := p.mgr.EnqueueRunSet(r.Context(), req.Name, req.Base.Owner, resolved)
	if err != nil {
		slog.Error("failed to enqueue run-set from form", "error", err)
		formError(w, http.StatusInternalServerError, "Failed to create run-set.")
		return
	}

	first := jobsOut[0].ID.String()
	w.Header().Set("HX-Redirect", fmt.Sprintf("/jobs/%s?run_set_id=%s", first, rs.ID))
	w.WriteHeader(http.StatusCreated)
}

// previewRunSetForm handles POST /jobs/new-set/preview — parses form fields
// through the exact same parseRunSetForm + validateRunSetRequest +
// resolveVariants pipeline as createRunSetForm and returns the canonical typed
// CreateRunSetRequest JSON (without persisting anything).
func (p *pageHandlers) previewRunSetForm(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, runSetMaxBodyBytes)
	w.Header().Set("Content-Type", "application/json")

	type previewPayload struct {
		Request *jobs.CreateRunSetRequest `json:"request,omitempty"`
		Error   string                    `json:"error,omitempty"`
	}

	req, err := parseRunSetForm(r, p.dataDir)
	if err != nil {
		w.WriteHeader(http.StatusBadRequest)
		_ = json.NewEncoder(w).Encode(previewPayload{Error: err.Error()})
		return
	}
	if err := validateRunSetRequest(req); err != nil {
		w.WriteHeader(http.StatusBadRequest)
		_ = json.NewEncoder(w).Encode(previewPayload{Request: req, Error: err.Error()})
		return
	}
	if _, err := resolveVariants(req); err != nil {
		w.WriteHeader(http.StatusUnprocessableEntity)
		_ = json.NewEncoder(w).Encode(previewPayload{Request: req, Error: err.Error()})
		return
	}
	w.WriteHeader(http.StatusOK)
	_ = json.NewEncoder(w).Encode(previewPayload{Request: req})
}

// runSetUploadMaxBytes caps the uploaded run-set TOML config. Generous for up
// to maxVariantsPerRunSetUpload (100) variants authored in TOML (~1 KiB each);
// larger uploads are almost certainly a mistake.
const runSetUploadMaxBytes = 2 << 20

// uploadRunSetForm handles POST /jobs/new-set/upload — a TOML config-file
// upload that produces the same run-set as the manual form. It parses the file
// into the standard CreateRunSetRequest and reuses the form path's
// resolveVariants → EnqueueRunSet pipeline; the only differences are the TOML
// front door and the relaxed variant cap (a file is not a hand-edited form).
// On success redirects (HX-Redirect) to the first child job, run-set ID on the
// query string — identical to createRunSetForm.
func (p *pageHandlers) uploadRunSetForm(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, runSetUploadMaxBytes)
	if err := r.ParseMultipartForm(runSetUploadMaxBytes); err != nil {
		formError(w, http.StatusBadRequest, "Could not read upload — file too large or malformed.")
		return
	}

	file, header, err := r.FormFile("config_file")
	if err != nil {
		formError(w, http.StatusBadRequest, "No config file supplied — choose a .toml file.")
		return
	}
	defer file.Close()

	data, err := io.ReadAll(file)
	if err != nil {
		formError(w, http.StatusBadRequest, "Could not read config file.")
		return
	}

	req, err := jobs.ParseRunSetTOML(data)
	if err != nil {
		formError(w, http.StatusBadRequest, fmt.Sprintf("%s: %s", header.Filename, err.Error()))
		return
	}

	if err := validateRunSetRequestWithCap(req, maxVariantsPerRunSetUpload); err != nil {
		formError(w, http.StatusBadRequest, err.Error())
		return
	}

	resolved, err := resolveVariants(req)
	if err != nil {
		formError(w, http.StatusUnprocessableEntity, err.Error())
		return
	}

	rs, jobsOut, err := p.mgr.EnqueueRunSet(r.Context(), req.Name, req.Base.Owner, resolved)
	if err != nil {
		slog.Error("failed to enqueue run-set from upload", "error", err)
		formError(w, http.StatusInternalServerError, "Failed to create run-set.")
		return
	}

	first := jobsOut[0].ID.String()
	w.Header().Set("HX-Redirect", fmt.Sprintf("/jobs/%s?run_set_id=%s", first, rs.ID))
	w.WriteHeader(http.StatusCreated)
}

// parseRunID validates and canonicalizes a run UUID from URL or query params.
func parseRunID(raw string) (uuid.UUID, string, bool) {
	parsed, err := uuid.Parse(strings.TrimSpace(raw))
	if err != nil {
		return uuid.Nil, "", false
	}
	return parsed, parsed.String(), true
}

// tracestoreFromForm maps the "Persist audit detail" checkbox to a tracestore
// policy. The checkbox is rendered checked by default in the shared base-config
// partial, so a normal submit enables detail writes; unchecking it opts out.
// An unchecked checkbox is absent from the POST body, so an empty value means
// "off".
func tracestoreFromForm(r *http.Request) *engine.TracestoreConfig {
	if r.FormValue("write_audit_detail") == "true" {
		return engine.DefaultServerTracestore()
	}
	return engine.DisabledServerTracestore()
}

// formError writes a styled HTML error fragment for HTMX to swap into
// #form-result. Mirrors the createJobForm error pattern.
func formError(w http.ResponseWriter, status int, msg string) {
	w.WriteHeader(status)
	_, _ = fmt.Fprintf(w,
		`<div class="error-box"><strong>Could not create run-set</strong><pre class="error-detail">%s</pre></div>`,
		template.HTMLEscapeString(msg),
	)
}

// buildAuditConfig assembles an engine.AuditConfig from the new-run
// form fields, or returns nil when the user left every audit input
// empty / unchecked. Policy IDs accept comma- or newline-separated
// input (one policy per token, whitespace trimmed). Sample rate is
// clamped to [0, 1] and silently dropped on parse failure — the form
// hint already documents the expected range.
func buildAuditConfig(r *http.Request) *engine.AuditConfig {
	rawPolicyIDs := r.FormValue("audit_policy_ids")
	rawHoldingIDs := r.FormValue("audit_holding_ids")
	rawRate := strings.TrimSpace(r.FormValue("audit_sample_rate"))
	rawSeed := strings.TrimSpace(r.FormValue("audit_sample_seed"))
	captureTrace := r.FormValue("audit_capture_trace") == "true"

	policyIDs := splitAuditIDs(rawPolicyIDs)
	holdingIDs := splitAuditIDs(rawHoldingIDs)
	var rate float64
	if rawRate != "" {
		if v, err := strconv.ParseFloat(rawRate, 64); err == nil && v > 0 {
			if v > 1 {
				v = 1
			}
			rate = v
		}
	}
	var seed uint64
	if rawSeed != "" {
		if v, err := strconv.ParseUint(rawSeed, 10, 64); err == nil {
			seed = v
		}
	}

	if len(policyIDs) == 0 && len(holdingIDs) == 0 && rate == 0 && !captureTrace {
		return nil
	}
	return &engine.AuditConfig{
		PolicyIDs:               policyIDs,
		HoldingIDs:              holdingIDs,
		SampleRate:              rate,
		SampleSeed:              seed,
		CaptureCalculationTrace: captureTrace,
	}
}

// splitAuditIDs accepts comma- or newline-separated ids (policy or
// holding) and returns the trimmed, de-duplicated list. Order is
// preserved by first occurrence so the resulting JSON config reads
// in the same order the user typed. Used for both the Policy IDs
// and Holding IDs textareas on the Audit & Trace form section.
func splitAuditIDs(raw string) []string {
	if strings.TrimSpace(raw) == "" {
		return nil
	}
	splitter := func(r rune) bool { return r == ',' || r == '\n' || r == '\r' }
	seen := make(map[string]struct{})
	var out []string
	for _, tok := range strings.FieldsFunc(raw, splitter) {
		id := strings.TrimSpace(tok)
		if id == "" {
			continue
		}
		if _, dup := seen[id]; dup {
			continue
		}
		seen[id] = struct{}{}
		out = append(out, id)
	}
	return out
}

// listDataFiles returns relative paths of files in dataDir/subdir matching the extension.
func listDataFiles(dataDir, subdir, ext string) []string {
	dir := filepath.Join(dataDir, subdir)
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil
	}

	var files []string
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		if ext != "" && !strings.HasSuffix(e.Name(), ext) {
			continue
		}
		files = append(files, filepath.Join(subdir, e.Name()))
	}
	return files
}

// listScenarioDirs returns scenario subdirectories under dataDir/scenarios that
// look usable to the engine — meaning they contain at least one UST_*.csv file.
// Empty or incomplete directories are skipped so users can't pick them in the
// new-run form and immediately hit a missing-file error.
func listScenarioDirs(dataDir string) []string {
	base := filepath.Join(dataDir, "scenarios")
	entries, err := os.ReadDir(base)
	if err != nil {
		return nil
	}
	var dirs []string
	for _, e := range entries {
		if !e.IsDir() {
			continue
		}
		if !hasTenorFile(filepath.Join(base, e.Name())) {
			continue
		}
		dirs = append(dirs, filepath.Join("scenarios", e.Name()))
	}
	return dirs
}

// hasTenorFile reports whether dir contains at least one UST_*.csv file
// (the AIRG tenor convention the engine expects).
func hasTenorFile(dir string) bool {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return false
	}
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		name := e.Name()
		if strings.HasPrefix(name, "UST_") && strings.HasSuffix(name, ".csv") {
			return true
		}
	}
	return false
}

// listHoldingsFiles returns relative paths of CSVs under dataDir/inforce
// whose first row contains a "cusip" column — the column the engine's
// holdings loader requires. Filters out files in the same directory that
// share the .csv extension but are unrelated (fund_buckets.csv,
// policies.csv, etc.) so users can't pick one in the new-run form and
// immediately fail with a "Required column 'cusip' not found" validation
// error.
func listHoldingsFiles(dataDir string) []string {
	dir := filepath.Join(dataDir, "inforce")
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil
	}
	var files []string
	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".csv") {
			continue
		}
		if !csvHasColumn(filepath.Join(dir, e.Name()), "cusip") {
			continue
		}
		files = append(files, filepath.Join("inforce", e.Name()))
	}
	return files
}

// csvHasColumn reports whether the CSV file at path has a header row with
// the given column name (case-insensitive). Returns false on any I/O or
// parse error — the form filter prefers to drop ambiguous files rather
// than offer them.
func csvHasColumn(path, want string) bool {
	f, err := os.Open(path)
	if err != nil {
		return false
	}
	defer f.Close()
	header, err := csv.NewReader(f).Read()
	if err != nil {
		return false
	}
	want = strings.ToLower(want)
	for _, h := range header {
		if strings.ToLower(strings.TrimSpace(h)) == want {
			return true
		}
	}
	return false
}
