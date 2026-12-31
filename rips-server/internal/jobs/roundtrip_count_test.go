package jobs

import (
	"context"
	"sync/atomic"
	"testing"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

type countingJobStore struct {
	*memJobStore
	getJobCalls      atomic.Int32
	isCancelledCalls atomic.Int32
}

func (c *countingJobStore) GetJob(ctx context.Context, id uuid.UUID) (*Job, error) {
	c.getJobCalls.Add(1)
	return c.memJobStore.GetJob(ctx, id)
}

func (c *countingJobStore) IsJobCancelled(ctx context.Context, id uuid.UUID) (bool, error) {
	c.isCancelledCalls.Add(1)
	return c.memJobStore.IsJobCancelled(ctx, id)
}

func (c *countingJobStore) resetCounts() {
	c.getJobCalls.Store(0)
	c.isCancelledCalls.Store(0)
}

func TestManager_CollapsedPostgresRoundTrips(t *testing.T) {
	ctx := context.Background()
	store := &countingJobStore{memJobStore: newMemJobStore()}
	sink := &fakeErrorSink{}
	mgr := &Manager{
		store:       store,
		ResultCache: NewResultCache(),
		errWriter:   ledger.NewErrorWriterFromSink(sink),
	}

	// Seed a running job that has reported totals (blocks_total > 0).
	j, err := store.CreateJob(ctx, &CreateJobRequest{
		RunName:        "rt-test",
		Owner:          "alice",
		ProjectionDate: "2026-01-01",
		ContractFile:   "contracts.csv",
	}, nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	claimed1, err := store.ClaimJob(ctx, uuid.New())
	if err != nil || claimed1 == nil || claimed1.ActiveAttemptID == nil {
		t.Fatalf("ClaimJob(1): err=%v job=%+v", err, claimed1)
	}
	if err := store.SetJobTotals(ctx, j.ID, 2, 100); err != nil {
		t.Fatalf("SetJobTotals: %v", err)
	}

	// 1. handleEvent(EventValidationError): 1 GetJob, 0 IsJobCancelled (down from 3 round-trips).
	store.resetCounts()
	mgr.handleEvent(ctx, j.ID, &engine.ProgressEvent{
		Type:    engine.EventValidationError,
		Message: "bad field",
	})
	if got := store.getJobCalls.Load(); got != 1 {
		t.Errorf("EventValidationError GetJob calls = %d, want 1", got)
	}
	if got := store.isCancelledCalls.Load(); got != 0 {
		t.Errorf("EventValidationError IsJobCancelled calls = %d, want 0", got)
	}
	if runErrs, _ := sink.counts(); runErrs != 1 {
		t.Errorf("EventValidationError run_errors written = %d, want 1", runErrs)
	}

	// 2. finalizeFailure: 1 GetJob, 0 IsJobCancelled on normal failure (down from 4-5 round-trips).
	store.resetCounts()
	_, _ = mgr.finalizeFailure(ctx, j.ID, nil, claimed1.ActiveAttemptID, &engine.ProgressEvent{
		Type:      engine.EventRunFailed,
		Error:     "boom",
		ElapsedMs: 120,
	}, "engine_run_failed", nil, false)
	if got := store.getJobCalls.Load(); got != 1 {
		t.Errorf("finalizeFailure GetJob calls = %d, want 1", got)
	}
	if got := store.isCancelledCalls.Load(); got != 0 {
		t.Errorf("finalizeFailure IsJobCancelled calls = %d, want 0", got)
	}
	if runErrs, _ := sink.counts(); runErrs != 2 {
		t.Errorf("finalizeFailure run_errors written = %d, want 2", runErrs)
	}

	// 3. finalizeCompletion: 1 GetJob, 0 IsJobCancelled on normal completion (down from 3-4 round-trips).
	j2, err := store.CreateJob(ctx, &CreateJobRequest{
		RunName:        "rt-test-complete",
		Owner:          "alice",
		ProjectionDate: "2026-01-01",
		ContractFile:   "contracts.csv",
	}, nil, nil)
	if err != nil {
		t.Fatalf("CreateJob(2): %v", err)
	}
	claimed2, err := store.ClaimJob(ctx, uuid.New())
	if err != nil || claimed2 == nil || claimed2.ActiveAttemptID == nil {
		t.Fatalf("ClaimJob(2): err=%v job=%+v", err, claimed2)
	}
	store.resetCounts()
	_, _ = mgr.finalizeCompletion(ctx, j2.ID, nil, claimed2.ActiveAttemptID, "", &engine.ProgressEvent{
		Type:               engine.EventRunCompleted,
		RunID:              uuid.New().String(),
		SuccessfulPolicies: 10,
		ElapsedMs:          50,
	})
	if got := store.getJobCalls.Load(); got != 1 {
		t.Errorf("finalizeCompletion GetJob calls = %d, want 1", got)
	}
	if got := store.isCancelledCalls.Load(); got != 0 {
		t.Errorf("finalizeCompletion IsJobCancelled calls = %d, want 0", got)
	}
}
