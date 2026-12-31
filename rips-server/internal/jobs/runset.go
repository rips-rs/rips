package jobs

import (
	"time"

	"github.com/google/uuid"
)

// RunSet represents a named group of related projection jobs submitted
// together. Stored in the run_sets table; child jobs reference it via
// jobs.run_set_id.
type RunSet struct {
	ID          uuid.UUID `json:"id"`
	Name        string    `json:"name"`
	Owner       string    `json:"owner"`
	Description *string   `json:"description,omitempty"`
	CreatedAt   time.Time `json:"created_at"`
}

// VariantSpec describes one variant in a CreateRunSetRequest. Overrides
// is applied as an RFC 7396 JSON merge patch onto the base config.
type VariantSpec struct {
	Name      string         `json:"name"`
	Overrides map[string]any `json:"overrides"`
}

// CreateRunSetRequest is the wire format for POST /api/jobs/run-set and
// POST /jobs/new-set. It is also the upload-ready format that a future
// JSON file upload endpoint will accept unchanged.
type CreateRunSetRequest struct {
	Name     string           `json:"name"`
	Base     CreateJobRequest `json:"base"`
	Variants []VariantSpec    `json:"variants"`
}

// CreateRunSetResponse is returned from POST /api/jobs/run-set on success.
type CreateRunSetResponse struct {
	RunSetID uuid.UUID   `json:"run_set_id"`
	JobIDs   []uuid.UUID `json:"job_ids"`
}

// PreviewVariant is one entry in PreviewRunSetResponse — a variant name
// alongside the resolved (post-merge) CreateJobRequest the engine would
// receive.
type PreviewVariant struct {
	Name   string           `json:"name"`
	Config CreateJobRequest `json:"config"`
}

// PreviewRunSetResponse is the JSON-API response from
// POST /api/jobs/run-set/preview. The HTMX response path returns an HTML
// fragment instead of this struct.
type PreviewRunSetResponse struct {
	Variants []PreviewVariant `json:"variants"`
}

// CancelRunSetResponse is returned from POST /api/jobs/run-sets/{id}/cancel.
// `Cancelled` counts running jobs moved to cancelled; `Skipped` counts jobs
// that were already in a terminal state and could not be cancelled.
type CancelRunSetResponse struct {
	Cancelled int `json:"cancelled"`
	Skipped   int `json:"skipped"`
	Total     int `json:"total"`
}
