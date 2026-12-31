package web

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"html"
	"log/slog"
	"math"
	"net"
	"net/http"
	"net/url"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/prune"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

type handlers struct {
	store        *jobs.Store
	mgr          *jobs.Manager
	broker       *sse.Broker
	pruner       *prune.Pruner // nil if Postgres or ClickHouse weren't both reachable at startup
	outDir       string
	engineBinary string
	onRunChanged func()
}

const maxJSONBodyBytes = 4 << 20

func writeJSONDecodeError(w http.ResponseWriter, err error) {
	var maxErr *http.MaxBytesError
	if errors.As(err, &maxErr) {
		writeError(w, http.StatusBadRequest, fmt.Sprintf("request body exceeds %d bytes", maxErr.Limit))
		return
	}
	writeError(w, http.StatusBadRequest, "invalid request body: "+err.Error())
}

// writeStoreError maps pgx.ErrNoRows to HTTP 404 and all other database errors
// to HTTP 500 so callers never misclassify DB outages as missing records (or
// missing records as 500s).
func writeStoreError(w http.ResponseWriter, err error, notFoundMsg, internalMsg string) {
	if errors.Is(err, pgx.ErrNoRows) {
		writeError(w, http.StatusNotFound, notFoundMsg)
		return
	}
	writeError(w, http.StatusInternalServerError, internalMsg)
}

// validateWorkerHostname ensures a worker-supplied hostname cannot inject a
// port, path, query, fragment, or userinfo into the metrics scrape URL.
func validateWorkerHostname(host string) error {
	if host == "" {
		return nil
	}
	if strings.TrimSpace(host) != host || strings.ContainsAny(host, "/?#@:% \t\r\n\\") {
		return errors.New("invalid worker hostname")
	}
	u := url.URL{
		Scheme: "http",
		Host:   net.JoinHostPort(host, "9090"),
		Path:   "/metrics",
	}
	if u.Hostname() != host || u.Port() != "9090" {
		return errors.New("invalid worker hostname")
	}
	return nil
}

// createJob handles POST /api/jobs.
// Creates a job and enqueues it for execution via the Manager.
func (h *handlers) createJob(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, maxJSONBodyBytes)

	var req jobs.CreateJobRequest
	// Strict decode: an unknown key would otherwise be dropped silently and
	// the engine would run without it (the config-drift failure mode the
	// golden round-trip test pins). Stored-blob re-reads stay lenient.
	dec := json.NewDecoder(r.Body)
	dec.DisallowUnknownFields()
	if err := dec.Decode(&req); err != nil {
		writeJSONDecodeError(w, err)
		return
	}

	// Validate required fields
	if req.Owner == "" {
		writeError(w, http.StatusBadRequest, "owner is required")
		return
	}
	if req.ProjectionDate == "" {
		writeError(w, http.StatusBadRequest, "projection_date is required")
		return
	}
	if req.ContractFile == "" {
		writeError(w, http.StatusBadRequest, "contract_file is required")
		return
	}
	if issues := req.ValidateSettings(); len(issues) > 0 {
		writeError(w, http.StatusBadRequest, strings.Join(issues, "; "))
		return
	}

	job, err := h.mgr.Enqueue(r.Context(), &req)
	if err != nil {
		slog.Error("failed to enqueue job", "error", err)
		writeError(w, http.StatusInternalServerError, "failed to create job")
		return
	}

	resp := jobs.CreateJobResponse{
		ID:                    job.ID,
		Status:                job.Status,
		ControlCatalogVersion: job.ControlCatalogVersion,
		CreatedAt:             job.CreatedAt,
	}

	w.WriteHeader(http.StatusCreated)
	_ = json.NewEncoder(w).Encode(resp)
}

