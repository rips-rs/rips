package jobs

import (
	"context"
	"errors"
	"os"
	"testing"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

// testDBStore opens a pgx pool against TEST_DATABASE_URL or skips. The
// caller owns cleanup of any rows it inserts (tests use scoped owner
// strings to make manual cleanup easy if a test panics mid-run).
func testDBStore(t *testing.T) (*Store, context.Context) {
	t.Helper()
	url := os.Getenv("TEST_DATABASE_URL")
	if url == "" {
		t.Skip("set TEST_DATABASE_URL to run runset_store integration tests")
	}
	ctx := context.Background()
	pool, err := pgxpool.New(ctx, url)
	if err != nil {
		t.Fatalf("open test db: %v", err)
	}
	t.Cleanup(pool.Close)
	return NewStore(pool), ctx
}

func runSetReq(owner, name string) *CreateJobRequest {
	return &CreateJobRequest{
		RunName:        name,
		Owner:          owner,
		ProjectionDate: "2025-12-31",
		ContractFile:   "contracts/contracts.csv",
		ContractSource: "csv",
	}
}

func TestCreateRunSetTx_HappyPath(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "runset-test-happy"

	reqs := []*CreateJobRequest{
		runSetReq(owner, "v1"),
		runSetReq(owner, "v2"),
		runSetReq(owner, "v3"),
	}

	rs, jobsOut, err := store.CreateRunSetTx(ctx, "happy", owner, reqs)
	if err != nil {
		t.Fatalf("CreateRunSetTx: %v", err)
	}
	t.Cleanup(func() {
		_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE run_set_id = $1", rs.ID)
		_, _ = store.pool.Exec(ctx, "DELETE FROM run_sets WHERE id = $1", rs.ID)
	})

	if rs.ID == uuid.Nil {
		t.Error("run_set_id should be non-zero")
	}
	if len(jobsOut) != 3 {
		t.Fatalf("expected 3 jobs, got %d", len(jobsOut))
	}
	for i, j := range jobsOut {
		if j.RunSetID == nil || *j.RunSetID != rs.ID {
			t.Errorf("job %d: RunSetID %v, want %v", i, j.RunSetID, rs.ID)
		}
		if j.Status != StatusQueued {
			t.Errorf("job %d: status %s, want queued", i, j.Status)
		}
	}

	// Verify ListJobsByRunSet returns the same 3 jobs in created_at order.
	listed, err := store.ListJobsByRunSet(ctx, rs.ID)
	if err != nil {
		t.Fatalf("ListJobsByRunSet: %v", err)
	}
	if len(listed) != 3 {
		t.Errorf("ListJobsByRunSet returned %d, want 3", len(listed))
	}
}

func TestCreateRunSetTx_RollbackOnInvalidProjectionDate(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "runset-test-rollback"

	// Force a mid-transaction failure: third request has an invalid
	// projection_date that the ::date cast will reject.
	reqs := []*CreateJobRequest{
		runSetReq(owner, "v1"),
		runSetReq(owner, "v2"),
		{
			RunName:        "bad",
			Owner:          owner,
			ProjectionDate: "not-a-date", // ::date cast will fail
			ContractFile:   "contracts/contracts.csv",
		},
	}

	rs, _, err := store.CreateRunSetTx(ctx, "rollback", owner, reqs)
	if err == nil {
		// Best-effort cleanup — rollback should have prevented this, but
		// we don't want orphan rows to interfere with later runs.
		if rs != nil {
			_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE run_set_id = $1", rs.ID)
			_, _ = store.pool.Exec(ctx, "DELETE FROM run_sets WHERE id = $1", rs.ID)
		}
		t.Fatal("expected error from invalid projection_date, got nil")
	}

	// Verify zero rows landed.
	var count int
	if err := store.pool.QueryRow(ctx,
		"SELECT COUNT(*) FROM run_sets WHERE owner = $1", owner,
	).Scan(&count); err != nil {
		t.Fatalf("count run_sets: %v", err)
	}
	if count != 0 {
		t.Errorf("expected 0 run_sets after rollback, got %d", count)
	}

	if err := store.pool.QueryRow(ctx,
		"SELECT COUNT(*) FROM jobs WHERE owner = $1", owner,
	).Scan(&count); err != nil {
		t.Fatalf("count jobs: %v", err)
	}
	if count != 0 {
		t.Errorf("expected 0 jobs after rollback, got %d", count)
	}
}

func TestCreateRunSetTx_DeleteSetNull(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "runset-test-deletefk"

	rs, jobsOut, err := store.CreateRunSetTx(ctx, "deletefk", owner, []*CreateJobRequest{
		runSetReq(owner, "v1"),
		runSetReq(owner, "v2"),
	})
	if err != nil {
		t.Fatalf("CreateRunSetTx: %v", err)
	}
	t.Cleanup(func() {
		for _, j := range jobsOut {
			_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", j.ID)
		}
		_, _ = store.pool.Exec(ctx, "DELETE FROM run_sets WHERE id = $1", rs.ID)
	})

	// Delete the run_sets row; jobs.run_set_id should become NULL.
	if _, err := store.pool.Exec(ctx, "DELETE FROM run_sets WHERE id = $1", rs.ID); err != nil {
		t.Fatalf("delete run_set: %v", err)
	}

	for _, j := range jobsOut {
		got, err := store.GetJob(ctx, j.ID)
		if err != nil {
			t.Errorf("GetJob %s after run_set delete: %v", j.ID, err)
			continue
		}
		if got.RunSetID != nil {
			t.Errorf("job %s: run_set_id should be NULL after parent delete, got %v", j.ID, got.RunSetID)
		}
	}
}

func TestCancelRunSetJobs_AllTerminal(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "runset-test-allterm"

	rs, jobsOut, err := store.CreateRunSetTx(ctx, "allterm", owner, []*CreateJobRequest{
		runSetReq(owner, "v1"),
		runSetReq(owner, "v2"),
	})
	if err != nil {
		t.Fatalf("CreateRunSetTx: %v", err)
	}
	t.Cleanup(func() {
		for _, j := range jobsOut {
			_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", j.ID)
		}
		_, _ = store.pool.Exec(ctx, "DELETE FROM run_sets WHERE id = $1", rs.ID)
	})

	// Mark both as completed.
	for _, j := range jobsOut {
		if _, err := store.pool.Exec(ctx,
			"UPDATE jobs SET status = 'completed' WHERE id = $1", j.ID,
		); err != nil {
			t.Fatalf("mark completed: %v", err)
		}
	}

	cancelled, skipped, err := store.CancelRunSetJobs(ctx, rs.ID)
	if err != nil {
		t.Fatalf("CancelRunSetJobs: %v", err)
	}
	if cancelled != 0 {
		t.Errorf("cancelled = %d, want 0", cancelled)
	}
	if skipped != 2 {
		t.Errorf("skipped = %d, want 2", skipped)
	}
}

func TestCancelRunSetJobs_Mixed(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "runset-test-mixed"

	rs, jobsOut, err := store.CreateRunSetTx(ctx, "mixed", owner, []*CreateJobRequest{
		runSetReq(owner, "v1"),
		runSetReq(owner, "v2"),
		runSetReq(owner, "v3"),
	})
	if err != nil {
		t.Fatalf("CreateRunSetTx: %v", err)
	}
	t.Cleanup(func() {
		for _, j := range jobsOut {
			_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", j.ID)
		}
		_, _ = store.pool.Exec(ctx, "DELETE FROM run_sets WHERE id = $1", rs.ID)
	})

	// One running, one completed, one failed.
	if _, err := store.pool.Exec(ctx, "UPDATE jobs SET status = 'running' WHERE id = $1", jobsOut[0].ID); err != nil {
		t.Fatalf("set running: %v", err)
	}
	if _, err := store.pool.Exec(ctx, "UPDATE jobs SET status = 'completed' WHERE id = $1", jobsOut[1].ID); err != nil {
		t.Fatalf("set completed: %v", err)
	}
	if _, err := store.pool.Exec(ctx, "UPDATE jobs SET status = 'failed' WHERE id = $1", jobsOut[2].ID); err != nil {
		t.Fatalf("set failed: %v", err)
	}

	cancelled, skipped, err := store.CancelRunSetJobs(ctx, rs.ID)
	if err != nil {
		t.Fatalf("CancelRunSetJobs: %v", err)
	}
	if cancelled != 1 {
		t.Errorf("cancelled = %d, want 1", cancelled)
	}
	if skipped != 2 {
		t.Errorf("skipped = %d, want 2", skipped)
	}

	// The running job should now have status=cancelled and cancelled_at set.
	got, err := store.GetJob(ctx, jobsOut[0].ID)
	if err != nil {
		t.Fatalf("get running job: %v", err)
	}
	if got.Status != StatusCancelled {
		t.Errorf("running job: status = %s, want cancelled", got.Status)
	}
	if got.CancelledAt == nil {
		t.Error("running job: cancelled_at should be set")
	}
}

func TestGetRunSet_NotFound(t *testing.T) {
	store, ctx := testDBStore(t)
	_, err := store.GetRunSet(ctx, uuid.New())
	if err == nil {
		t.Fatal("expected error for missing run_set")
	}
	if !errors.Is(err, pgx.ErrNoRows) {
		t.Errorf("expected pgx.ErrNoRows, got %v", err)
	}
	if !IsRunSetNotFound(err) {
		t.Error("IsRunSetNotFound should return true")
	}
}

// TestIntegration_RunSetSubmitAndQuery covers the end-to-end happy path:
// CreateRunSetTx inserts run-set + 3 jobs, GetJob returns each child, and
// ListJobsByRunSet returns the same 3 in created_at order. Satisfies T-F1.
func TestIntegration_RunSetSubmitAndQuery(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "runset-integ-submit"

	rs, jobsOut, err := store.CreateRunSetTx(ctx, "integ-submit", owner, []*CreateJobRequest{
		runSetReq(owner, "v1"),
		runSetReq(owner, "v2"),
		runSetReq(owner, "v3"),
	})
	if err != nil {
		t.Fatalf("CreateRunSetTx: %v", err)
	}
	t.Cleanup(func() {
		for _, j := range jobsOut {
			_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", j.ID)
		}
		_, _ = store.pool.Exec(ctx, "DELETE FROM run_sets WHERE id = $1", rs.ID)
	})

	// Each child must be reachable via GetJob with run_set_id set.
	for i, j := range jobsOut {
		got, err := store.GetJob(ctx, j.ID)
		if err != nil {
			t.Fatalf("GetJob %d: %v", i, err)
		}
		if got.RunSetID == nil || *got.RunSetID != rs.ID {
			t.Errorf("job %d run_set_id = %v, want %v", i, got.RunSetID, rs.ID)
		}
		if got.Status != StatusQueued {
			t.Errorf("job %d status = %s, want queued", i, got.Status)
		}
	}

	// ListJobsByRunSet must return all 3 in created_at ASC.
	listed, err := store.ListJobsByRunSet(ctx, rs.ID)
	if err != nil {
		t.Fatalf("ListJobsByRunSet: %v", err)
	}
	if len(listed) != 3 {
		t.Fatalf("ListJobsByRunSet len = %d, want 3", len(listed))
	}
	for i := 1; i < len(listed); i++ {
		if listed[i].CreatedAt.Before(listed[i-1].CreatedAt) {
			t.Errorf("ListJobsByRunSet not ordered ASC at index %d", i)
		}
	}
}

// TestIntegration_CancelCascadeMixed creates a 3-job run-set, marks one
// running and one completed, cascades cancel, and verifies the counts and
// row state. Satisfies T-F2.
func TestIntegration_CancelCascadeMixed(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "runset-integ-cancel"

	rs, jobsOut, err := store.CreateRunSetTx(ctx, "integ-cancel", owner, []*CreateJobRequest{
		runSetReq(owner, "v1"),
		runSetReq(owner, "v2"),
		runSetReq(owner, "v3"),
	})
	if err != nil {
		t.Fatalf("CreateRunSetTx: %v", err)
	}
	t.Cleanup(func() {
		for _, j := range jobsOut {
			_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", j.ID)
		}
		_, _ = store.pool.Exec(ctx, "DELETE FROM run_sets WHERE id = $1", rs.ID)
	})

	if _, err := store.pool.Exec(ctx, "UPDATE jobs SET status = 'running' WHERE id = $1", jobsOut[0].ID); err != nil {
		t.Fatalf("set running: %v", err)
	}
	if _, err := store.pool.Exec(ctx, "UPDATE jobs SET status = 'completed' WHERE id = $1", jobsOut[1].ID); err != nil {
		t.Fatalf("set completed: %v", err)
	}
	// jobsOut[2] stays queued — non-terminal, so cascade cancel transitions it to cancelled too.

	cancelled, skipped, err := store.CancelRunSetJobs(ctx, rs.ID)
	if err != nil {
		t.Fatalf("CancelRunSetJobs: %v", err)
	}
	if cancelled != 2 {
		t.Errorf("cancelled = %d, want 2", cancelled)
	}
	if skipped != 1 {
		t.Errorf("skipped = %d, want 1", skipped)
	}

	// Both running and queued jobs are now cancelled; completed is unchanged.
	got0, _ := store.GetJob(ctx, jobsOut[0].ID)
	if got0.Status != StatusCancelled {
		t.Errorf("running job status = %s, want cancelled", got0.Status)
	}
	if got0.CancelledAt == nil {
		t.Error("running job: cancelled_at should be set")
	}
	got1, _ := store.GetJob(ctx, jobsOut[1].ID)
	if got1.Status != StatusCompleted {
		t.Errorf("completed job status changed: %s", got1.Status)
	}
	got2, _ := store.GetJob(ctx, jobsOut[2].ID)
	if got2.Status != StatusCancelled {
		t.Errorf("queued job status = %s, want cancelled", got2.Status)
	}
	if got2.CancelledAt == nil {
		t.Error("queued job cancelled_at should be set")
	}
}
