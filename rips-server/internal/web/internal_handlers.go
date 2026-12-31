package web

import (
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"mime"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/data"
	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

type remoteProgressHandler interface {
	HandleRemoteProgressForAttempt(ctx context.Context, jobID uuid.UUID, attemptID *uuid.UUID, events []*engine.ProgressEvent) error
	IsJobCancelled(ctx context.Context, jobID uuid.UUID) (bool, error)
}

// internalHandlers serves the /api/internal/* endpoints used by remote workers.
type internalHandlers struct {
	store           *jobs.Store
	mgr             *jobs.Manager
	progressHandler remoteProgressHandler
	bundler         *data.Bundler
	apiKey          string
	outDir          string
	errWriter       *ledger.ErrorWriter
	onRunChanged    func()
}

// requireAPIKey is middleware that checks the Bearer token.
func (h *internalHandlers) requireAPIKey(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if h.apiKey == "" {
			// No key configured — allow all (development mode)
			next.ServeHTTP(w, r)
			return
		}

		token := r.Header.Get("Authorization")
		expected := "Bearer " + h.apiKey
		if subtle.ConstantTimeCompare([]byte(token), []byte(expected)) != 1 {
			writeError(w, http.StatusUnauthorized, "invalid or missing API key")
			return
		}
		next.ServeHTTP(w, r)
	})
}

// registerWorker handles POST /api/internal/workers/register.
func (h *internalHandlers) registerWorker(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, maxJSONBodyBytes)

	var worker jobs.Worker
	if err := json.NewDecoder(r.Body).Decode(&worker); err != nil {
		writeJSONDecodeError(w, err)
		return
	}

	if worker.ID == uuid.Nil {
		writeError(w, http.StatusBadRequest, "worker id is required")
		return
	}
	if worker.Name == "" {
		writeError(w, http.StatusBadRequest, "worker name is required")
		return
	}
	if worker.Hostname != nil {
		if err := validateWorkerHostname(*worker.Hostname); err != nil {
			writeError(w, http.StatusBadRequest, err.Error())
			return
		}
	}

	if err := h.store.RegisterWorker(r.Context(), &worker); err != nil {
		slog.Error("failed to register worker", "error", err)
		// REQ-022: write system_errors for worker registration failures.
		h.errWriter.WriteSystemError(r.Context(), ledger.SystemErrorRow{
			OccurredAt: time.Now().UTC(),
			Source:     ledger.SysErrSrcWorkerReg,
			Severity:   ledger.SeverityError,
			Component:  ledger.CompWeb,
			Message:    "worker registration failed",
			Details:    ledger.RunErrorDetails(map[string]any{"worker_id": worker.ID.String(), "worker_name": worker.Name, "error": err.Error()}),
		})
		writeError(w, http.StatusInternalServerError, "failed to register worker")
		return
	}

	slog.Info("worker registered", "worker_id", worker.ID, "name", worker.Name,
		"os", worker.OS, "arch", worker.Arch, "capacity", worker.Capacity)

	w.WriteHeader(http.StatusOK)
	_ = json.NewEncoder(w).Encode(map[string]string{"status": "registered"})
}

// maxProgressBodyBytes caps POST /api/internal/jobs/{id}/progress payloads
// (batches of block_month_result events can reach several megabytes on large
// multi-block runs).
const maxProgressBodyBytes = 16 << 20