// resubmitJob creates a new job by cloning the run config of an existing job.
func (h *handlers) resubmitJob(w http.ResponseWriter, r *http.Request) {
	id, err := uuid.Parse(chi.URLParam(r, "id"))
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}

	original, err := h.store.GetJob(r.Context(), id)
	if err != nil {
		if !errors.Is(err, pgx.ErrNoRows) {
			slog.Error("failed to get job for resubmit", "id", id, "error", err)
		}
		writeStoreError(w, err, "job not found", "failed to load job")
		return
	}

	if issues := engine.InspectStoredRunConfig(original.RunConfig); len(issues) > 0 {
		writeError(w, http.StatusUnprocessableEntity, "stored job contains irreproducible settings: "+strings.Join(issues, "; "))
		return
	}

	var req jobs.CreateJobRequest
	if err := json.Unmarshal(original.RunConfig, &req); err != nil {
		writeError(w, http.StatusInternalServerError, "failed to parse original run config")
		return
	}

	// Strip any existing "(N)" suffix and increment the revision number.
	// Original submission is implicitly (0), first resubmit becomes (1), etc.
	baseName := req.RunName
	revision := 1
	if baseName == "" {
		baseName = id.String()[:8]
	}
	// Match trailing " (N)" pattern
	if idx := strings.LastIndex(baseName, " ("); idx >= 0 && strings.HasSuffix(baseName, ")") {
		numStr := baseName[idx+2 : len(baseName)-1]
		if n, err := strconv.Atoi(numStr); err == nil {
			revision = n + 1
			baseName = baseName[:idx]
		}
	}
	req.RunName = fmt.Sprintf("%s (%d)", baseName, revision)

	job, err := h.mgr.Enqueue(r.Context(), &req)
	if err != nil {
		slog.Error("failed to enqueue resubmitted job", "error", err, "original_id", id)
		writeError(w, http.StatusInternalServerError, "failed to create job")
		return
	}

	// HTMX redirect to the new job's detail page while also returning the new
	// job envelope for API callers (#631 CTL-01 REQ-502).
	w.Header().Set("HX-Redirect", "/jobs/"+job.ID.String())
	w.WriteHeader(http.StatusOK)
	_ = json.NewEncoder(w).Encode(jobs.CreateJobResponse{
		ID:                    job.ID,
		Status:                job.Status,
		ControlCatalogVersion: job.ControlCatalogVersion,
		CreatedAt:             job.CreatedAt,
	})
}

const (
	defaultListJobsLimit = 50
	maxListJobsLimit     = 500
)

func parseListJobsLimit(limitStr string) int {
	limit := defaultListJobsLimit
	if limitStr != "" {
		if n, err := strconv.Atoi(limitStr); err == nil && n > 0 {
			limit = n
		}
	}
	if limit > maxListJobsLimit {
		limit = maxListJobsLimit
	}
	return limit
}

// listJobs handles GET /api/jobs.
func (h *handlers) listJobs(w http.ResponseWriter, r *http.Request) {
	status := r.URL.Query().Get("status")
	owner := r.URL.Query().Get("owner")
	limit := parseListJobsLimit(r.URL.Query().Get("limit"))

	jobList, err := h.store.ListJobs(r.Context(), status, owner, limit)
	if err != nil {
		slog.Error("failed to list jobs", "error", err)
		writeError(w, http.StatusInternalServerError, "failed to list jobs")
		return
	}
	for i := range jobList {
		jobList[i].ApplyLegacyAssuranceState()
	}

	resp := jobs.JobListResponse{Jobs: jobList}
	_ = json.NewEncoder(w).Encode(resp)
}

// getJob handles GET /api/jobs/{id}.
func (h *handlers) getJob(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	id, err := uuid.Parse(idStr)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}

	job, err := h.store.GetJob(r.Context(), id)
	if err != nil {
		if !errors.Is(err, pgx.ErrNoRows) {
			slog.Error("failed to get job", "id", id, "error", err)
		}
		writeStoreError(w, err, "job not found", "failed to load job")
		return
	}

	job.IrreproducibleSettings = engine.InspectStoredRunConfig(job.RunConfig)
	if attempts, aErr := h.store.ListControlAttempts(r.Context(), id); aErr != nil {
		slog.Warn("failed to load job control attempts", "id", id, "error", aErr)
	} else {
		job.ControlAttempts = attempts
	}
	runsDir := ""
	if h.outDir != "" {
		runsDir = filepath.Join(h.outDir, "runs")
	}
	job.EnrichAssurance(r.Context(), runsDir, h.engineBinary)
	_ = json.NewEncoder(w).Encode(job)
}

