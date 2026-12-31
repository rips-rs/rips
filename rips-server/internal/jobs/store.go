package jobs

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"strings"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

// Store provides CRUD operations for the jobs table.
type Store struct {
	pool *pgxpool.Pool
}

// NewStore creates a new Store backed by the given connection pool.
func NewStore(pool *pgxpool.Pool) *Store {
	return &Store{pool: pool}
}

// CreateJob inserts a new job and returns it. Pass `parentID` non-nil to
// mark this as a child (sensitivity) job forked from an existing parent;
// leave nil for a top-level (baseline) job. Pass `runSetID` non-nil when
// this job is a child of a multi-variant run-set; leave nil for single-
// job submissions. Run-set submissions normally go through CreateRunSetTx
// instead, which inserts the run_sets row and N child jobs in a single
// transaction.
func (s *Store) CreateJob(ctx context.Context, req *CreateJobRequest, parentID *uuid.UUID, runSetID *uuid.UUID) (*Job, error) {
	return s.CreateJobWithCatalog(ctx, req, parentID, runSetID, engine.CurrentControlCatalogVersion)
}

// CreateJobWithCatalog inserts a new job with an explicit frozen control catalog
// version (#631 CTL-01 REQ-102).
func (s *Store) CreateJobWithCatalog(ctx context.Context, req *CreateJobRequest, parentID *uuid.UUID, runSetID *uuid.UUID, catalogVersion string) (*Job, error) {
	id := uuid.New()
	if strings.TrimSpace(catalogVersion) == "" {
		catalogVersion = engine.CurrentControlCatalogVersion
	}

	configJSON, err := json.Marshal(req)
	if err != nil {
		return nil, fmt.Errorf("marshal run_config: %w", err)
	}

	var createdAt time.Time
	err = s.pool.QueryRow(ctx, `
		INSERT INTO jobs (id, status, run_name, owner, projection_date, run_config, parent_job_id, run_set_id, control_catalog_version)
		VALUES ($1, $2, $3, $4, $5::date, $6, $7, $8, $9)
		RETURNING created_at
	`,
		id,
		StatusQueued,
		nilIfEmpty(req.RunName),
		req.Owner,
		req.ProjectionDate,
		configJSON,
		parentID,
		runSetID,
		catalogVersion,
	).Scan(&createdAt)
	if err != nil {
		return nil, fmt.Errorf("insert job: %w", err)
	}

	cv := catalogVersion
	return &Job{
		ID:                    id,
		Status:                StatusQueued,
		RunName:               nilIfEmpty(req.RunName),
		Owner:                 req.Owner,
		ProjectionDate:        req.ProjectionDate,
		RunConfig:             configJSON,
		CreatedAt:             createdAt,
		ParentJobID:           parentID,
		RunSetID:              runSetID,
		ControlCatalogVersion: &cv,
	}, nil
}

// jobColumns is the shared SELECT column list for job queries.
const jobColumns = `id, run_id, status, run_name, owner, projection_date::text,
	run_config, current_phase, blocks_total, blocks_completed,
	policies_total, policies_completed, error_message,
	created_at, started_at, completed_at, elapsed_ms,
	successful_policies, failed_policies, total_transactions,
	manifest_path, pid, worker_id, active_attempt_id, finalized_attempt_id, cancelled_at,
	aggregation_status, aggregation_error, aggregation_completed_at,
	parent_job_id, run_set_id, preserve_results,
	control_catalog_version, result_quality, publication_status, assurance_reason,
	EXISTS (
		SELECT 1 FROM job_control_attempts a
		WHERE a.job_id = jobs.id
		  AND a.control_report <> '{}'::jsonb
		  AND COALESCE(a.control_report->>'catalog_version', '') <> ''
	) AS has_control_report`

// scanJob scans a row into a Job struct. Column order must match jobColumns.
func scanJob(scan func(dest ...any) error) (*Job, error) {
	j := &Job{}
	var hasReport bool
	err := scan(
		&j.ID, &j.RunID, &j.Status, &j.RunName, &j.Owner,
		&j.ProjectionDate, &j.RunConfig, &j.CurrentPhase,
		&j.BlocksTotal, &j.BlocksCompleted, &j.PoliciesTotal,
		&j.PoliciesCompleted, &j.ErrorMessage, &j.CreatedAt,
		&j.StartedAt, &j.CompletedAt, &j.ElapsedMs,
		&j.SuccessfulPolicies, &j.FailedPolicies,
		&j.TotalTransactions, &j.ManifestPath, &j.PID,
		&j.WorkerID, &j.ActiveAttemptID, &j.FinalizedAttemptID, &j.CancelledAt,
		&j.AggregationStatus, &j.AggregationError, &j.AggregationCompletedAt,
		&j.ParentJobID, &j.RunSetID, &j.PreserveResults,
		&j.ControlCatalogVersion, &j.ResultQuality, &j.PublicationStatus,
		&j.AssuranceReason, &hasReport,
	)
	j.HasControlReport = &hasReport
	return j, err
}

// ListChildJobs returns every job whose parent_job_id matches the given
// parent UUID, ordered by created_at ascending (so sensitivity children
// appear in dispatch order on the parent's detail page).
func (s *Store) ListChildJobs(ctx context.Context, parentID uuid.UUID) ([]Job, error) {
	rows, err := s.pool.Query(ctx,
		"SELECT "+jobColumns+" FROM jobs WHERE parent_job_id = $1 ORDER BY created_at ASC",
		parentID,
	)
	if err != nil {
		return nil, fmt.Errorf("list child jobs for %s: %w", parentID, err)
	}
	defer rows.Close()

	var result []Job
	for rows.Next() {
		j, err := scanJob(rows.Scan)
		if err != nil {
			return nil, fmt.Errorf("scan child job: %w", err)
		}
		result = append(result, *j)
	}
	return result, rows.Err()
}