// heartbeatWorker handles PUT /api/internal/workers/{id}/heartbeat.
func (h *internalHandlers) heartbeatWorker(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	id, err := uuid.Parse(idStr)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid worker ID")
		return
	}

	r.Body = http.MaxBytesReader(w, r.Body, maxJSONBodyBytes)

	var body struct {
		ActiveJobs int `json:"active_jobs"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSONDecodeError(w, err)
		return
	}

	if err := h.store.HeartbeatWorker(r.Context(), id, body.ActiveJobs); err != nil {
		slog.Error("heartbeat failed", "worker_id", id, "error", err)
		writeError(w, http.StatusInternalServerError, "heartbeat failed")
		return
	}

	w.WriteHeader(http.StatusOK)
	_ = json.NewEncoder(w).Encode(map[string]string{"status": "ok"})
}

// claimJob handles POST /api/internal/jobs/claim.
//
// In worker_mode=local the manager rejects all claims with 204 even
// when there are queued jobs — the local pool has exclusive ownership.
// Otherwise both the local pool and a remote worker would race to run
// the same job, producing duplicate engine runs and spurious "Run
// failed" UI events when one of the engines fails.
func (h *internalHandlers) claimJob(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, maxJSONBodyBytes)

	if h.mgr == nil || !h.mgr.AcceptsRemoteWorkers() {
		w.WriteHeader(http.StatusNoContent)
		return
	}

	var body struct {
		WorkerID uuid.UUID `json:"worker_id"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeJSONDecodeError(w, err)
		return
	}

	if body.WorkerID == uuid.Nil {
		writeError(w, http.StatusBadRequest, "worker_id is required")
		return
	}

	var (
		job *jobs.Job
		err error
	)
	if h.store != nil {
		job, err = h.store.ClaimJob(r.Context(), body.WorkerID)
	} else {
		job, err = h.mgr.ClaimRemoteJob(r.Context(), body.WorkerID)
	}
	if err != nil {
		slog.Error("claim job failed", "error", err)
		writeError(w, http.StatusInternalServerError, "failed to claim job")
		return
	}

	if job == nil {
		w.WriteHeader(http.StatusNoContent)
		return
	}

	slog.Info("job claimed by worker", "job_id", job.ID, "worker_id", body.WorkerID)
	_ = json.NewEncoder(w).Encode(job)
}

// HeaderAttemptID carries the claimed execution attempt UUID echoed by remote
// workers on progress and terminal POSTs for stale-worker fencing (#848).
const HeaderAttemptID = "X-Rips-Attempt-ID"

// postProgress handles POST /api/internal/jobs/{id}/progress.
// Receives a batch of progress events from a remote worker.
// Returns 409 Conflict if the job has been cancelled or the attempt is stale,
// and 503 Service Unavailable if persistence fails so the worker retries.
func (h *internalHandlers) postProgress(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	jobID, err := uuid.Parse(idStr)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}

	rawAtt := strings.TrimSpace(r.Header.Get(HeaderAttemptID))
	if rawAtt == "" {
		writeError(w, http.StatusBadRequest, "missing "+HeaderAttemptID+" header")
		return
	}
	parsed, pErr := uuid.Parse(rawAtt)
	if pErr != nil || parsed == uuid.Nil {
		writeError(w, http.StatusBadRequest, "invalid "+HeaderAttemptID+" header")
		return
	}
	attemptID := &parsed

	r.Body = http.MaxBytesReader(w, r.Body, maxProgressBodyBytes)

	var events []engine.ProgressEvent
	if err := json.NewDecoder(r.Body).Decode(&events); err != nil {
		writeJSONDecodeError(w, err)
		return
	}

	ctx := r.Context()

	ph := h.progressHandler
	if ph == nil && h.mgr != nil {
		ph = h.mgr
	}
	if ph != nil {
		ptrs := make([]*engine.ProgressEvent, len(events))
		for i := range events {
			ptrs[i] = &events[i]
		}
		if err := ph.HandleRemoteProgressForAttempt(ctx, jobID, attemptID, ptrs); err != nil {
			if errors.Is(err, jobs.ErrInvalidProgressBatch) {
				writeError(w, http.StatusBadRequest, err.Error())
				return
			}
			if errors.Is(err, jobs.ErrJobCancelled) {
				w.WriteHeader(http.StatusConflict)
				_ = json.NewEncoder(w).Encode(map[string]bool{"cancel": true})
				return
			}
			if errors.Is(err, jobs.ErrStaleAttempt) {
				w.WriteHeader(http.StatusConflict)
				_ = json.NewEncoder(w).Encode(map[string]bool{"cancel": true, "stale_attempt": true})
				return
			}
			slog.Error("failed to persist remote job progress", "job_id", jobID, "error", err)
			writeError(w, http.StatusServiceUnavailable, "failed to persist job progress")
			return
		}
	}

	// Check if job is cancelled
	var cancelled bool
	if h.store != nil {
		cancelled, err = h.store.IsJobCancelled(ctx, jobID)
	} else if ph != nil {
		cancelled, err = ph.IsJobCancelled(ctx, jobID)
	}
	if err != nil {
		slog.Error("check cancelled failed", "job_id", jobID, "error", err)
		writeError(w, http.StatusServiceUnavailable, "failed to verify job status")
		return
	}

	if cancelled {
		w.WriteHeader(http.StatusConflict)
		_ = json.NewEncoder(w).Encode(map[string]bool{"cancel": true})
		return
	}

	w.WriteHeader(http.StatusOK)
	_ = json.NewEncoder(w).Encode(map[string]string{"status": "ok"})
}

