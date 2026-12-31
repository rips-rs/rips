// Package jobs provides job lifecycle types and management.
package jobs

import (
	"context"
	"encoding/json"
	"strings"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

// Status represents the lifecycle state of a job.
type Status string

const (
	StatusPending   Status = "pending"
	StatusQueued    Status = "queued"
	StatusRunning   Status = "running"
	StatusCompleted Status = "completed"
	StatusFailed    Status = "failed"
	StatusCancelled Status = "cancelled"
)

// Books-of-record aggregation statuses recorded when `Manager.maybeAggregate`
// blocks ClickHouse → PostgreSQL ETL due to publication governance (#631 CTL-03, #632 QLT-02).
const (
	AggregationBlockedIncomplete = "blocked_incomplete"
	AggregationBlockedResearch   = "blocked_research"

	// LegacyEvidenceUnavailableReason labels historical completed jobs that lack
	// usable persisted control-evaluation evidence (#847). Never written back onto
	// historical database rows.
	LegacyEvidenceUnavailableReason = "legacy job: publication evidence unavailable"
)

// JobControlAttempt is one immutable, append-only control-evaluation record
// stored in `job_control_attempts` (#631 CTL-01 REQ-102, REQ-502). Retries and
// resubmissions append new rows rather than overwriting prior attempts.
type JobControlAttempt struct {
	AttemptID             int64           `json:"attempt_id"`
	JobID                 uuid.UUID       `json:"job_id"`
	RunID                 *uuid.UUID      `json:"run_id,omitempty"`
	ControlCatalogVersion string          `json:"control_catalog_version"`
	ControlCatalogHash    *string         `json:"control_catalog_hash,omitempty"`
	ResultQuality         string          `json:"result_quality"`
	PublicationStatus     string          `json:"publication_status"`
	AssuranceReason       *string         `json:"assurance_reason,omitempty"`
	ControlReport         json.RawMessage `json:"control_report,omitempty"`
	DiagnosticRollup      json.RawMessage `json:"diagnostic_rollup,omitempty"`
	RecordedAt            time.Time       `json:"recorded_at"`
}

// Job represents a projection run job tracked in PostgreSQL.
type Job struct {
	ID                     uuid.UUID       `json:"id"`
	RunID                  *uuid.UUID      `json:"run_id,omitempty"`
	Status                 Status          `json:"status"`
	RunName                *string         `json:"run_name,omitempty"`
	Owner                  string          `json:"owner"`
	ProjectionDate         string          `json:"projection_date"` // YYYY-MM-DD
	RunConfig              json.RawMessage `json:"run_config"`
	CurrentPhase           *string         `json:"current_phase,omitempty"`
	BlocksTotal            *int            `json:"blocks_total,omitempty"`
	BlocksCompleted        int             `json:"blocks_completed"`
	PoliciesTotal          *int            `json:"policies_total,omitempty"`
	PoliciesCompleted      int             `json:"policies_completed"`
	ErrorMessage           *string         `json:"error_message,omitempty"`
	CreatedAt              time.Time       `json:"created_at"`
	StartedAt              *time.Time      `json:"started_at,omitempty"`
	CompletedAt            *time.Time      `json:"completed_at,omitempty"`
	ElapsedMs              *int64          `json:"elapsed_ms,omitempty"`
	SuccessfulPolicies     *int            `json:"successful_policies,omitempty"`
	FailedPolicies         *int            `json:"failed_policies,omitempty"`
	TotalTransactions      *int64          `json:"total_transactions,omitempty"`
	ManifestPath           *string         `json:"manifest_path,omitempty"`
	PID                    *int            `json:"pid,omitempty"`
	WorkerID               *uuid.UUID      `json:"worker_id,omitempty"`
	ActiveAttemptID        *uuid.UUID      `json:"active_attempt_id,omitempty"`
	FinalizedAttemptID     *uuid.UUID      `json:"finalized_attempt_id,omitempty"`
	CancelledAt            *time.Time      `json:"cancelled_at,omitempty"`
	AggregationStatus      *string         `json:"aggregation_status,omitempty"`
	AggregationError       *string         `json:"aggregation_error,omitempty"`
	AggregationCompletedAt *time.Time      `json:"aggregation_completed_at,omitempty"`
	// ParentJobID is set on child jobs forked from a completed scenario
	// parent via the sensitivity workflow. Top-level (baseline) jobs leave
	// this nil. Used to group a sensitivity run's children under the
	// parent's detail page.
	ParentJobID *uuid.UUID `json:"parent_job_id,omitempty"`
	// RunSetID is set on every child job submitted as part of a run-set
	// (multi-variant batch). Single-job submissions leave this nil. The
	// underlying FK uses ON DELETE SET NULL so deleting the run_sets row
	// orphans these jobs without destroying their audit trail.
	RunSetID *uuid.UUID `json:"run_set_id,omitempty"`
	// PreserveResults excludes the job from automatic pruning by
	// rips-prune. Set on baseline runs that should survive "keep last N"
	// sweeps regardless of age.
	PreserveResults                bool                            `json:"preserve_results"`
	ControlCatalogVersion          *string                         `json:"control_catalog_version,omitempty"`
	ResultQuality                  *string                         `json:"result_quality,omitempty"`
	PublicationStatus              *string                         `json:"publication_status,omitempty"`
	AssuranceReason                *string                         `json:"assurance_reason,omitempty"`
	PublicationEvidenceUnavailable bool                            `json:"publication_evidence_unavailable,omitempty"`
	HasControlReport               *bool                           `json:"-"`
	ControlSummary                 *engine.ControlSummaryMetrics   `json:"control_summary,omitempty"`
	ControlReport                  *engine.ControlEvaluationReport `json:"control_report,omitempty"`
	DiagnosticRollup               *engine.DiagnosticRollup        `json:"diagnostic_rollup,omitempty"`
	ControlAttempts                []JobControlAttempt             `json:"control_attempts,omitempty"`
	IrreproducibleSettings         []string                        `json:"irreproducible_settings,omitempty"`
}

// ApplyLegacyAssuranceState marks historical completed jobs that lack usable
// control evidence as unavailable for publication display (#847) without
// mutating stored database rows.
func (j *Job) ApplyLegacyAssuranceState() {
	if j == nil || j.Status != StatusCompleted {
		return
	}
	if j.AssuranceReason != nil && strings.TrimSpace(*j.AssuranceReason) != "" {
		return
	}
	missingCatalog := j.ControlCatalogVersion == nil || strings.TrimSpace(*j.ControlCatalogVersion) == ""
	missingReport := j.HasControlReport != nil && !*j.HasControlReport
	if missingCatalog || missingReport {
		j.PublicationEvidenceUnavailable = true
		reason := LegacyEvidenceUnavailableReason
		j.AssuranceReason = &reason
	}
}

// EnrichAssurance populates ControlReport, ControlSummary, DiagnosticRollup,
// and AssuranceReason from stored ControlAttempts (preserving valid stored
// reports even after manifest pruning on disk), falling back to a verified
// read-only manifest lookup for missing report/diagnostic details without ever
// promoting stored publication/quality status (#847).
func (j *Job) EnrichAssurance(ctx context.Context, runsDir, engineBinary string) {
	if j == nil {
		return
	}
	for i := len(j.ControlAttempts) - 1; i >= 0; i-- {
		att := &j.ControlAttempts[i]
		if j.AssuranceReason == nil && att.AssuranceReason != nil && strings.TrimSpace(*att.AssuranceReason) != "" {
			j.AssuranceReason = nilIfEmpty(*att.AssuranceReason)
		}
		if j.ControlReport == nil && len(att.ControlReport) > 2 {
			var rep engine.ControlEvaluationReport
			if json.Unmarshal(att.ControlReport, &rep) == nil && rep.CatalogVersion != "" &&
				(att.ControlCatalogVersion == "" || rep.CatalogVersion == att.ControlCatalogVersion) &&
				(att.ControlCatalogHash == nil || strings.TrimSpace(*att.ControlCatalogHash) == "" || rep.CatalogHash == strings.TrimSpace(*att.ControlCatalogHash)) {
				sum := rep.Summary
				j.ControlReport, j.ControlSummary = &rep, &sum
			}
		}
		if j.DiagnosticRollup == nil && len(att.DiagnosticRollup) > 2 {
			var roll engine.DiagnosticRollup
			if json.Unmarshal(att.DiagnosticRollup, &roll) == nil && (roll.WarningCount+roll.ErrorCount+roll.CriticalCount > 0 || len(roll.Categories) > 0) {
				j.DiagnosticRollup = &roll
			}
		}
		if j.ControlReport != nil && j.DiagnosticRollup != nil {
			break
		}
	}
	if len(j.ControlAttempts) == 0 && j.AssuranceReason == nil && (j.ControlReport == nil || j.DiagnosticRollup == nil) && j.RunID != nil && *j.RunID != uuid.Nil {
		var manifestPath string
		if j.ManifestPath != nil {
			manifestPath = *j.ManifestPath
		}
		if ma, err := engine.ReadManifestAssurance(ctx, engineBinary, runsDir, manifestPath, j.RunID.String()); err == nil && ma != nil {
			if j.ControlReport == nil && ma.ControlReport != nil &&
				j.ControlCatalogVersion != nil && ma.ControlReport.CatalogVersion == strings.TrimSpace(*j.ControlCatalogVersion) {
				sum := ma.ControlReport.Summary
				j.ControlReport, j.ControlSummary = ma.ControlReport, &sum
			}
			if j.DiagnosticRollup == nil && ma.DiagnosticRollup != nil {
				j.DiagnosticRollup = ma.DiagnosticRollup
			}
		}
	}
	if len(j.ControlAttempts) > 0 || j.ControlReport != nil {
		hasRep := j.ControlReport != nil
		j.HasControlReport = &hasRep
	}
	j.ApplyLegacyAssuranceState()
}

// WorkerStatus represents the lifecycle state of a worker.
type WorkerStatus string

const (
	WorkerOnline   WorkerStatus = "online"
	WorkerOffline  WorkerStatus = "offline"
	WorkerDraining WorkerStatus = "draining"
)

// Worker represents a registered compute node that executes projection jobs.
type Worker struct {
	ID           uuid.UUID    `json:"id"`
	Name         string       `json:"name"`
	Hostname     *string      `json:"hostname,omitempty"`
	OS           *string      `json:"os,omitempty"`
	Arch         *string      `json:"arch,omitempty"`
	Capacity     int          `json:"capacity"`
	ActiveJobs   int          `json:"active_jobs"`
	Status       WorkerStatus `json:"status"`
	HeartbeatAt  time.Time    `json:"heartbeat_at"`
	RegisteredAt time.Time    `json:"registered_at"`
	Version      *string      `json:"version,omitempty"`
	GpuInfo      *string      `json:"gpu_info,omitempty"`
	// EngineBuild is the rips-engine binary's build provenance reported
	// at registration. Phase 2 of the build-info plan — populated from
	// `rips-engine version --json` at worker startup so the dashboard
	// can render short SHA + dirty flag per worker, and so the verify
	// page can detect drift between a recorded run and the currently-
	// deployed engine. Pointer so a worker that fails to capture build
	// info (older binary, missing engine, parse error) still registers.
	EngineBuild *EngineBuild `json:"engine_build,omitempty"`
}

// EngineBuild mirrors the BuildInfo struct emitted by
// `rips-engine version --json`. The wire format is pinned by tests on
// both sides — Rust struct in `src/bin/rips-engine/build_info.rs`, Go
// struct here. Field renames require coordinated changes.
type EngineBuild struct {
	Version        string   `json:"version"`
	GitSHA         string   `json:"git_sha"`
	GitShort       string   `json:"git_short"`
	GitDirty       bool     `json:"git_dirty"`
	BuildTimestamp string   `json:"build_timestamp"`
	RustcVersion   string   `json:"rustc_version"`
	RustcTarget    string   `json:"rustc_target"`
	Features       []string `json:"features"`
}

// CreateJobRequest is the payload for POST /api/jobs. Aliased directly to
// engine.RunConfig so intake, storage, and engine dispatch share one Go
// definition and cannot drift apart; the paired golden tests
// (runconfig_golden_test.go ↔ run_config_golden_is_exhaustive in src/engine.rs)
// pin the full field surface on both sides.
type CreateJobRequest = engine.RunConfig

// InnerLoopSpec mirrors the Rust InnerLoopRunConfig (src/engine.rs). Aliased
// directly to engine.InnerLoopConfig.
type InnerLoopSpec = engine.InnerLoopConfig

// CreateJobResponse is returned from POST /api/jobs.
type CreateJobResponse struct {
	ID                    uuid.UUID `json:"id"`
	Status                Status    `json:"status"`
	ControlCatalogVersion *string   `json:"control_catalog_version,omitempty"`
	CreatedAt             time.Time `json:"created_at"`
}

// JobListResponse wraps a list of jobs.
type JobListResponse struct {
	Jobs []Job `json:"jobs"`
}