// GetJob retrieves a single job by ID.
func (s *Store) GetJob(ctx context.Context, id uuid.UUID) (*Job, error) {
	job, err := scanJob(s.pool.QueryRow(ctx,
		"SELECT "+jobColumns+" FROM jobs WHERE id = $1", id,
	).Scan)
	if err != nil {
		return nil, fmt.Errorf("get job %s: %w", id, err)
	}
	return job, nil
}

// GetJobByRunID retrieves a single job by its engine-generated run_id (the
// UUID stored on the run manifest). Returns the same shape as GetJob; an
// error from scanJob with no matching row indicates an orphan manifest.
func (s *Store) GetJobByRunID(ctx context.Context, runID uuid.UUID) (*Job, error) {
	job, err := scanJob(s.pool.QueryRow(ctx,
		"SELECT "+jobColumns+" FROM jobs WHERE run_id = $1", runID,
	).Scan)
	if err != nil {
		return nil, fmt.Errorf("get job by run_id %s: %w", runID, err)
	}
	return job, nil
}

// JobIDsByRunID maps engine-generated run_id values to their owning job's id.
// Used by /runs to link on-disk run manifests (whose run_id is generated by
// the engine, independent of the job UUID) back to the worker's job row so
// the "Open" button can navigate to /jobs/{id}. A run_id with no matching
// jobs row is omitted from the returned map — callers treat the absence as
// "orphan manifest" (e.g. DB reset while output dir persisted, manifest
// written by a direct rips-engine run outside the worker). Empty input
// returns an empty map without hitting the DB.
func (s *Store) JobIDsByRunID(ctx context.Context, runIDs []uuid.UUID) (map[uuid.UUID]uuid.UUID, error) {
	out := make(map[uuid.UUID]uuid.UUID, len(runIDs))
	if len(runIDs) == 0 {
		return out, nil
	}
	rows, err := s.pool.Query(ctx, "SELECT id, run_id FROM jobs WHERE run_id = ANY($1)", runIDs)
	if err != nil {
		return nil, fmt.Errorf("jobs by run_id: %w", err)
	}
	defer rows.Close()
	for rows.Next() {
		var id, runID uuid.UUID
		if err := rows.Scan(&id, &runID); err != nil {
			return nil, fmt.Errorf("scan jobs by run_id: %w", err)
		}
		out[runID] = id
	}
	return out, rows.Err()
}

// ListJobs returns jobs matching optional filters, ordered by created_at desc.
func (s *Store) ListJobs(ctx context.Context, status string, owner string, limit int) ([]Job, error) {
	query := "SELECT " + jobColumns + " FROM jobs WHERE 1=1"
	args := []any{}
	argIdx := 1

	if status != "" {
		query += fmt.Sprintf(" AND status = $%d", argIdx)
		args = append(args, status)
		argIdx++
	}
	if owner != "" {
		query += fmt.Sprintf(" AND owner = $%d", argIdx)
		args = append(args, owner)
		argIdx++
	}

	query += " ORDER BY created_at DESC"

	if limit > 0 {
		query += fmt.Sprintf(" LIMIT $%d", argIdx)
		args = append(args, limit)
	}

	rows, err := s.pool.Query(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("list jobs: %w", err)
	}
	defer rows.Close()

	var result []Job
	for rows.Next() {
		j, err := scanJob(rows.Scan)
		if err != nil {
			return nil, fmt.Errorf("scan job: %w", err)
		}
		result = append(result, *j)
	}

	return result, rows.Err()
}

// JobSearchHit is a lightweight projection of a Job row for command-palette
// search, omitting the large run_config JSONB column.
type JobSearchHit struct {
	ID      uuid.UUID
	RunName *string
	Owner   string
	Status  Status
}

const searchJobsSQL = `
	SELECT id, run_name, owner, status
	FROM jobs
	WHERE COALESCE(run_name, '') ILIKE $1
	   OR ('J-' || id::text) ILIKE $1
	ORDER BY created_at DESC
	LIMIT $2
`

func buildJobSearchPattern(q string) string {
	return "%" + strings.TrimSpace(q) + "%"
}

// SearchJobs returns up to limit recent jobs whose run_name, short code
// ("J-" + UUID prefix), or UUID contains q (case-insensitive), selecting only
// display metadata without run_config JSONB.
func (s *Store) SearchJobs(ctx context.Context, q string, limit int) ([]JobSearchHit, error) {
	if limit <= 0 {
		limit = 12
	}
	pattern := buildJobSearchPattern(q)
	rows, err := s.pool.Query(ctx, searchJobsSQL, pattern, limit)
	if err != nil {
		return nil, fmt.Errorf("search jobs: %w", err)
	}
	defer rows.Close()

	var result []JobSearchHit
	for rows.Next() {
		var h JobSearchHit
		if err := rows.Scan(&h.ID, &h.RunName, &h.Owner, &h.Status); err != nil {
			return nil, fmt.Errorf("scan job search hit: %w", err)
		}
		result = append(result, h)
	}
	return result, rows.Err()
}

// UpdateJobStatus updates the status and optionally sets started_at or completed_at.
// Transitions other than StatusCancelled are gated on cancelled_at IS NULL so a
// concurrent cancellation cannot be overwritten.
func (s *Store) UpdateJobStatus(ctx context.Context, id uuid.UUID, status Status) error {
	var err error
	switch status {
	case StatusRunning:
		_, err = s.markJobRunning(ctx, id)
	case StatusCompleted, StatusFailed:
		_, err = s.pool.Exec(ctx,
			"UPDATE jobs SET status = $1, completed_at = NOW() WHERE id = $2 AND cancelled_at IS NULL",
			status, id,
		)
	case StatusCancelled:
		_, err = s.pool.Exec(ctx, `
			UPDATE jobs
			SET status = $1,
			    completed_at = COALESCE(completed_at, NOW()),
			    cancelled_at = COALESCE(cancelled_at, NOW()),
			    active_attempt_id = NULL,
			    current_phase = NULL
			WHERE id = $2
		`, status, id)
	default:
		_, err = s.pool.Exec(ctx,
			"UPDATE jobs SET status = $1 WHERE id = $2 AND cancelled_at IS NULL",
			status, id,
		)
	}
	if err != nil {
		return fmt.Errorf("update job status: %w", err)
	}
	return nil
}