// validateUploadRelPath validates a relative upload path from a remote worker.
// Permits top-level run artifacts ({run_id}.json, {run_id}_monthly.json,
// {run_id}_panic.json) and single-level trace files ({run_id}_trace/<file>),
// strictly rejecting path traversal (..), leading/trailing slashes, backslashes,
// or arbitrary/deeper subdirectories.
func validateUploadRelPath(relPath string) (string, error) {
	if relPath == "" {
		return "", fmt.Errorf("empty upload filename")
	}
	if strings.ContainsRune(relPath, 0) {
		return "", fmt.Errorf("null byte in upload path")
	}
	if strings.Contains(relPath, `\`) {
		return "", fmt.Errorf("backslash not allowed in upload path %q", relPath)
	}
	if strings.HasPrefix(relPath, "/") || strings.HasSuffix(relPath, "/") {
		return "", fmt.Errorf("leading or trailing slash not allowed in upload path %q", relPath)
	}
	if strings.Contains(relPath, "..") {
		return "", fmt.Errorf("path traversal not allowed in upload path %q", relPath)
	}

	parts := strings.Split(relPath, "/")
	switch len(parts) {
	case 1:
		name := parts[0]
		if name == "" || name == "." || name == ".." || filepath.Base(name) != name {
			return "", fmt.Errorf("invalid upload filename %q", relPath)
		}
		if strings.HasSuffix(name, "_trace") {
			return "", fmt.Errorf("bare _trace directory name not allowed as file %q", relPath)
		}
		return name, nil

	case 2:
		dir, name := parts[0], parts[1]
		if len(dir) <= len("_trace") || !strings.HasSuffix(dir, "_trace") {
			return "", fmt.Errorf("subdirectory %q not allowed; only {run_id}_trace/<file> is permitted", dir)
		}
		if dir == "." || dir == ".." || filepath.Base(dir) != dir {
			return "", fmt.Errorf("invalid trace directory %q", dir)
		}
		if name == "" || name == "." || name == ".." || filepath.Base(name) != name {
			return "", fmt.Errorf("invalid trace filename %q", name)
		}
		return dir + "/" + name, nil

	default:
		return "", fmt.Errorf("nested upload path %q exceeds allowed depth", relPath)
	}
}

// uploadOutput handles POST /api/internal/jobs/{id}/output.
// Receives multipart file uploads from a remote worker.
func (h *internalHandlers) uploadOutput(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	if _, err := uuid.Parse(idStr); err != nil {
		writeError(w, http.StatusBadRequest, "invalid job ID")
		return
	}

	r.Body = http.MaxBytesReader(w, r.Body, 50<<20)
	mr, err := r.MultipartReader()
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid multipart form: "+err.Error())
		return
	}

	runsDir := filepath.Clean(filepath.Join(h.outDir, "runs"))
	if err := os.MkdirAll(runsDir, 0755); err != nil {
		writeError(w, http.StatusInternalServerError, "failed to create output directory")
		return
	}
	runsPrefix := runsDir + string(os.PathSeparator)

	saved := 0
	for {
		part, nextErr := mr.NextPart()
		if nextErr == io.EOF {
			break
		}
		if nextErr != nil {
			writeError(w, http.StatusBadRequest, "invalid multipart part: "+nextErr.Error())
			return
		}

		rawCD := part.Header.Get("Content-Disposition")
		if strings.Contains(rawCD, `\`) {
			_ = part.Close()
			writeError(w, http.StatusBadRequest, "invalid upload path: backslash not allowed")
			return
		}
		_, params, mErr := mime.ParseMediaType(rawCD)
		if mErr != nil {
			_ = part.Close()
			writeError(w, http.StatusBadRequest, "invalid Content-Disposition header")
			return
		}
		rawFilename, hasFilename := params["filename"]
		if !hasFilename {
			_ = part.Close()
			continue
		}

		cleanRel, vErr := validateUploadRelPath(rawFilename)
		if vErr != nil {
			_ = part.Close()
			writeError(w, http.StatusBadRequest, vErr.Error())
			return
		}

		destPath := filepath.Join(runsDir, filepath.FromSlash(cleanRel))
		if !strings.HasPrefix(destPath, runsPrefix) {
			_ = part.Close()
			writeError(w, http.StatusBadRequest, "upload path escapes output directory")
			return
		}

		destDir := filepath.Dir(destPath)
		if destDir != runsDir {
			if err := os.MkdirAll(destDir, 0755); err != nil {
				_ = part.Close()
				slog.Error("failed to create trace output directory", "dir", destDir, "error", err)
				writeError(w, http.StatusInternalServerError, "failed to create trace directory")
				return
			}
		}

		// Write atomically via a temp file in the target directory + rename
		// so interrupted uploads never leave partial manifests or trace files.
		tmpFile, err := os.CreateTemp(destDir, ".upload-*")
		if err != nil {
			_ = part.Close()
			slog.Error("failed to create temp output file", "dir", destDir, "error", err)
			writeError(w, http.StatusInternalServerError, "failed to create output file")
			return
		}
		tmpPath := tmpFile.Name()

		_, copyErr := io.Copy(tmpFile, part)
		chmodErr := tmpFile.Chmod(0o644)
		closeErr := tmpFile.Close()
		_ = part.Close()
		if copyErr != nil || chmodErr != nil || closeErr != nil {
			_ = os.Remove(tmpPath)
			slog.Error("failed to write output file",
				"path", destPath,
				"copy_err", copyErr,
				"chmod_err", chmodErr,
				"close_err", closeErr,
			)
			writeError(w, http.StatusInternalServerError, "failed to write output file")
			return
		}
		if err := os.Rename(tmpPath, destPath); err != nil {
			_ = os.Remove(tmpPath)
			slog.Error("failed to finalize output file", "path", destPath, "error", err)
			writeError(w, http.StatusInternalServerError, "failed to finalize output file")
			return
		}
		saved++
		slog.Info("saved output file", "job_id", idStr, "path", destPath)
	}

	if saved > 0 && h.onRunChanged != nil {
		h.onRunChanged()
	}

	_ = json.NewEncoder(w).Encode(map[string]any{
		"status":      "ok",
		"files_saved": saved,
	})
}

// serveDataBundle handles GET /api/internal/data-bundle.
// Serves the cached tar.gz archive with ETag/If-None-Match support.
func (h *internalHandlers) serveDataBundle(w http.ResponseWriter, r *http.Request) {
	archive, hash := h.bundler.Archive()
	if archive == nil {
		writeError(w, http.StatusServiceUnavailable, "data bundle not ready")
		return
	}

	// Check If-None-Match for caching
	if r.Header.Get("If-None-Match") == fmt.Sprintf(`"%s"`, hash) {
		w.WriteHeader(http.StatusNotModified)
		return
	}

	w.Header().Set("Content-Type", "application/gzip")
	w.Header().Set("ETag", fmt.Sprintf(`"%s"`, hash))
	w.Header().Set("Content-Length", fmt.Sprintf("%d", len(archive)))
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(archive)
}

// listWorkers handles GET /api/workers (public endpoint).
func (h *internalHandlers) listWorkers(w http.ResponseWriter, r *http.Request) {
	workers, err := h.store.ListWorkers(r.Context())
	if err != nil {
		slog.Error("failed to list workers", "error", err)
		writeError(w, http.StatusInternalServerError, "failed to list workers")
		return
	}

	_ = json.NewEncoder(w).Encode(map[string]any{"workers": workers})
}
