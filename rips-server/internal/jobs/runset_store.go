package jobs

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

// ErrForbidden is returned by manager methods when the caller does not own
// the resource being acted upon. Handlers map this to HTTP 403.
var ErrForbidden = errors.New("forbidden: caller does not own this resource")

// CreateRunSetTx inserts one run_sets row and N child jobs directly in
// `queued` state via a single PostgreSQL transaction (`pgx.Batch`). On any
// error the transaction is rolled back and zero rows are committed — workers
// cannot claim a job until the transaction commits.
func (s *Store) CreateRunSetTx(ctx context.Context, name, owner string,
	reqs []*CreateJobRequest,
) (*RunSet, []*Job, error) {
	return s.CreateRunSetTxWithCatalog(ctx, name, owner, reqs, engine.CurrentControlCatalogVersion)
}

// CreateRunSetTxWithCatalog inserts one run_sets row and N child jobs directly
// in `queued` state with a frozen `control_catalog_version` (#631 CTL-01).
func (s *Store) CreateRunSetTxWithCatalog(ctx context.Context, name, owner string,
	reqs []*CreateJobRequest, catalogVersion string,
) (*RunSet, []*Job, error) {
	if strings.TrimSpace(catalogVersion) == "" {
		catalogVersion = engine.CurrentControlCatalogVersion
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return nil, nil, fmt.Errorf("begin run_set txn: %w", err)
	}
	defer func() {
		_ = tx.Rollback(ctx) // no-op if already committed
	}()

	runSetID := uuid.New()
	var createdAt time.Time
	err = tx.QueryRow(ctx, `
		INSERT INTO run_sets (id, name, owner, created_at)
		VALUES ($1, $2, $3, NOW())
		RETURNING created_at
	`, runSetID, name, owner).Scan(&createdAt)
	if err != nil {
		return nil, nil, fmt.Errorf("insert run_set: %w", err)
	}

	rs := &RunSet{ID: runSetID, Name: name, Owner: owner, CreatedAt: createdAt}

	jobsOut := make([]*Job, 0, len(reqs))
	batch := &pgx.Batch{}
	for i, req := range reqs {
		id := uuid.New()
		configJSON, err := json.Marshal(req)
		if err != nil {
			return nil, nil, fmt.Errorf("marshal config %d: %w", i, err)
		}
		batch.Queue(`
			INSERT INTO jobs (id, status, run_name, owner, projection_date,
			                  run_config, parent_job_id, run_set_id, control_catalog_version)
			VALUES ($1, $2, $3, $4, $5::date, $6, NULL, $7, $8)
			RETURNING created_at
		`, id, StatusQueued, nilIfEmpty(req.RunName), req.Owner,
			req.ProjectionDate, configJSON, runSetID, catalogVersion,
		)
		cv := catalogVersion
		jobsOut = append(jobsOut, &Job{
			ID:                    id,
			Status:                StatusQueued,
			RunName:               nilIfEmpty(req.RunName),
			Owner:                 req.Owner,
			ProjectionDate:        req.ProjectionDate,
			RunConfig:             configJSON,
			RunSetID:              &runSetID,
			ControlCatalogVersion: &cv,
		})
	}

	br := tx.SendBatch(ctx, batch)
	for i := range jobsOut {
		if err := br.QueryRow().Scan(&jobsOut[i].CreatedAt); err != nil {
			_ = br.Close()
			return nil, nil, fmt.Errorf("insert job %d: %w", i, err)
		}
	}
	if err := br.Close(); err != nil {
		return nil, nil, fmt.Errorf("close job insert batch: %w", err)
	}

	if err := tx.Commit(ctx); err != nil {
		return nil, nil, fmt.Errorf("commit run_set txn: %w", err)
	}
	return rs, jobsOut, nil
}