// cancelJob handles POST /api/jobs/{id}/cancel.
func (h *handlers) cancelJob(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	id, err := uuid.Parse(idStr)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}

	if err := h.mgr.Cancel(r.Context(), id); err != nil {
		slog.Error("failed to cancel job", "id", id, "error", err)
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	_ = json.NewEncoder(w).Encode(map[string]string{"status": "cancelling"})
}

// setJobPreserve handles POST /api/jobs/{id}/preserve.
//
// Body: {"preserve": true|false}
//
// Marks the job as preserved (or un-preserved). Preserved jobs are
// excluded from automatic pruning sweeps regardless of their age.
func (h *handlers) setJobPreserve(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	id, err := uuid.Parse(idStr)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}
	r.Body = http.MaxBytesReader(w, r.Body, maxJSONBodyBytes)

	var body struct {
		Preserve bool `json:"preserve"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSONDecodeError(w, err)
		return
	}
	if err := h.store.SetPreserveResults(r.Context(), id, body.Preserve); err != nil {
		if !errors.Is(err, pgx.ErrNoRows) {
			slog.Error("failed to set preserve_results", "id", id, "error", err)
		}
		writeStoreError(w, err, "job not found", "failed to update preserve_results")
		return
	}
	_ = json.NewEncoder(w).Encode(map[string]any{
		"id":       id,
		"preserve": body.Preserve,
	})
}

// deleteJob handles POST /api/jobs/{id}/delete.
//
// Drops the run's ClickHouse partitions, removes the Postgres job row
// (and any aggregated transactions / journal entries), and unlinks the
// manifest file. Refuses to delete jobs that are still running or
// queued — cancel them first.
//
// Returns 503 if the server was started without a Pruner (e.g., the
// ClickHouse connection was unreachable at startup; in that mode we
// can't guarantee a clean delete and would rather refuse than leave
// orphaned CH partitions for the operator to clean up by hand).
func (h *handlers) deleteJob(w http.ResponseWriter, r *http.Request) {
	if h.pruner == nil {
		writeError(w, http.StatusServiceUnavailable, "delete unavailable: pruner not configured (check ClickHouse connectivity at server startup)")
		return
	}
	idStr := chi.URLParam(r, "id")
	id, err := uuid.Parse(idStr)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}
	runID, err := h.pruner.DeleteJob(r.Context(), id)
	if err != nil {
		slog.Error("failed to delete job", "id", id, "error", err)
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if runID != nil {
		dashboardFanCache.deleteRun(runID.String())
	}
	if h.onRunChanged != nil {
		h.onRunChanged()
	}
	// HTMX clients (the delete button on the job detail page) get
	// redirected to /runs because the page they're on no longer exists.
	if r.Header.Get("HX-Request") == "true" {
		w.Header().Set("HX-Redirect", "/runs")
	}
	resp := map[string]any{"id": id, "status": "deleted"}
	if runID != nil {
		resp["run_id"] = runID
	}
	_ = json.NewEncoder(w).Encode(resp)
}

// createSensitivities handles POST /api/jobs/{id}/sensitivities.
//
// Forks a completed scenario-type parent job into one child job per
// selected shock. Each child inherits the parent's full run config
// (contracts, products, assumptions, holdings, credit spreads, etc.)
// and has its RateShock field set to the chosen catalog shock. Children
// are dispatched through the normal worker pool with parent_job_id
// pointing back at the parent so the parent's detail page can group
// them.
//
// Accepts two content types:
//   - application/x-www-form-urlencoded (from the HTMX form on the job
//     detail page): comma-separated shock_ids field or repeated shock_ids
//   - application/json (for API callers): {"shocks": ["id1", "id2"]}
//
// Returns an HTML snippet on success for HTMX to swap in; returns a
// JSON error response on failure so both HTMX and API callers see
// something reasonable.
func (h *handlers) createSensitivities(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	parentID, err := uuid.Parse(idStr)
	if err != nil {
		sensitivityError(w, http.StatusBadRequest, "invalid parent job ID")
		return
	}

	r.Body = http.MaxBytesReader(w, r.Body, maxJSONBodyBytes)

	// Parse the selected shock IDs from either form or JSON body.
	var shockIDs []string
	ct := r.Header.Get("Content-Type")
	if strings.HasPrefix(ct, "application/json") {
		var body struct {
			Shocks []string `json:"shocks"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			var maxErr *http.MaxBytesError
			if errors.As(err, &maxErr) {
				sensitivityError(w, http.StatusBadRequest, fmt.Sprintf("request body exceeds %d bytes", maxErr.Limit))
				return
			}
			sensitivityError(w, http.StatusBadRequest, "invalid JSON body: "+err.Error())
			return
		}
		shockIDs = body.Shocks
	} else {
		if err := r.ParseForm(); err != nil {
			var maxErr *http.MaxBytesError
			if errors.As(err, &maxErr) {
				sensitivityError(w, http.StatusBadRequest, fmt.Sprintf("request body exceeds %d bytes", maxErr.Limit))
				return
			}
			sensitivityError(w, http.StatusBadRequest, "invalid form body")
			return
		}
		shockIDs = r.Form["shock_ids"]
	}

	if len(shockIDs) == 0 {
		sensitivityError(w, http.StatusBadRequest, "no shocks selected")
		return
	}

	// Load the parent and validate it.
	parent, err := h.store.GetJob(r.Context(), parentID)
	if err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			sensitivityError(w, http.StatusNotFound, "parent job not found")
			return
		}
		slog.Error("failed to load parent job for sensitivities", "parent_id", parentID, "error", err)
		sensitivityError(w, http.StatusInternalServerError, "failed to load parent job")
		return
	}
	if parent.Status != jobs.StatusCompleted {
		sensitivityError(w, http.StatusBadRequest,
			"parent job has not completed (status: "+string(parent.Status)+")")
		return
	}
	// Unmarshal the parent's stored config to check its job type and fork it.
	var parentReq jobs.CreateJobRequest
	if err := json.Unmarshal(parent.RunConfig, &parentReq); err != nil {
		sensitivityError(w, http.StatusInternalServerError,
			"cannot decode parent run config: "+err.Error())
		return
	}
	if parentReq.JobType != "scenario" {
		sensitivityError(w, http.StatusBadRequest,
			"sensitivities require a scenario-type parent (parent is "+parentReq.JobType+")")
		return
	}

	parentName := "Run"
	if parentReq.RunName != "" {
		parentName = parentReq.RunName
	}

	// Fork one child per selected shock.
	type childResult struct {
		ID    uuid.UUID
		Label string
	}
	var children []childResult
	var skipped []string
	for _, sid := range shockIDs {
		entry := engine.LookupShock(sid)
		if entry == nil {
			skipped = append(skipped, sid)
			continue
		}

		child := parentReq // value copy is intentional — we rewrite the rate_shock and run_name
		shock := entry.Shock
		child.RateShock = &shock
		child.RunName = parentName + " · " + entry.Label

		job, err := h.mgr.EnqueueChild(r.Context(), &child, parentID)
		if err != nil {
			slog.Error("failed to enqueue sensitivity child", "parent", parentID, "shock", sid, "error", err)
			sensitivityError(w, http.StatusInternalServerError,
				"failed to create child job: "+err.Error())
			return
		}
		children = append(children, childResult{ID: job.ID, Label: entry.Label})
	}

	if len(children) == 0 {
		sensitivityError(w, http.StatusBadRequest, "no valid shocks selected")
		return
	}

	// Render the HTMX snippet that replaces the form.
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	var b strings.Builder
	fmt.Fprintf(&b, `<div class="verify-pass" style="padding:1rem 1.25rem">`)
	fmt.Fprintf(&b, `<strong class="small-caps">%d sensitivity %s queued</strong>`,
		len(children),
		pluralize(len(children), "run", "runs"),
	)
	fmt.Fprintf(&b, `<ul style="margin:0.75rem 0 0 1rem; list-style:none; padding:0;">`)
	for _, c := range children {
		fmt.Fprintf(&b,
			`<li style="margin-bottom:0.35rem;"><a href="/jobs/%s">%s</a> <span class="muted mono" style="font-size:0.75rem;">%s</span></li>`,
			c.ID.String(),
			html.EscapeString(c.Label),
			c.ID.String()[:8],
		)
	}
	fmt.Fprintf(&b, `</ul>`)
	if len(skipped) > 0 {
		fmt.Fprintf(&b, `<p class="muted" style="margin-top:0.75rem; font-size:0.8rem;">Skipped unknown shock IDs: %s</p>`,
			html.EscapeString(strings.Join(skipped, ", ")))
	}
	fmt.Fprintf(&b, `<p class="muted" style="margin-top:0.75rem; font-size:0.8rem;"><em>Refresh this page to see child runs in the Child runs section below.</em></p>`)
	fmt.Fprintf(&b, `</div>`)
	_, _ = w.Write([]byte(b.String()))
}