func (s *Store) markJobRunning(ctx context.Context, id uuid.UUID) (bool, error) {
	attemptID := uuid.New()
	tag, err := s.pool.Exec(ctx, `
		UPDATE jobs
		SET status = $1,
		    started_at = NOW(),
		    active_attempt_id = COALESCE(active_attempt_id, $2),
		    finalized_attempt_id = NULL
		WHERE id = $3 AND cancelled_at IS NULL
	`, StatusRunning, attemptID, id)
	if err != nil {
		return false, err
	}
	return tag.RowsAffected() > 0, nil
}

// UpdateJobProgress updates progress fields from parsed engine events.
func (s *Store) UpdateJobProgress(ctx context.Context, id uuid.UUID, phase string, blocksCompleted, policiesCompleted int) error {
	_, err := s.pool.Exec(ctx, `
		UPDATE jobs SET current_phase = $1, blocks_completed = $2, policies_completed = $3
		WHERE id = $4 AND status = 'running' AND cancelled_at IS NULL
	`, phase, blocksCompleted, policiesCompleted, id)
	if err != nil {
		return fmt.Errorf("update progress: %w", err)
	}
	return nil
}

// ErrJobCancelled indicates a remote progress or terminal event arrived for a cancelled job.
var ErrJobCancelled = errors.New("job is cancelled")

// ErrStaleAttempt indicates a remote progress or terminal event belongs to a
// superseded, timed-out/reaped, or conflicting execution attempt.
var ErrStaleAttempt = errors.New("stale or superseded job attempt")

// ErrInvalidProgressBatch indicates a remote progress batch contains events
// after a terminal event (run_completed / run_failed) or multiple terminal events.
var ErrInvalidProgressBatch = errors.New("malformed progress batch: terminal event must be last and unique")

// staleWorkerErrorMessage is recorded when the reaper fails a running job.
const staleWorkerErrorMessage = "Worker lost (heartbeat timeout)"

// FinalizeOutcome classifies the result of an atomic FinalizeJob transaction.
type FinalizeOutcome int

const (
	FinalizeApplied FinalizeOutcome = iota
	FinalizeDuplicate
	FinalizeIgnoredCancelled
	FinalizeStaleAttempt
)

// FinalizeJobRequest carries all inputs needed to atomically validate the active
// attempt, transition job status, and append control evidence in one DB transaction (#848).
type FinalizeJobRequest struct {
	JobID             uuid.UUID
	AttemptID         *uuid.UUID
	TargetStatus      Status // StatusCompleted or StatusFailed
	RunID             string
	Successful        int
	Failed            int
	Transactions      int64
	ElapsedMs         int64
	ManifestPath      string
	ErrorMessage      string
	ResultQuality     string
	PublicationStatus string
	AssuranceReason   string
	ControlAttempt    *JobControlAttempt
}

func isDuplicateFinalize(cur *Job, req FinalizeJobRequest) bool {
	if cur.Status != req.TargetStatus {
		return false
	}
	if req.AttemptID == nil || *req.AttemptID == uuid.Nil {
		return false
	}
	return cur.FinalizedAttemptID != nil && *cur.FinalizedAttemptID == *req.AttemptID
}

// FinalizeJob atomically validates the active attempt, conditionally transitions
// the job row to StatusCompleted or StatusFailed, and inserts ControlAttempt in
// a single PostgreSQL transaction (#848).
func (s *Store) FinalizeJob(ctx context.Context, req FinalizeJobRequest) (FinalizeOutcome, *Job, error) {
	if req.TargetStatus != StatusCompleted && req.TargetStatus != StatusFailed {
		return FinalizeStaleAttempt, nil, fmt.Errorf("invalid finalize target status %q", req.TargetStatus)
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return FinalizeStaleAttempt, nil, fmt.Errorf("begin finalize tx: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	cur, err := scanJob(tx.QueryRow(ctx,
		"SELECT "+jobColumns+" FROM jobs WHERE id = $1 FOR UPDATE", req.JobID,
	).Scan)
	if err != nil {
		return FinalizeStaleAttempt, nil, fmt.Errorf("lock job %s for finalize: %w", req.JobID, err)
	}

	if cur.Status == StatusCancelled || cur.CancelledAt != nil {
		return FinalizeIgnoredCancelled, cur, nil
	}
	if cur.Status == StatusCompleted || cur.Status == StatusFailed {
		if isDuplicateFinalize(cur, req) {
			return FinalizeDuplicate, cur, nil
		}
		return FinalizeStaleAttempt, cur, nil
	}
	if cur.Status != StatusRunning || cur.ActiveAttemptID == nil || req.AttemptID == nil || *req.AttemptID == uuid.Nil || *cur.ActiveAttemptID != *req.AttemptID {
		return FinalizeStaleAttempt, cur, nil
	}
	finalizedAttempt := *req.AttemptID

	rq, ps, reason := req.ResultQuality, req.PublicationStatus, req.AssuranceReason
	if req.TargetStatus == StatusCompleted {
		if !engine.IsValidResultQuality(rq) || !engine.IsValidPublicationStatus(ps) {
			if reason == "" {
				reason = fmt.Sprintf("missing or unrecognized assurance status (quality=%q, publication=%q)", rq, ps)
			}
			rq, ps = defaultCompletionQuality(req.Failed)
		}
	} else {
		if !engine.IsValidResultQuality(rq) {
			rq = engine.ResultQualityFailed
		}
		if !engine.IsValidPublicationStatus(ps) {
			ps = engine.PublicationBlocked
		}
	}

	var runUUID *uuid.UUID
	if parsed, err := uuid.Parse(strings.TrimSpace(req.RunID)); err == nil && parsed != uuid.Nil {
		runUUID = &parsed
	}

	var updated *Job
	if req.TargetStatus == StatusCompleted {
		updated, err = scanJob(tx.QueryRow(ctx, `
			UPDATE jobs SET
				run_id = COALESCE($1, run_id), status = 'completed', completed_at = NOW(),
				successful_policies = $2, failed_policies = $3,
				total_transactions = $4, elapsed_ms = $5, manifest_path = NULLIF($6, ''),
				result_quality = $7, publication_status = $8, assurance_reason = $9,
				active_attempt_id = NULL, finalized_attempt_id = $10,
				error_message = NULL,
				current_phase = NULL
			WHERE id = $11 AND status = 'running' AND active_attempt_id = $10 AND cancelled_at IS NULL
			RETURNING `+jobColumns,
			runUUID, req.Successful, req.Failed, req.Transactions, req.ElapsedMs, req.ManifestPath,
			rq, ps, nilIfEmpty(reason), &finalizedAttempt, req.JobID,
		).Scan)
	} else {
		updated, err = scanJob(tx.QueryRow(ctx, `
			UPDATE jobs SET
				status = 'failed', completed_at = NOW(),
				run_id = COALESCE($1, run_id),
				error_message = $2, elapsed_ms = $3,
				result_quality = $4, publication_status = $5, assurance_reason = $6,
				active_attempt_id = NULL, finalized_attempt_id = $7
			WHERE id = $8 AND status = 'running' AND active_attempt_id = $7 AND cancelled_at IS NULL
			RETURNING `+jobColumns,
			runUUID, req.ErrorMessage, req.ElapsedMs,
			rq, ps, nilIfEmpty(reason), &finalizedAttempt, req.JobID,
		).Scan)
	}
	if err != nil {
		return FinalizeStaleAttempt, nil, fmt.Errorf("finalize job %s update: %w", req.JobID, err)
	}

	if req.ControlAttempt != nil {
		if err := insertControlAttemptTx(ctx, tx, req.ControlAttempt); err != nil {
			return FinalizeStaleAttempt, nil, err
		}
	}

	if err := tx.Commit(ctx); err != nil {
		return FinalizeStaleAttempt, nil, fmt.Errorf("commit finalize tx for %s: %w", req.JobID, err)
	}
	return FinalizeApplied, updated, nil
}

