package web

import (
	"encoding/json"
	"errors"
	"fmt"
	"html"
	"log/slog"
	"net/http"
	"strings"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// runSetMaxBodyBytes caps the request body for the three run-set endpoints
// as a defensive measure against deeply-nested JSON DoS attempts. 1 MiB is
// generous for 5 variants of a RunConfig (~10 KiB each); requests larger
// than this are almost certainly hostile or malformed. The merge function
// has its own per-request maxMergeDepth (32) for nesting depth.
const runSetMaxBodyBytes = 1 << 20

// maxVariantsPerRunSet is the server-side enforcement of the 5-variant cap
// for the manual /jobs/new-set form. The form also caps at 5 client-side;
// this is the authoritative limit for the form/API JSON path.
const maxVariantsPerRunSet = 5

// maxVariantsPerRunSetUpload is the relaxed cap for the TOML file-upload path
// (/jobs/new-set/upload). A config file is not a hand-edited form, so the
// 5-variant form cap doesn't apply; this higher bound is a defensive guard
// against an accidental thousand-run blowup, not a hard product limit.
const maxVariantsPerRunSetUpload = 100

// maxRunSetNameLen mirrors the existing jobs.run_name VARCHAR(255).
const maxRunSetNameLen = 255

// createRunSet handles POST /api/jobs/run-set.
//
// Decodes a CreateRunSetRequest, validates name + variant count, applies
// the per-variant override merge, and atomically inserts the run-set + N
// child jobs via Manager.EnqueueRunSet. Returns 201 with the run-set ID
// and the list of child job IDs.
func (h *handlers) createRunSet(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, runSetMaxBodyBytes)

	var req jobs.CreateRunSetRequest
	// Strict decode of the typed surface (base config included); variant
	// override keys live in a map[string]any and are validated by
	// MergeOverrides' strict final unmarshal instead.
	dec := json.NewDecoder(r.Body)
	dec.DisallowUnknownFields()
	dec.UseNumber()
	if err := dec.Decode(&req); err != nil {
		writeRunSetDecodeError(w, err)
		return
	}

	if err := validateRunSetRequest(&req); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	resolved, err := resolveVariants(&req)
	if err != nil {
		writeError(w, http.StatusUnprocessableEntity, err.Error())
		return
	}

	rs, jobsOut, err := h.mgr.EnqueueRunSet(r.Context(), req.Name, req.Base.Owner, resolved)
	if err != nil {
		slog.Error("failed to enqueue run-set", "error", err)
		writeError(w, http.StatusInternalServerError, "failed to create run-set")
		return
	}

	jobIDs := make([]uuid.UUID, len(jobsOut))
	for i, j := range jobsOut {
		jobIDs[i] = j.ID
	}

	resp := jobs.CreateRunSetResponse{
		RunSetID: rs.ID,
		JobIDs:   jobIDs,
	}
	w.WriteHeader(http.StatusCreated)
	_ = json.NewEncoder(w).Encode(resp)
}

// previewRunSet handles POST /api/jobs/run-set/preview.
//
// Same input shape as createRunSet, but does not write to the database.
// Content-negotiates on the HX-Request header:
//
//   - HX-Request: true → returns an HTML <pre> fragment containing the
//     pretty-printed AUTHORED request shape (per JSON-3). Suitable for
//     swap into #json-preview on the new-set form.
//   - otherwise → returns application/json with PreviewRunSetResponse
//     (the resolved per-variant configs after merge).
func (h *handlers) previewRunSet(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, runSetMaxBodyBytes)

	var req jobs.CreateRunSetRequest
	// Same strict decode as createRunSet — preview must reject what submit
	// would reject.
	dec := json.NewDecoder(r.Body)
	dec.DisallowUnknownFields()
	dec.UseNumber()
	if err := dec.Decode(&req); err != nil {
		writeRunSetDecodeError(w, err)
		return
	}

	if err := validateRunSetRequest(&req); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	resolved, err := resolveVariants(&req)
	if err != nil {
		writeError(w, http.StatusUnprocessableEntity, err.Error())
		return
	}

	if r.Header.Get("HX-Request") == "true" {
		// HTML fragment for swap into #json-preview. Show the AUTHORED
		// shape (JSON-3) — the same body a future upload endpoint would
		// accept verbatim. Resolved configs are debug data; not the
		// default view.
		body, mErr := json.MarshalIndent(req, "", "  ")
		if mErr != nil {
			writeError(w, http.StatusInternalServerError, "failed to render preview")
			return
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		_, _ = fmt.Fprintf(w,
			`<pre id="json-preview" class="json-preview">%s</pre>`,
			html.EscapeString(string(body)),
		)
		return
	}

	// JSON API path: return resolved per-variant configs.
	variants := make([]jobs.PreviewVariant, len(resolved))
	for i, cfg := range resolved {
		variants[i] = jobs.PreviewVariant{
			Name:   req.Variants[i].Name,
			Config: *cfg,
		}
	}
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(jobs.PreviewRunSetResponse{Variants: variants})
}