// sensitivityError renders a styled error box (HTML) so HTMX can swap it in
// place of the form, and writes the status code.
func sensitivityError(w http.ResponseWriter, status int, msg string) {
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.WriteHeader(status)
	_, _ = fmt.Fprintf(w, `<div class="error-box"><strong>Could not queue sensitivities</strong><pre class="error-detail">%s</pre></div>`, html.EscapeString(msg))
}

func pluralize(n int, singular, plural string) string {
	if n == 1 {
		return singular
	}
	return plural
}

// jobEvents handles GET /api/jobs/{id}/events (SSE).
// Streams progress events for a job in real-time.
//
// Race-recovery: a fast run can finish in 1–2 seconds — faster than
// the browser takes to navigate from the submit page to the detail
// page and establish the SSE connection. If the worker's
// `run_completed` event was already published to the (now empty)
// broker entry by the time we get here, the browser would wait
// forever for a terminal event that never arrives. To converge,
// after subscribing we check the DB state; if the job is already
// terminal, we synthesize the appropriate terminal events from the
// stored Job and close the connection. Browser then sees the same
// status update it would have seen in the live path.
func (h *handlers) jobEvents(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	id, err := uuid.Parse(idStr)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}

	// Check that we can flush (required for SSE)
	flusher, ok := w.(http.Flusher)
	if !ok {
		writeError(w, http.StatusInternalServerError, "streaming not supported")
		return
	}

	rc := http.NewResponseController(w)
	_ = rc.SetWriteDeadline(time.Time{})

	// Set SSE headers
	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("Cache-Control", "no-cache")
	w.Header().Set("Connection", "keep-alive")
	w.Header().Set("X-Accel-Buffering", "no") // disable nginx buffering
	w.WriteHeader(http.StatusOK)
	flusher.Flush()

	// Subscribe to events for this job
	sub := h.broker.Subscribe(idStr)
	defer h.broker.Unsubscribe(idStr, sub)

	ctx := r.Context()

	// Race-recovery: if the job already terminated before this SSE
	// connection established, the worker's terminal event was
	// published to a now-empty broker entry. Synthesize the matching
	// terminal events from the DB so the browser converges to the
	// real status.
	if h.store != nil {
		if job, err := h.store.GetJob(ctx, id); err == nil && job != nil {
			if synthesizeTerminalEvents(w, flusher, job) {
				return
			}
		}
	}

	keepalive := time.NewTicker(15 * time.Second)
	defer keepalive.Stop()

	for {
		select {
		case <-ctx.Done():
			// Client disconnected
			slog.Debug("SSE client disconnected", "job_id", idStr)
			return

		case <-keepalive.C:
			_, _ = fmt.Fprintf(w, ": keepalive\n\n")
			flusher.Flush()

		case ev, ok := <-sub.Ch():
			if !ok {
				// Channel closed (job completed/failed/cancelled)
				// Send a final "done" comment so the client knows to stop
				_, _ = fmt.Fprintf(w, ": stream closed\n\n")
				flusher.Flush()
				return
			}

			// Write SSE format: "event: <name>\ndata: <json>\n\n"
			if ev.Name != "" {
				_, _ = fmt.Fprintf(w, "event: %s\n", ev.Name)
			}
			_, _ = fmt.Fprintf(w, "data: %s\n\n", ev.Data)
			flusher.Flush()
		}
	}
}