// defaultCompletionQuality always fails closed (#847): policy failure counts never establish eligibility.
func defaultCompletionQuality(_ int) (string, string) {
	return engine.ResultQualityIncomplete, engine.PublicationBlocked
}

type queryRower interface {
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
}

func insertControlAttemptTx(ctx context.Context, q queryRower, att *JobControlAttempt) error {
	if att == nil {
		return nil
	}
	rq, ps, reason := att.ResultQuality, att.PublicationStatus, att.AssuranceReason
	if !engine.IsValidResultQuality(rq) || !engine.IsValidPublicationStatus(ps) {
		msg := fmt.Sprintf("missing or unrecognized attempt assurance status (quality=%q, publication=%q)", rq, ps)
		if reason == nil || strings.TrimSpace(*reason) == "" {
			reason = &msg
		}
		rq, ps = engine.ResultQualityIncomplete, engine.PublicationBlocked
	}
	reportJSON, rollupJSON := att.ControlReport, att.DiagnosticRollup
	if len(reportJSON) == 0 {
		reportJSON = json.RawMessage(`{}`)
	}
	if len(rollupJSON) == 0 {
		rollupJSON = json.RawMessage(`{}`)
	}
	err := q.QueryRow(ctx, `
		INSERT INTO job_control_attempts (
			job_id, run_id, control_catalog_version, control_catalog_hash,
			result_quality, publication_status, assurance_reason, control_report, diagnostic_rollup
		) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
		RETURNING attempt_id, recorded_at
	`, att.JobID, att.RunID, att.ControlCatalogVersion, att.ControlCatalogHash,
		rq, ps, reason, []byte(reportJSON), []byte(rollupJSON),
	).Scan(&att.AttemptID, &att.RecordedAt)
	if err != nil {
		return fmt.Errorf("insert job_control_attempt for %s: %w", att.JobID, err)
	}
	return nil
}

// RecordControlAttempt appends an immutable record to `job_control_attempts` (#631 CTL-01).
func (s *Store) RecordControlAttempt(ctx context.Context, att *JobControlAttempt) error {
	return insertControlAttemptTx(ctx, s.pool, att)
}

// ListControlAttempts returns all control-evaluation attempts for `jobID` (`attempt_id ASC`).
func (s *Store) ListControlAttempts(ctx context.Context, jobID uuid.UUID) ([]JobControlAttempt, error) {
	rows, err := s.pool.Query(ctx, `
		SELECT attempt_id, job_id, run_id, control_catalog_version, control_catalog_hash,
		       result_quality, publication_status, assurance_reason, control_report, diagnostic_rollup, recorded_at
		FROM job_control_attempts WHERE job_id = $1 ORDER BY attempt_id ASC
	`, jobID)
	if err != nil {
		return nil, fmt.Errorf("list job_control_attempts for %s: %w", jobID, err)
	}
	defer rows.Close()
	var out []JobControlAttempt
	for rows.Next() {
		var a JobControlAttempt
		var repBytes, rollBytes []byte
		if err := rows.Scan(&a.AttemptID, &a.JobID, &a.RunID, &a.ControlCatalogVersion, &a.ControlCatalogHash, &a.ResultQuality, &a.PublicationStatus, &a.AssuranceReason, &repBytes, &rollBytes, &a.RecordedAt); err != nil {
			return nil, fmt.Errorf("scan job_control_attempt: %w", err)
		}
		a.ControlReport, a.DiagnosticRollup = json.RawMessage(repBytes), json.RawMessage(rollBytes)
		out = append(out, a)
	}
	return out, rows.Err()
}

