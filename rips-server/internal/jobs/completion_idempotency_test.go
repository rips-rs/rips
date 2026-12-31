package jobs

import (
	"testing"
)

// Regression (#848): once a failure attempt has been committed to PostgreSQL,
// a late completion without a new claimed attempt must be rejected as stale
// (strict single-commit per attempt), keeping status="failed" coherent.
func TestUpdateJobCompletion_StrictSingleCommitPerAttempt(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "strict-single-commit"

	job, err := store.CreateJob(ctx, runSetReq(owner, "completion-test"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	t.Cleanup(func() {
		_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", job.ID)
	})

	claimed, err := store.ClaimLocalJob(ctx)
	if err != nil || claimed == nil || claimed.ActiveAttemptID == nil {
		t.Fatalf("ClaimLocalJob: err=%v job=%+v", err, claimed)
	}
	attID := *claimed.ActiveAttemptID

	out, _, err := store.FinalizeJob(ctx, FinalizeJobRequest{
		JobID:        job.ID,
		AttemptID:    &attID,
		TargetStatus: StatusFailed,
		ErrorMessage: "engine exited with code 1",
	})
	if err != nil || out != FinalizeApplied {
		t.Fatalf("FinalizeJob(failed): out=%v err=%v", out, err)
	}

	// Without a new attempt, a late completion must NOT overwrite the committed failure.
	out, _, err = store.FinalizeJob(ctx, FinalizeJobRequest{
		JobID:        job.ID,
		AttemptID:    &attID,
		TargetStatus: StatusCompleted,
		RunID:        "test-run-id",
		Successful:   10000,
		Transactions: 19819,
		ElapsedMs:    1813,
		ManifestPath: "output/runs/test-run-id.json",
	})
	if err != nil || out != FinalizeStaleAttempt {
		t.Fatalf("FinalizeJob(late completed): out=%v err=%v, want FinalizeStaleAttempt", out, err)
	}

	got, err := store.GetJob(ctx, job.ID)
	if err != nil {
		t.Fatalf("GetJob: %v", err)
	}

	if got.Status != StatusFailed {
		t.Errorf("status = %q, want failed (stale completion must not overwrite committed failure)", got.Status)
	}
	if got.ErrorMessage == nil || *got.ErrorMessage != "engine exited with code 1" {
		t.Errorf("error_message = %v, want engine exited with code 1", got.ErrorMessage)
	}
}