// GetRunSet retrieves a run-set by ID. Wraps pgx.ErrNoRows on missing rows
// so handlers can map it to HTTP 404 with errors.Is.
func (s *Store) GetRunSet(ctx context.Context, id uuid.UUID) (*RunSet, error) {
	rs := &RunSet{}
	err := s.pool.QueryRow(ctx, `
		SELECT id, name, owner, description, created_at
		FROM run_sets
		WHERE id = $1
	`, id).Scan(&rs.ID, &rs.Name, &rs.Owner, &rs.Description, &rs.CreatedAt)
	if err != nil {
		return nil, fmt.Errorf("get run_set %s: %w", id, err)
	}
	return rs, nil
}

// ListJobsByRunSet returns all jobs in a run-set ordered by created_at ASC.
// Provided as the data foundation for a future grouping view; not called by
// any handler in the initial slice.
func (s *Store) ListJobsByRunSet(ctx context.Context, runSetID uuid.UUID) ([]Job, error) {
	rows, err := s.pool.Query(ctx,
		"SELECT "+jobColumns+" FROM jobs WHERE run_set_id = $1 ORDER BY created_at ASC",
		runSetID,
	)
	if err != nil {
		return nil, fmt.Errorf("list run_set jobs %s: %w", runSetID, err)
	}
	defer rows.Close()

	var out []Job
	for rows.Next() {
		j, err := scanJob(rows.Scan)
		if err != nil {
			return nil, fmt.Errorf("scan run_set job: %w", err)
		}
		out = append(out, *j)
	}
	return out, rows.Err()
}

// CancelRunSetJobs cancels every non-terminal (pending/queued/running) child
// job in a run-set and returns counts so the caller can show "cancelled N,
// skipped M". Delegates to CancelRunSetJobsWithIDs.
func (s *Store) CancelRunSetJobs(ctx context.Context, runSetID uuid.UUID) (cancelled, skipped int, err error) {
	ids, skipped, err := s.CancelRunSetJobsWithIDs(ctx, runSetID)
	return len(ids), skipped, err
}

// CancelRunSetJobsWithIDs cancels every non-terminal (pending/queued/running)
// child job in a run-set and returns the IDs of the cancelled jobs alongside
// the skipped count so Manager.CancelRunSet can cancel active local runners.
func (s *Store) CancelRunSetJobsWithIDs(ctx context.Context, runSetID uuid.UUID) (cancelledIDs []uuid.UUID, skipped int, err error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return nil, 0, fmt.Errorf("begin cancel txn: %w", err)
	}
	defer func() {
		_ = tx.Rollback(ctx)
	}()

	var totalJobs int
	if err := tx.QueryRow(ctx, `
		SELECT COUNT(*) FROM jobs WHERE run_set_id = $1
	`, runSetID).Scan(&totalJobs); err != nil {
		return nil, 0, fmt.Errorf("count run_set jobs: %w", err)
	}

	rows, err := tx.Query(ctx, `
		UPDATE jobs
		SET status = 'cancelled',
		    cancelled_at = COALESCE(cancelled_at, NOW()),
		    completed_at = COALESCE(completed_at, NOW()),
		    active_attempt_id = NULL,
		    current_phase = NULL
		WHERE run_set_id = $1 AND status IN ('pending', 'queued', 'running')
		RETURNING id
	`, runSetID)
	if err != nil {
		return nil, 0, fmt.Errorf("cancel run_set jobs: %w", err)
	}
	for rows.Next() {
		var id uuid.UUID
		if err := rows.Scan(&id); err != nil {
			rows.Close()
			return nil, 0, fmt.Errorf("scan cancelled job id: %w", err)
		}
		cancelledIDs = append(cancelledIDs, id)
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return nil, 0, fmt.Errorf("iterate cancelled job ids: %w", err)
	}
	skipped = totalJobs - len(cancelledIDs)
	if skipped < 0 {
		skipped = 0
	}

	if err := tx.Commit(ctx); err != nil {
		return nil, 0, fmt.Errorf("commit cancel txn: %w", err)
	}
	return cancelledIDs, skipped, nil
}

// IsRunSetNotFound reports whether the error from GetRunSet wraps
// pgx.ErrNoRows. Helper so handlers don't need to import pgx directly.
func IsRunSetNotFound(err error) bool {
	return errors.Is(err, pgx.ErrNoRows)
}