// synthesizeTerminalEvents writes terminal SSE events for an
// already-terminated job and returns true. For active jobs it
// returns false (caller continues to the normal event loop).
//
// The synthesized events match the shape HandleRemoteCompletion
// publishes during the live path:
//   - completed → "run_completed" (with run summary fields) + "completed"
//   - failed    → "run_failed" (with error) + "failed"
//   - cancelled → "cancelled"
//
// Browser-side handlers use the data-bearing event for the metric
// updates and the closing event to close the EventSource.
func synthesizeTerminalEvents(w http.ResponseWriter, flusher http.Flusher, job *jobs.Job) bool {
	switch job.Status {
	case jobs.StatusCompleted:
		runID := ""
		if job.RunID != nil {
			runID = job.RunID.String()
		}
		manifest := ""
		if job.ManifestPath != nil {
			manifest = *job.ManifestPath
		}
		runCompleted, _ := json.Marshal(map[string]any{
			"type":                "run_completed",
			"run_id":              runID,
			"status":              "completed",
			"total_policies":      derefIntZero(job.PoliciesTotal),
			"successful_policies": derefIntZero(job.SuccessfulPolicies),
			"failed_policies":     derefIntZero(job.FailedPolicies),
			"blocks_processed":    derefIntZero(job.BlocksTotal),
			"total_transactions":  derefInt64Zero(job.TotalTransactions),
			"elapsed_ms":          derefInt64Zero(job.ElapsedMs),
			"manifest_path":       manifest,
		})
		completed, _ := json.Marshal(map[string]any{"status": "completed"})
		fmt.Fprintf(w, "event: run_completed\ndata: %s\n\n", runCompleted)
		fmt.Fprintf(w, "event: completed\ndata: %s\n\n", completed)
		flusher.Flush()
		return true

	case jobs.StatusFailed:
		errMsg := ""
		if job.ErrorMessage != nil {
			errMsg = *job.ErrorMessage
		}
		runFailed, _ := json.Marshal(map[string]any{
			"type":  "run_failed",
			"error": errMsg,
		})
		failed, _ := json.Marshal(map[string]any{
			"status": "failed",
			"error":  errMsg,
		})
		fmt.Fprintf(w, "event: run_failed\ndata: %s\n\n", runFailed)
		fmt.Fprintf(w, "event: failed\ndata: %s\n\n", failed)
		flusher.Flush()
		return true

	case jobs.StatusCancelled:
		cancelled, _ := json.Marshal(map[string]any{"status": "cancelled"})
		fmt.Fprintf(w, "event: cancelled\ndata: %s\n\n", cancelled)
		flusher.Flush()
		return true
	}
	return false
}