// SetPreserveResults sets the per-job preserve flag, which excludes the
// job from automatic pruning by `rips-prune`. Used to mark baseline
// runs that should survive "keep last N" sweeps.
func (s *Store) SetPreserveResults(ctx context.Context, id uuid.UUID, preserve bool) error {
	tag, err := s.pool.Exec(ctx,
		`UPDATE jobs SET preserve_results = $1 WHERE id = $2`, preserve, id,
	)
	if err != nil {
		return fmt.Errorf("set preserve_results: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return fmt.Errorf("job %s not found: %w", id, pgx.ErrNoRows)
	}
	return nil
}

// ListJobsByContractSnapshot returns recent jobs whose stored run_config
// selected the given database inforce snapshot (exact match on contract_source
// and contract_snapshot — never substring matching on run_name).
func (s *Store) ListJobsByContractSnapshot(ctx context.Context, snapshotID string, limit int) ([]Job, error) {
	if limit <= 0 {
		limit = 10
	}
	rows, err := s.pool.Query(ctx,
		"SELECT "+jobColumns+` FROM jobs
		 WHERE run_config->>'contract_source' = 'database'
		   AND run_config->>'contract_snapshot' = $1
		 ORDER BY created_at DESC
		 LIMIT $2`,
		snapshotID, limit,
	)
	if err != nil {
		return nil, fmt.Errorf("list jobs by contract snapshot %q: %w", snapshotID, err)
	}
	defer rows.Close()

	var result []Job
	for rows.Next() {
		j, err := scanJob(rows.Scan)
		if err != nil {
			return nil, fmt.Errorf("scan job by snapshot: %w", err)
		}
		result = append(result, *j)
	}
	return result, rows.Err()
}

// SetJobPID stores the OS process ID for cancellation support.
func (s *Store) SetJobPID(ctx context.Context, id uuid.UUID, pid int) error {
	_, err := s.pool.Exec(ctx,
		"UPDATE jobs SET pid = $1 WHERE id = $2", pid, id,
	)
	if err != nil {
		return fmt.Errorf("set pid: %w", err)
	}
	return nil
}

// SetJobTotals sets the blocks_total and policies_total from the run_started event.
func (s *Store) SetJobTotals(ctx context.Context, id uuid.UUID, blocksTotal, policiesTotal int) error {
	_, err := s.pool.Exec(ctx, `
		UPDATE jobs SET blocks_total = $1, policies_total = $2 WHERE id = $3 AND status = 'running' AND cancelled_at IS NULL
	`, blocksTotal, policiesTotal, id)
	if err != nil {
		return fmt.Errorf("set totals: %w", err)
	}
	return nil
}

// MarkStaleRunningJobs marks any jobs left in "running" status as "failed".
// Called on startup to recover from crashes.
func (s *Store) MarkStaleRunningJobs(ctx context.Context) (int64, error) {
	tag, err := s.pool.Exec(ctx, `
		UPDATE jobs SET status = 'failed', completed_at = NOW(),
			error_message = 'Server restarted while job was running',
			active_attempt_id = NULL,
			result_quality = COALESCE(result_quality, 'failed'),
			publication_status = COALESCE(publication_status, 'blocked')
		WHERE status = 'running' AND cancelled_at IS NULL
	`)
	if err != nil {
		return 0, fmt.Errorf("mark stale jobs: %w", err)
	}
	return tag.RowsAffected(), nil
}

// MarkStaleQueuedJobs marks any pre-boot jobs left in "queued" or legacy
// "pending" status as "failed" ("interrupted by server restart") during server
// startup sweep, before the local WorkerPool begins claiming via ClaimLocalJob.
func (s *Store) MarkStaleQueuedJobs(ctx context.Context) (int64, error) {
	tag, err := s.pool.Exec(ctx, `
		UPDATE jobs SET status = 'failed', completed_at = NOW(),
			error_message = 'interrupted by server restart',
			active_attempt_id = NULL,
			result_quality = COALESCE(result_quality, 'failed'),
			publication_status = COALESCE(publication_status, 'blocked')
		WHERE status IN ('queued', 'pending') AND cancelled_at IS NULL
	`)
	if err != nil {
		return 0, fmt.Errorf("mark stale queued jobs: %w", err)
	}
	return tag.RowsAffected(), nil
}

// ClaimLocalJob atomically claims the next queued job for the embedded local
// worker pool. Sets worker_id = NULL so the workers(id) foreign key is
// satisfied without a synthetic worker row. Returns nil, nil if no job is
// available.
func (s *Store) ClaimLocalJob(ctx context.Context) (*Job, error) {
	return s.claimNextJob(ctx, nil, "claim local job")
}

// ClaimJob atomically claims the next queued job for the given worker.
// Returns nil, nil if no job is available.
func (s *Store) ClaimJob(ctx context.Context, workerID uuid.UUID) (*Job, error) {
	return s.claimNextJob(ctx, &workerID, "claim job")
}

func (s *Store) claimNextJob(ctx context.Context, workerID *uuid.UUID, label string) (*Job, error) {
	attemptID := uuid.New()
	job, err := scanJob(s.pool.QueryRow(ctx, `
		UPDATE jobs
		SET status = 'running', worker_id = $1, started_at = NOW(),
		    active_attempt_id = $2, finalized_attempt_id = NULL
		WHERE id = (
			SELECT id FROM jobs
			WHERE status = 'queued' AND cancelled_at IS NULL
			ORDER BY created_at ASC
			LIMIT 1
			FOR UPDATE SKIP LOCKED
		)
		RETURNING `+jobColumns,
		workerID, attemptID,
	).Scan)
	if err != nil {
		if errors.Is(err, pgx.ErrNoRows) || err.Error() == "no rows in result set" {
			return nil, nil
		}
		return nil, fmt.Errorf("%s: %w", label, err)
	}
	return job, nil
}

// CancelJob transitions a non-terminal job (pending, queued, or running) to
// status = 'cancelled' and records cancelled_at so remote workers and post-exit
// handlers ignore subsequent terminal updates.
func (s *Store) CancelJob(ctx context.Context, id uuid.UUID) (bool, error) {
	tag, err := s.pool.Exec(ctx, `
		UPDATE jobs
		SET status = 'cancelled',
		    cancelled_at = COALESCE(cancelled_at, NOW()),
		    completed_at = COALESCE(completed_at, NOW()),
		    active_attempt_id = NULL,
		    current_phase = NULL
		WHERE id = $1 AND status IN ('pending', 'queued', 'running')
	`, id)
	if err != nil {
		return false, fmt.Errorf("cancel job: %w", err)
	}
	return tag.RowsAffected() > 0, nil
}

// SetJobCancelled marks a job as cancelled. Retained as a wrapper around CancelJob.
func (s *Store) SetJobCancelled(ctx context.Context, id uuid.UUID) error {
	_, err := s.CancelJob(ctx, id)
	return err
}

// IsJobCancelled checks whether a job has been marked for cancellation.
func (s *Store) IsJobCancelled(ctx context.Context, id uuid.UUID) (bool, error) {
	var cancelledAt *time.Time
	err := s.pool.QueryRow(ctx,
		"SELECT cancelled_at FROM jobs WHERE id = $1", id,
	).Scan(&cancelledAt)
	if err != nil {
		return false, fmt.Errorf("check cancelled: %w", err)
	}
	return cancelledAt != nil, nil
}

// NotifyJobQueued sends a PostgreSQL NOTIFY on the job_queued channel.
func (s *Store) NotifyJobQueued(ctx context.Context, jobID uuid.UUID) error {
	_, err := s.pool.Exec(ctx, "SELECT pg_notify('job_queued', $1)", jobID.String())
	if err != nil {
		return fmt.Errorf("notify job_queued: %w", err)
	}
	return nil
}

// RegisterWorker upserts a worker record. EngineBuild is serialized to
// jsonb; nil is stored as the empty object '{}' so the column is never
// null and the row scan can rely on a non-null value. The dashboard
// distinguishes "no build info reported" from "real build info" by
// checking whether the resulting EngineBuild has a non-empty Version.
func (s *Store) RegisterWorker(ctx context.Context, w *Worker) error {
	engineBuildJSON, err := encodeEngineBuild(w.EngineBuild)
	if err != nil {
		return fmt.Errorf("encode engine_build: %w", err)
	}
	_, err = s.pool.Exec(ctx, `
		INSERT INTO workers (id, name, hostname, os, arch, capacity, status, version, gpu_info, engine_build, heartbeat_at)
		VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW())
		ON CONFLICT (id) DO UPDATE SET
			name = EXCLUDED.name,
			hostname = EXCLUDED.hostname,
			os = EXCLUDED.os,
			arch = EXCLUDED.arch,
			capacity = EXCLUDED.capacity,
			status = 'online',
			version = EXCLUDED.version,
			gpu_info = EXCLUDED.gpu_info,
			engine_build = EXCLUDED.engine_build,
			heartbeat_at = NOW()
	`, w.ID, w.Name, w.Hostname, w.OS, w.Arch, w.Capacity, WorkerOnline, w.Version, w.GpuInfo, engineBuildJSON)
	if err != nil {
		return fmt.Errorf("register worker: %w", err)
	}
	return nil
}

// encodeEngineBuild marshals an *EngineBuild to a JSON byte slice for the
// jsonb column. nil collapses to "{}" — the column is NOT NULL, and the
// empty-object form is what `decodeEngineBuild` recognizes as "no build
// info reported."
func encodeEngineBuild(b *EngineBuild) ([]byte, error) {
	if b == nil {
		return []byte("{}"), nil
	}
	return json.Marshal(b)
}

// decodeEngineBuild parses jsonb bytes into an optional *EngineBuild. An
// empty object or empty payload returns nil so the caller can render the
// "no build info reported" branch — distinguishes legitimate missing
// data from "the worker registered before Phase 2 shipped."
func decodeEngineBuild(raw []byte) (*EngineBuild, error) {
	if len(raw) == 0 {
		return nil, nil
	}
	trimmed := string(raw)
	// Cheap empty-object detection without a full unmarshal — the
	// migration default is exactly "{}", so this catches the no-info
	// rows without paying for serde.
	if trimmed == "{}" {
		return nil, nil
	}
	var b EngineBuild
	if err := json.Unmarshal(raw, &b); err != nil {
		return nil, err
	}
	if b.Version == "" && b.GitSHA == "" {
		// Defensive: a non-empty-but-empty-fields blob (e.g. "{ }")
		// shouldn't masquerade as real data either.
		return nil, nil
	}
	return &b, nil
}

// HeartbeatWorker updates the heartbeat timestamp and active job count.
func (s *Store) HeartbeatWorker(ctx context.Context, workerID uuid.UUID, activeJobs int) error {
	_, err := s.pool.Exec(ctx,
		"UPDATE workers SET heartbeat_at = NOW(), active_jobs = $1 WHERE id = $2",
		activeJobs, workerID,
	)
	if err != nil {
		return fmt.Errorf("heartbeat worker: %w", err)
	}
	return nil
}

// ListWorkers returns all workers ordered by name.
func (s *Store) ListWorkers(ctx context.Context) ([]Worker, error) {
	rows, err := s.pool.Query(ctx, `
		SELECT id, name, hostname, os, arch, capacity, active_jobs,
			status, heartbeat_at, registered_at, version, gpu_info, engine_build
		FROM workers ORDER BY name
	`)
	if err != nil {
		return nil, fmt.Errorf("list workers: %w", err)
	}
	defer rows.Close()

	var result []Worker
	for rows.Next() {
		var w Worker
		var engineBuildRaw []byte
		if err := rows.Scan(
			&w.ID, &w.Name, &w.Hostname, &w.OS, &w.Arch,
			&w.Capacity, &w.ActiveJobs, &w.Status, &w.HeartbeatAt,
			&w.RegisteredAt, &w.Version, &w.GpuInfo, &engineBuildRaw,
		); err != nil {
			return nil, fmt.Errorf("scan worker: %w", err)
		}
		if eb, err := decodeEngineBuild(engineBuildRaw); err != nil {
			slog.Warn("failed to decode worker engine_build JSON", "worker_id", w.ID, "error", err)
		} else {
			w.EngineBuild = eb
		}
		result = append(result, w)
	}
	return result, rows.Err()
}

// GetWorker retrieves a single worker by ID.
func (s *Store) GetWorker(ctx context.Context, id uuid.UUID) (*Worker, error) {
	w := &Worker{}
	var engineBuildRaw []byte
	err := s.pool.QueryRow(ctx, `
		SELECT id, name, hostname, os, arch, capacity, active_jobs,
			status, heartbeat_at, registered_at, version, gpu_info, engine_build
		FROM workers WHERE id = $1
	`, id).Scan(
		&w.ID, &w.Name, &w.Hostname, &w.OS, &w.Arch,
		&w.Capacity, &w.ActiveJobs, &w.Status, &w.HeartbeatAt,
		&w.RegisteredAt, &w.Version, &w.GpuInfo, &engineBuildRaw,
	)
	if err != nil {
		return nil, fmt.Errorf("get worker %s: %w", id, err)
	}
	if eb, err := decodeEngineBuild(engineBuildRaw); err != nil {
		slog.Warn("failed to decode worker engine_build JSON", "worker_id", w.ID, "error", err)
	} else {
		w.EngineBuild = eb
	}
	return w, nil
}

// MarkStaleWorkers atomically marks workers with heartbeat older than the
// timeout as offline and fails any running jobs assigned to offline workers.
// The orphaned-job cleanup runs unconditionally inside the same transaction so
// a previously failed tick or out-of-band offline transition can never strand
// running jobs permanently. Returns the number of workers newly marked offline
// and the IDs of all jobs transitioned to failed so callers can evict caches
// and close SSE streams.
func (s *Store) MarkStaleWorkers(ctx context.Context, timeoutSeconds int) (int64, []uuid.UUID, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return 0, nil, fmt.Errorf("begin stale-worker tx: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	// Mark stale workers as offline.
	tag, err := tx.Exec(ctx, `
		UPDATE workers SET status = 'offline'
		WHERE status = 'online'
			AND heartbeat_at < NOW() - ($1 || ' seconds')::interval
	`, fmt.Sprintf("%d", timeoutSeconds))
	if err != nil {
		return 0, nil, fmt.Errorf("mark stale workers: %w", err)
	}
	staleCount := tag.RowsAffected()

	// Unconditionally fail running jobs from any offline worker and return
	// their IDs for ResultCache eviction and SSE failure broadcast.
	rows, err := tx.Query(ctx, `
		UPDATE jobs SET status = 'failed', completed_at = NOW(),
			error_message = 'Worker lost (heartbeat timeout)',
			active_attempt_id = NULL,
			result_quality = COALESCE(result_quality, 'failed'),
			publication_status = COALESCE(publication_status, 'blocked')
		WHERE status = 'running' AND cancelled_at IS NULL
			AND worker_id IN (SELECT id FROM workers WHERE status = 'offline')
		RETURNING id
	`)
	if err != nil {
		return 0, nil, fmt.Errorf("fail orphaned jobs: %w", err)
	}
	var reapedJobIDs []uuid.UUID
	for rows.Next() {
		var id uuid.UUID
		if err := rows.Scan(&id); err != nil {
			rows.Close()
			return 0, nil, fmt.Errorf("scan reaped job id: %w", err)
		}
		reapedJobIDs = append(reapedJobIDs, id)
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return 0, nil, fmt.Errorf("iterate reaped job ids: %w", err)
	}

	if err := tx.Commit(ctx); err != nil {
		return 0, nil, fmt.Errorf("commit stale-worker tx: %w", err)
	}
	return staleCount, reapedJobIDs, nil
}

// UpdateAggregationStatus records the ledger aggregation outcome for a job.
func (s *Store) UpdateAggregationStatus(ctx context.Context, id uuid.UUID, status string, errMsg string) error {
	var completedAt *time.Time
	switch status {
	case "completed", "failed", "skipped", AggregationBlockedIncomplete, AggregationBlockedResearch:
		now := time.Now()
		completedAt = &now
	}
	_, err := s.pool.Exec(ctx, `
		UPDATE jobs
		SET aggregation_status = $2,
		    aggregation_error = $3,
		    aggregation_completed_at = $4
		WHERE id = $1
	`, id, status, nilIfEmpty(errMsg), completedAt)
	if err != nil {
		return fmt.Errorf("update aggregation status for %s: %w", id, err)
	}
	return nil
}

func nilIfEmpty(s string) *string {
	if s == "" {
		return nil
	}
	return &s
}

// InforceLoad is an inforce_loads row plus its summary counts. Used by
// the /extracts master-detail page to list every load in the database,
// and by /blocks to enumerate product_type values that actually have
// inforce data loaded.
//
// RecordCount / ProductTypes are optional in the sense that callers
// that only need light metadata can skip the detail query. The list
// endpoint fills both via a single aggregate query.
type InforceLoad struct {
	LoadID        int64
	Name          string
	ValuationDate time.Time
	SourceSystem  *string
	Description   *string
	CreatedAt     time.Time
	RecordCount   int                // SUM over inforce_policies
	ProductCounts []ProductTypeCount // per product_type breakdown (detail only)
}

// ProductTypeCount is one row of the inforce_policies product_type
// histogram for a given load. ProductType is the raw string stored in
// the registry (may be empty or "External"); the template decides how
// to render that.
type ProductTypeCount struct {
	ProductType string
	Count       int
}

// ListInforceLoads returns every inforce_loads row with its total
// record count. Sorted by valuation_date desc then load_id desc so
// the newest quarter appears first. Does not compute the product_type
// histogram — that's per-load detail read by GetInforceLoad.
func (s *Store) ListInforceLoads(ctx context.Context) ([]InforceLoad, error) {
	const q = `
		SELECT l.load_id, l.name, l.valuation_date, l.source_system, l.description, l.created_at,
		       COALESCE(COUNT(p.policy_id), 0) AS record_count
		FROM inforce_loads l
		LEFT JOIN inforce_policies p USING (load_id)
		GROUP BY l.load_id, l.name, l.valuation_date, l.source_system, l.description, l.created_at
		ORDER BY l.valuation_date DESC, l.load_id DESC
	`
	rows, err := s.pool.Query(ctx, q)
	if err != nil {
		return nil, fmt.Errorf("list inforce_loads: %w", err)
	}
	defer rows.Close()

	var out []InforceLoad
	for rows.Next() {
		var ld InforceLoad
		if err := rows.Scan(&ld.LoadID, &ld.Name, &ld.ValuationDate, &ld.SourceSystem, &ld.Description, &ld.CreatedAt, &ld.RecordCount); err != nil {
			return nil, fmt.Errorf("scan inforce_load: %w", err)
		}
		out = append(out, ld)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate inforce_loads: %w", err)
	}
	return out, nil
}

// GetInforceLoad returns one load plus its product_type histogram.
// Two round trips: one for the base row, one aggregate. Empty
// histogram is valid (a load can be registered before any policies
// are inserted).
func (s *Store) GetInforceLoad(ctx context.Context, loadID int64) (*InforceLoad, error) {
	const baseQ = `
		SELECT l.load_id, l.name, l.valuation_date, l.source_system, l.description, l.created_at,
		       COALESCE(COUNT(p.policy_id), 0) AS record_count
		FROM inforce_loads l
		LEFT JOIN inforce_policies p USING (load_id)
		WHERE l.load_id = $1
		GROUP BY l.load_id, l.name, l.valuation_date, l.source_system, l.description, l.created_at
	`
	var ld InforceLoad
	if err := s.pool.QueryRow(ctx, baseQ, loadID).Scan(
		&ld.LoadID, &ld.Name, &ld.ValuationDate, &ld.SourceSystem, &ld.Description, &ld.CreatedAt, &ld.RecordCount,
	); err != nil {
		return nil, fmt.Errorf("get inforce_load %d: %w", loadID, err)
	}

	const histQ = `
		SELECT COALESCE(product_type, '') AS pt, COUNT(*) AS cnt
		FROM inforce_policies
		WHERE load_id = $1
		GROUP BY product_type
		ORDER BY cnt DESC, pt
	`
	rows, err := s.pool.Query(ctx, histQ, loadID)
	if err != nil {
		return nil, fmt.Errorf("product histogram for %d: %w", loadID, err)
	}
	defer rows.Close()
	for rows.Next() {
		var pt string
		var cnt int
		if err := rows.Scan(&pt, &cnt); err != nil {
			return nil, fmt.Errorf("scan product_type row: %w", err)
		}
		ld.ProductCounts = append(ld.ProductCounts, ProductTypeCount{ProductType: pt, Count: cnt})
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate product_types for %d: %w", loadID, err)
	}
	return &ld, nil
}

// BlockSummary is the synthesized "block" catalog row — a distinct
// product_type across every inforce_loads snapshot, with the total
// policy count and the count of loads that include it. This is the
// honest v1 shape while a persistent block catalog is deferred.
type BlockSummary struct {
	ProductType string
	TotalCount  int // sum of policies across all loads with this product_type
	LoadCount   int // number of distinct loads carrying this product_type
	LoadIDs     []int64
}

// ListBlocks synthesizes the block catalog from the inforce_policies
// table. Returned rows are sorted by product_type ascending. Excludes
// NULL / empty product_type (the registry's "not yet classified" state)
// because a block has to have a name to be a block.
func (s *Store) ListBlocks(ctx context.Context) ([]BlockSummary, error) {
	const q = `
		SELECT COALESCE(product_type, '') AS pt,
		       COUNT(*)                    AS total_count,
		       COUNT(DISTINCT load_id)     AS load_count,
		       ARRAY_AGG(DISTINCT load_id) AS load_ids
		FROM inforce_policies
		WHERE product_type IS NOT NULL AND product_type <> ''
		GROUP BY product_type
		ORDER BY pt
	`
	rows, err := s.pool.Query(ctx, q)
	if err != nil {
		return nil, fmt.Errorf("list blocks: %w", err)
	}
	defer rows.Close()

	var out []BlockSummary
	for rows.Next() {
		var b BlockSummary
		if err := rows.Scan(&b.ProductType, &b.TotalCount, &b.LoadCount, &b.LoadIDs); err != nil {
			return nil, fmt.Errorf("scan block summary: %w", err)
		}
		out = append(out, b)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate block summaries: %w", err)
	}
	return out, nil
}

// GetBlockLoads returns every inforce_loads row that contains at
// least one policy of the named product_type, with the per-load
// policy count for this block. Used by the block detail page.
func (s *Store) GetBlockLoads(ctx context.Context, productType string) ([]InforceLoadRef, error) {
	const q = `
		SELECT l.load_id, l.name, l.valuation_date, COUNT(p.policy_id) AS cnt
		FROM inforce_loads l
		JOIN inforce_policies p ON p.load_id = l.load_id
		WHERE p.product_type = $1
		GROUP BY l.load_id, l.name, l.valuation_date
		ORDER BY l.valuation_date DESC, l.load_id DESC
	`
	rows, err := s.pool.Query(ctx, q, productType)
	if err != nil {
		return nil, fmt.Errorf("list block loads: %w", err)
	}
	defer rows.Close()

	var out []InforceLoadRef
	for rows.Next() {
		var r InforceLoadRef
		if err := rows.Scan(&r.LoadID, &r.Name, &r.ValuationDate, &r.PolicyCount); err != nil {
			return nil, fmt.Errorf("scan block load ref: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate block loads: %w", err)
	}
	return out, nil
}

// InforceLoadRef is a compact reference to an inforce_loads row —
// enough for a table listing without pulling full load metadata.
type InforceLoadRef struct {
	LoadID        int64
	Name          string
	ValuationDate time.Time
	PolicyCount   int
}