// cancelRunSet handles POST /api/jobs/run-sets/{id}/cancel.
//
// Body: {"owner": "alice"}. Cascades cancellation to every running child
// job via Manager.CancelRunSet. Returns CancelRunSetResponse with counts.
// Maps store ErrNoRows → 404 and ErrForbidden → 403.
func (h *handlers) cancelRunSet(w http.ResponseWriter, r *http.Request) {
	idStr := chi.URLParam(r, "id")
	id, err := uuid.Parse(idStr)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid run-set ID")
		return
	}

	r.Body = http.MaxBytesReader(w, r.Body, runSetMaxBodyBytes)
	var body struct {
		Owner string `json:"owner"`
	}
	if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
		writeRunSetDecodeError(w, err)
		return
	}
	if strings.TrimSpace(body.Owner) == "" {
		writeError(w, http.StatusBadRequest, "owner is required")
		return
	}

	cancelled, skipped, err := h.mgr.CancelRunSet(r.Context(), id, body.Owner)
	if err != nil {
		switch {
		case jobs.IsRunSetNotFound(err):
			writeError(w, http.StatusNotFound, "run-set not found")
		case errors.Is(err, jobs.ErrForbidden):
			writeError(w, http.StatusForbidden, "forbidden")
		default:
			slog.Error("failed to cancel run-set", "id", id, "error", err)
			writeError(w, http.StatusInternalServerError, "failed to cancel run-set")
		}
		return
	}

	_ = json.NewEncoder(w).Encode(jobs.CancelRunSetResponse{
		Cancelled: cancelled,
		Skipped:   skipped,
		Total:     cancelled + skipped,
	})
}

// validateRunSetRequest enforces the form/API contract at the standard
// 5-variant cap. See validateRunSetRequestWithCap.
func validateRunSetRequest(req *jobs.CreateRunSetRequest) error {
	return validateRunSetRequestWithCap(req, maxVariantsPerRunSet)
}

// validateRunSetRequestWithCap enforces the run-set contract: name required
// and within length cap, variant count within [1, maxVariants], every variant
// has a non-empty name within length cap, and base.owner is set. The variant
// cap is a parameter so the form/API path (5) and the upload path (100) share
// one validator. Returns an error suitable for writeError (no wrapping).
func validateRunSetRequestWithCap(req *jobs.CreateRunSetRequest, maxVariants int) error {
	name := strings.TrimSpace(req.Name)
	if name == "" {
		return errors.New("run-set name is required")
	}
	if len(req.Name) > maxRunSetNameLen {
		return fmt.Errorf("run-set name exceeds %d characters", maxRunSetNameLen)
	}
	req.Name = name

	if len(req.Variants) == 0 {
		return errors.New("at least 1 variant is required")
	}
	if len(req.Variants) > maxVariants {
		return fmt.Errorf("variant cap is %d; got %d", maxVariants, len(req.Variants))
	}
	for i, v := range req.Variants {
		vn := strings.TrimSpace(v.Name)
		if vn == "" {
			return fmt.Errorf("variant %d: name is required", i+1)
		}
		if len(v.Name) > maxRunSetNameLen {
			return fmt.Errorf("variant %d (%q): name exceeds %d characters", i+1, v.Name, maxRunSetNameLen)
		}
	}

	// The base.owner field flows through into every child job's owner column;
	// the rest of base is validated implicitly by the engine on dispatch.
	if strings.TrimSpace(req.Base.Owner) == "" {
		return errors.New("base.owner is required")
	}
	return nil
}

// resolveVariants merges every variant's overrides into the base config and
// returns the resolved per-variant CreateJobRequest list. Each child's
// RunName defaults to the variant name when the merge result leaves it
// blank, so the runs index shows something meaningful.
func resolveVariants(req *jobs.CreateRunSetRequest) ([]*jobs.CreateJobRequest, error) {
	out := make([]*jobs.CreateJobRequest, len(req.Variants))
	for i, v := range req.Variants {
		merged, err := jobs.MergeOverrides(req.Base, v.Overrides)
		if err != nil {
			return nil, fmt.Errorf("variant %q: %w", v.Name, err)
		}
		if issues := merged.ValidateSettings(); len(issues) > 0 {
			return nil, fmt.Errorf("variant %q: %s", v.Name, strings.Join(issues, "; "))
		}
		// Default the child's RunName to the variant name if neither base
		// nor override supplied one. Keeps the runs index readable when a
		// user submits 5 variants without naming each child.
		if strings.TrimSpace(merged.RunName) == "" {
			merged.RunName = req.Name + " · " + v.Name
		}
		out[i] = &merged
	}
	return out, nil
}

// writeRunSetDecodeError unwraps http.MaxBytesError to surface a 413 when
// the client exceeds the body size cap; otherwise writes a 400 with the
// decode error message.
func writeRunSetDecodeError(w http.ResponseWriter, err error) {
	var maxErr *http.MaxBytesError
	if errors.As(err, &maxErr) {
		writeError(w, http.StatusRequestEntityTooLarge,
			fmt.Sprintf("request body exceeds %d bytes", runSetMaxBodyBytes))
		return
	}
	writeError(w, http.StatusBadRequest, "invalid request body: "+err.Error())
}