// derefInt64Zero returns the pointee or 0 if nil. (`derefIntZero`
// is defined in pages.go for the existing template helpers.)
func derefInt64Zero(p *int64) int64 {
	if p == nil {
		return 0
	}
	return *p
}

// jobLiveResults handles GET /api/jobs/{id}/live-results.
// Returns cached block-month results for a running job.
// Optional query param: ?block=<block_id> to filter to one block.
func (h *handlers) jobLiveResults(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	if _, err := uuid.Parse(idStr); err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}

	blockFilter := r.URL.Query().Get("block")

	if blockFilter != "" {
		results := h.mgr.ResultCache.GetBlock(idStr, blockFilter)
		if results == nil {
			results = []*jobs.BlockMonthResultEntry{}
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"job_id":       idStr,
			"block_id":     blockFilter,
			"latest_month": h.mgr.ResultCache.LatestMonth(idStr),
			"results":      results,
		})
		return
	}

	results := h.mgr.ResultCache.GetJob(idStr)
	if results == nil {
		results = map[string][]*jobs.BlockMonthResultEntry{}
	}
	_ = json.NewEncoder(w).Encode(map[string]any{
		"job_id":       idStr,
		"latest_month": h.mgr.ResultCache.LatestMonth(idStr),
		"blocks":       results,
	})
}

