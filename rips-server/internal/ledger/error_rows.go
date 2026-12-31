package ledger

import (
	"encoding/json"
	"time"

	"github.com/google/uuid"
)

// RunErrorRow is one row of the `run_errors` ClickHouse table.
// All fields map directly to schema columns in migration 11.
// Construct via field literals; never leave RunID or JobID as uuid.Nil —
// CH accepts zero UUIDs but they produce unqueryable orphan rows.
// InsertTime is omitted: it is a CH server DEFAULT and must not be
// populated from Go.
type RunErrorRow struct {
	RunID         uuid.UUID `ch:"run_id"`
	JobID         uuid.UUID `ch:"job_id"`
	OccurredAt    time.Time `ch:"occurred_at"`
	Source        string    `ch:"source"`
	Phase         string    `ch:"phase"`
	Severity      string    `ch:"severity"`
	Message       string    `ch:"message"`
	Details       string    `ch:"details"` // JSON object string
	EngineVersion string    `ch:"engine_version"`
	WorkerID      string    `ch:"worker_id"`
}

// SystemErrorRow is one row of the `system_errors` ClickHouse table.
// All fields map directly to schema columns in migration 12.
// InsertTime is omitted: it is a CH server DEFAULT.
type SystemErrorRow struct {
	OccurredAt time.Time `ch:"occurred_at"`
	Source     string    `ch:"source"`
	Severity   string    `ch:"severity"`
	Message    string    `ch:"message"`
	Details    string    `ch:"details"` // JSON object string
	Component  string    `ch:"component"`
}

// RunErrorDetails marshals a key-value map to a compact JSON string.
// Returns "{}" on marshal failure so callers never produce invalid JSON
// in the details column.
func RunErrorDetails(fields map[string]any) string {
	if len(fields) == 0 {
		return "{}"
	}
	b, err := json.Marshal(fields)
	if err != nil {
		return "{}"
	}
	return string(b)
}

// Run error source values (run_errors.source column).
// These match the enum documented in migration 11 and scope.md §Integration Points.
// Change this file — not call sites — when a new source is added.
const (
	RunErrSrcEnginePanic      = "engine_panic"
	RunErrSrcEngineRunFailed  = "engine_run_failed"
	RunErrSrcEngineValidation = "engine_validation_error"
	RunErrSrcWorkerDispatch   = "worker_dispatch_failure"
)

// Run error phase values (run_errors.phase column).
const (
	RunErrPhaseInProjection = "in_projection"
	RunErrPhasePostRun      = "post_run"
)

// Severity values shared between run_errors and system_errors.
const (
	SeverityWarning  = "warning"
	SeverityError    = "error"
	SeverityCritical = "critical"
)

// System error source values (system_errors.source column).
// These match the enum documented in migration 12 and scope.md §Integration Points.
const (
	SysErrSrcHandlerPanic   = "http_handler_panic"
	SysErrSrcHandler5xx     = "http_handler_5xx"
	SysErrSrcTemplateRender = "template_render_failure"
	SysErrSrcPreValidation  = "pre_projection_validation"
	SysErrSrcWorkerReg      = "worker_registration"
	SysErrSrcWorkerStale    = "worker_heartbeat_stale"
	SysErrSrcAggregation    = "aggregation_failure"
	SysErrSrcPrune          = "prune_failure"
)

// Component values (system_errors.component column).
// Identifies the server subsystem that originated the error.
const (
	CompWeb    = "web"
	CompJobs   = "jobs"
	CompLedger = "ledger"
	CompPrune  = "prune"
	CompReaper = "reaper"
)