// workerMetrics proxies GET /api/workers/{id}/metrics to the worker's Prometheus endpoint.
func (h *handlers) workerMetrics(w http.ResponseWriter, r *http.Request) {
	id, err := uuid.Parse(chi.URLParam(r, "id"))
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid worker ID")
		return
	}

	worker, err := h.store.GetWorker(r.Context(), id)
	if err != nil {
		if !errors.Is(err, pgx.ErrNoRows) {
			slog.Error("failed to get worker for metrics", "worker_id", id, "error", err)
		}
		writeStoreError(w, err, "worker not found", "failed to load worker")
		return
	}
	if worker == nil {
		writeError(w, http.StatusNotFound, "worker not found")
		return
	}

	if worker.Hostname == nil || *worker.Hostname == "" || validateWorkerHostname(*worker.Hostname) != nil {
		w.Header().Set("Content-Type", "text/html")
		_, _ = w.Write([]byte(`<span class="muted">metrics unavailable</span>`))
		return
	}

	// Try the worker's metrics endpoint with a short timeout.
	// Go workers (rips-worker) don't serve metrics, only Rust reserve
	// workers (rips-engine serve-worker) do — keep the timeout low
	// so the UI doesn't stall on unresponsive endpoints.
	metricsURL := (&url.URL{
		Scheme: "http",
		Host:   net.JoinHostPort(*worker.Hostname, "9090"),
		Path:   "/metrics",
	}).String()
	client := &http.Client{Timeout: 500 * time.Millisecond}
	metrics, err := fetchWorkerMetrics(r.Context(), client, metricsURL)
	if err != nil {
		slog.Debug("worker metrics scrape unavailable", "worker_id", id, "error", err)
		// Return unavailable placeholder rather than misleading zeros.
		w.Header().Set("Content-Type", "text/html")
		_, _ = w.Write([]byte(`<span class="muted">metrics unavailable</span>`))
		return
	}

	// Return as an HTMX-friendly HTML fragment
	w.Header().Set("Content-Type", "text/html")
	batches := metrics["rips_batches_processed"]
	policies := metrics["rips_policies_processed"]
	gpuBatches := metrics["rips_gpu_batches"]
	active := metrics["rips_active_batches"]

	html := fmt.Sprintf(
		`<span class="mono">%s batches</span> &middot; <span class="mono">%s policies</span>`,
		formatMetric(batches), formatMetric(policies),
	)
	if gpuBatches > 0 {
		html += fmt.Sprintf(` &middot; <span class="gpu-badge">GPU: %s</span>`, formatMetric(gpuBatches))
	}
	if active > 0 {
		html += fmt.Sprintf(` &middot; <span>%d active</span>`, int(active))
	}
	_, _ = w.Write([]byte(html))
}

// fetchWorkerMetrics scrapes a worker's Prometheus text metrics endpoint,
// failing loudly on non-200 HTTP responses or stream read/scanner errors.
func fetchWorkerMetrics(ctx context.Context, client *http.Client, metricsURL string) (map[string]float64, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, metricsURL, nil)
	if err != nil {
		return nil, fmt.Errorf("create metrics request: %w", err)
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("scrape metrics: %w", err)
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("metrics endpoint returned HTTP %d", resp.StatusCode)
	}

	metrics := make(map[string]float64)
	scanner := bufio.NewScanner(resp.Body)
	for scanner.Scan() {
		line := scanner.Text()
		if strings.HasPrefix(line, "#") || line == "" {
			continue
		}
		parts := strings.Fields(line)
		if len(parts) >= 2 {
			if val, parseErr := strconv.ParseFloat(parts[1], 64); parseErr == nil && !math.IsNaN(val) && !math.IsInf(val, 0) {
				metrics[parts[0]] = val
			}
		}
	}
	if err := scanner.Err(); err != nil {
		return nil, fmt.Errorf("read metrics body: %w", err)
	}
	return metrics, nil
}

func formatMetric(v float64) string {
	if v >= 1e6 {
		return fmt.Sprintf("%.1fM", v/1e6)
	}
	if v >= 1e3 {
		return fmt.Sprintf("%.1fK", v/1e3)
	}
	return fmt.Sprintf("%.0f", v)
}

// writeError writes a JSON error response.
func writeError(w http.ResponseWriter, status int, msg string) {
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(map[string]string{"error": msg})
}
