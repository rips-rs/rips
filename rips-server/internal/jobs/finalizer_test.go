package jobs

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

func TestFinalizeJob_AtomicAttemptFailureRollsBackNoSSENoAggregation(t *testing.T) {
	ctx := context.Background()
	cat := makeTestCatalog("2026.12.19", "hash-atomic")

	t.Run("completion_rollback_then_retry_succeeds", func(t *testing.T) {
		store := newMemJobStore()
		spy := &spyLedgerAggregator{}
		broker := sse.NewBroker()
		mgr := NewManager(nil, nil, 0, broker, true)
		mgr.store, mgr.aggregator = store, spy
		mgr.SetControlCatalog(cat)

		job, err := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "atomic-comp", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
		if err != nil {
			t.Fatalf("Enqueue: %v", err)
		}
		claimed, err := store.ClaimJob(ctx, uuid.New())
		if err != nil || claimed == nil || claimed.ActiveAttemptID == nil {
			t.Fatalf("ClaimJob: err=%v job=%+v", err, claimed)
		}
		attID := *claimed.ActiveAttemptID

		runID := uuid.New().String()
		ma := buildSyntheticAssurance(runID, cat, engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, "")
		mgr.verifyManifestFn = func(_ context.Context, _, _, _ string) (*engine.ManifestAssurance, error) {
			return ma, nil
		}

		sub := broker.Subscribe(job.ID.String())
		defer broker.Unsubscribe(job.ID.String(), sub)

		store.failAttemptErr = errors.New("db insert attempt failed")
		ev := &engine.ProgressEvent{
			Type: engine.EventRunCompleted, RunID: runID,
			SuccessfulPolicies: 1, ResultQuality: engine.ResultQualityCompleted,
			PublicationStatus: engine.PublicationEligible,
		}
		if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, ev); err == nil {
			t.Fatal("expected retryable error on attempt insert failure")
		}
		mgr.WaitForAggregations()

		got, _ := store.GetJob(ctx, job.ID)
		if got.Status != StatusRunning || got.ActiveAttemptID == nil || *got.ActiveAttemptID != attID {
			t.Fatalf("expected atomic rollback leaving job running with active attempt, got %+v", got)
		}
		if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 0 {
			t.Fatalf("expected 0 attempts after rollback, got %d", len(atts))
		}
		if spy.callCount() != 0 {
			t.Fatalf("expected 0 aggregation calls after rollback, got %d", spy.callCount())
		}
		select {
		case msg := <-sub.Ch():
			t.Fatalf("unexpected SSE event emitted before commit: %+v", msg)
		default:
		}

		// Clear transient error and retry: must commit cleanly, emit SSE, and aggregate once.
		store.failAttemptErr = nil
		if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, ev); err != nil {
			t.Fatalf("retry HandleRemoteCompletionForAttempt: %v", err)
		}
		mgr.WaitForAggregations()

		got, _ = store.GetJob(ctx, job.ID)
		if got.Status != StatusCompleted || got.FinalizedAttemptID == nil || *got.FinalizedAttemptID != attID || got.ActiveAttemptID != nil {
			t.Fatalf("expected committed completion for attempt %s, got %+v", attID, got)
		}
		if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 1 {
			t.Fatalf("expected 1 control attempt, got %d", len(atts))
		}
		if spy.callCount() != 1 {
			t.Fatalf("expected 1 aggregation call after commit, got %d", spy.callCount())
		}
	})

	t.Run("failure_rollback_preserves_panic_file_until_commit", func(t *testing.T) {
		tmp := t.TempDir()
		runsDir := filepath.Join(tmp, "runs")
		_ = os.MkdirAll(runsDir, 0o755)
		store := newMemJobStore()
		broker := sse.NewBroker()
		mgr := NewManager(nil, nil, 0, broker, true)
		mgr.store = store
		mgr.SetOutputDir(tmp)

		job, _ := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "atomic-fail", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
		claimed, _ := store.ClaimJob(ctx, uuid.New())
		attID := *claimed.ActiveAttemptID

		panicPath := filepath.Join(runsDir, job.ID.String()+"_panic.json")
		_ = os.WriteFile(panicPath, []byte(`{"run_id":"`+job.ID.String()+`","occurred_at":"2026-12-28T10:00:00Z","message":"boom","location":"src/lib.rs:9"}`), 0o600)

		store.failAttemptErr = errors.New("attempt insert down")
		failEv := &engine.ProgressEvent{Type: engine.EventRunFailed, Error: "engine exited with code 101"}
		if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, failEv); err == nil {
			t.Fatal("expected error on failure attempt insert rollback")
		}
		if _, err := os.Stat(panicPath); err != nil {
			t.Fatalf("expected panic file preserved on rollback for retry, stat err=%v", err)
		}
		if got, _ := store.GetJob(ctx, job.ID); got.Status != StatusRunning {
			t.Fatalf("expected job still running after failure rollback, got %s", got.Status)
		}

		store.failAttemptErr = nil
		if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, failEv); err != nil {
			t.Fatalf("retry failure commit failed: %v", err)
		}
		if _, err := os.Stat(panicPath); !os.IsNotExist(err) {
			t.Fatalf("expected panic file deleted after committed failure, stat err=%v", err)
		}
		if got, _ := store.GetJob(ctx, job.ID); got.Status != StatusFailed {
			t.Fatalf("expected failed status after retry, got %s", got.Status)
		}
	})
}

func TestFinalizeJob_DuplicateDeliveryIsIdempotent(t *testing.T) {
	ctx := context.Background()
	cat := makeTestCatalog("2026.12.19", "hash-dup")
	store := newMemJobStore()
	spy := &spyLedgerAggregator{}
	broker := sse.NewBroker()
	mgr := NewManager(nil, nil, 0, broker, true)
	mgr.store, mgr.aggregator = store, spy
	mgr.SetControlCatalog(cat)

	job, _ := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "dup-delivery", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
	claimed, _ := store.ClaimJob(ctx, uuid.New())
	attID := *claimed.ActiveAttemptID
	runID := uuid.New().String()
	ma := buildSyntheticAssurance(runID, cat, engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, "")
	mgr.verifyManifestFn = func(_ context.Context, _, _, _ string) (*engine.ManifestAssurance, error) {
		return ma, nil
	}

	sub := broker.Subscribe(job.ID.String())
	defer broker.Unsubscribe(job.ID.String(), sub)
	ev := &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: runID, SuccessfulPolicies: 1,
		ResultQuality: engine.ResultQualityCompleted, PublicationStatus: engine.PublicationEligible,
	}

	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, ev); err != nil {
		t.Fatalf("first delivery failed: %v", err)
	}
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, ev); err != nil {
		t.Fatalf("duplicate delivery must be idempotent (nil err), got: %v", err)
	}
	// Conflicting run_failed for same finalized attempt must be rejected as stale.
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, &engine.ProgressEvent{Type: engine.EventRunFailed, RunID: runID, Error: "late failure"}); !errors.Is(err, ErrStaleAttempt) {
		t.Fatalf("conflicting run_failed on finalized attempt: got %v, want ErrStaleAttempt", err)
	}
	mgr.WaitForAggregations()

	if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 1 {
		t.Fatalf("expected exactly 1 attempt row after duplicate delivery, got %d", len(atts))
	}
	if spy.callCount() != 1 {
		t.Fatalf("expected exactly 1 aggregation call after duplicate delivery, got %d", spy.callCount())
	}
}

func TestFinalizeJob_LateWorkerAfterReapTimeoutRejected(t *testing.T) {
	ctx := context.Background()
	cat := makeTestCatalog("2026.12.19", "hash-reap")
	store := newMemJobStore()
	spy := &spyLedgerAggregator{}
	broker := sse.NewBroker()
	mgr := NewManager(nil, nil, 0, broker, true)
	mgr.store, mgr.aggregator = store, spy
	mgr.SetControlCatalog(cat)

	job, _ := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "reaped-job", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
	claimed, _ := store.ClaimJob(ctx, uuid.New())
	oldAttempt := *claimed.ActiveAttemptID

	// Simulate MarkStaleWorkers reaping the job (failed, active_attempt_id=NULL, finalized_attempt_id=NULL).
	store.mu.Lock()
	sj := store.jobs[job.ID]
	now := time.Now()
	reapMsg := staleWorkerErrorMessage
	rqFail, psBlocked := engine.ResultQualityFailed, engine.PublicationBlocked
	sj.Status = StatusFailed
	sj.CompletedAt = &now
	sj.ErrorMessage = &reapMsg
	sj.ResultQuality = &rqFail
	sj.PublicationStatus = &psBlocked
	sj.ActiveAttemptID = nil
	sj.FinalizedAttemptID = nil
	store.mu.Unlock()

	runID := uuid.New().String()
	ma := buildSyntheticAssurance(runID, cat, engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, "")
	mgr.verifyManifestFn = func(_ context.Context, _, _, _ string) (*engine.ManifestAssurance, error) {
		return ma, nil
	}
	sub := broker.Subscribe(job.ID.String())
	defer broker.Unsubscribe(job.ID.String(), sub)

	compEv := &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: runID, SuccessfulPolicies: 1,
		ResultQuality: engine.ResultQualityCompleted, PublicationStatus: engine.PublicationEligible,
	}
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &oldAttempt, compEv); !errors.Is(err, ErrStaleAttempt) {
		t.Fatalf("late completion with old attempt: got %v, want ErrStaleAttempt", err)
	}
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, nil, compEv); !errors.Is(err, ErrStaleAttempt) {
		t.Fatalf("late completion without attempt header after reap: got %v, want ErrStaleAttempt", err)
	}
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &oldAttempt, &engine.ProgressEvent{Type: engine.EventRunFailed, Error: "late fail"}); !errors.Is(err, ErrStaleAttempt) {
		t.Fatalf("late failure with old attempt after reap: got %v, want ErrStaleAttempt", err)
	}
	mgr.WaitForAggregations()

	got, _ := store.GetJob(ctx, job.ID)
	if got.Status != StatusFailed || derefStr(got.ErrorMessage) != staleWorkerErrorMessage {
		t.Fatalf("reaped job mutated: status=%s err=%q", got.Status, derefStr(got.ErrorMessage))
	}
	if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 0 {
		t.Fatalf("expected 0 attempts appended for stale late worker, got %d", len(atts))
	}
	if spy.callCount() != 0 {
		t.Fatalf("expected 0 aggregation calls for stale late worker, got %d", spy.callCount())
	}
	select {
	case msg := <-sub.Ch():
		t.Fatalf("unexpected SSE event for stale late worker: %+v", msg)
	default:
	}
}

func TestHandleRemoteCompletionForAttempt_StaleAttemptCannotCancelActiveDeferral(t *testing.T) {
	ctx := context.Background()
	cat := makeTestCatalog("2026.12.19", "hash-defer")
	store := newMemJobStore()
	mgr := NewManager(nil, nil, 0, sse.NewBroker(), true)
	mgr.store = store
	mgr.SetControlCatalog(cat)

	job, _ := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "defer-boundary", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
	claimed, _ := store.ClaimJob(ctx, uuid.New())
	activeAttempt := *claimed.ActiveAttemptID
	staleAttempt := uuid.New()
	_ = store.SetJobTotals(ctx, job.ID, 2, 10)

	// Schedule deferred run_failed for activeAttempt in a goroutine because
	// deferral now waits synchronously and returns the final outcome/error (#848).
	mgr.deferralWindowOverride = 120 * time.Millisecond
	deferDone := make(chan error, 1)
	go func() {
		deferDone <- mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &activeAttempt, &engine.ProgressEvent{Type: engine.EventRunFailed, Error: "transient"})
	}()
	deadline := time.Now().Add(time.Second)
	for {
		mgr.pendingFailuresMu.Lock()
		_, registered := mgr.pendingFailures[job.ID]
		mgr.pendingFailuresMu.Unlock()
		if registered {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("timed out waiting for deferred failure registration")
		}
		time.Sleep(2 * time.Millisecond)
	}

	// Stale attempt A0 sends run_completed: must return ErrStaleAttempt and leave A1's deferral intact.
	runID := uuid.New().String()
	ma := buildSyntheticAssurance(runID, cat, engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, "")
	mgr.verifyManifestFn = func(_ context.Context, _, _, _ string) (*engine.ManifestAssurance, error) {
		return ma, nil
	}
	compEv := &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: runID, SuccessfulPolicies: 1,
		ResultQuality: engine.ResultQualityCompleted, PublicationStatus: engine.PublicationEligible,
	}
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &staleAttempt, compEv); !errors.Is(err, ErrStaleAttempt) {
		t.Fatalf("stale completion: got %v, want ErrStaleAttempt", err)
	}
	mgr.pendingFailuresMu.Lock()
	_, stillPending := mgr.pendingFailures[job.ID]
	mgr.pendingFailuresMu.Unlock()
	if !stillPending {
		t.Fatal("stale attempt erroneously cancelled active attempt's deferred failure")
	}

	// Active attempt A1 sends run_completed: cancels A1's deferral and commits cleanly.
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &activeAttempt, compEv); err != nil {
		t.Fatalf("active completion failed: %v", err)
	}
	select {
	case err := <-deferDone:
		if err != nil {
			t.Fatalf("cancelled deferred failure returned %v, want nil", err)
		}
	case <-time.After(time.Second):
		t.Fatal("timed out waiting for cancelled deferred failure goroutine")
	}
	got, _ := store.GetJob(ctx, job.ID)
	if got.Status != StatusCompleted || got.FinalizedAttemptID == nil || *got.FinalizedAttemptID != activeAttempt {
		t.Fatalf("expected active completion committed, got %+v", got)
	}
}

func TestFinalizeJob_DeferredFailurePropagatesPersistenceErrorAndRetries(t *testing.T) {
	ctx := context.Background()
	store := newMemJobStore()
	broker := sse.NewBroker()
	mgr := NewManager(nil, nil, 0, broker, true)
	mgr.store = store
	mgr.deferralWindowOverride = 40 * time.Millisecond

	job, err := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "deferred-err", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
	if err != nil {
		t.Fatalf("Enqueue: %v", err)
	}
	claimed, err := store.ClaimJob(ctx, uuid.New())
	if err != nil || claimed == nil || claimed.ActiveAttemptID == nil {
		t.Fatalf("ClaimJob: err=%v job=%+v", err, claimed)
	}
	attID := *claimed.ActiveAttemptID
	if err := store.SetJobTotals(ctx, job.ID, 2, 10); err != nil {
		t.Fatalf("SetJobTotals: %v", err)
	}

	sub := broker.Subscribe(job.ID.String())
	defer broker.Unsubscribe(job.ID.String(), sub)

	store.failAttemptErr = errors.New("attempt insert down")
	failEv := &engine.ProgressEvent{Type: engine.EventRunFailed, Error: "boom"}
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, failEv); err == nil {
		t.Fatal("expected deferred persistence error to be returned for retry, got nil")
	}

	got, _ := store.GetJob(ctx, job.ID)
	if got.Status != StatusRunning || got.ActiveAttemptID == nil || *got.ActiveAttemptID != attID {
		t.Fatalf("expected job to remain running with active attempt after deferred rollback, got %+v", got)
	}
	if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 0 {
		t.Fatalf("expected 0 control attempts after deferred rollback, got %d", len(atts))
	}
	mgr.pendingFailuresMu.Lock()
	pendingLen := len(mgr.pendingFailures)
	mgr.pendingFailuresMu.Unlock()
	if pendingLen != 0 {
		t.Fatalf("expected pendingFailures cleared after deferred error, got %d", pendingLen)
	}
	select {
	case msg := <-sub.Ch():
		t.Fatalf("unexpected SSE emitted after failed deferred commit: %+v", msg)
	default:
	}

	// Retry once DB recovers: must succeed, persist 1 attempt, and emit terminal SSE.
	store.failAttemptErr = nil
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, failEv); err != nil {
		t.Fatalf("retry deferred failure failed: %v", err)
	}
	got, _ = store.GetJob(ctx, job.ID)
	if got.Status != StatusFailed || got.FinalizedAttemptID == nil || *got.FinalizedAttemptID != attID {
		t.Fatalf("expected committed failure on retry, got %+v", got)
	}
	if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 1 {
		t.Fatalf("expected 1 control attempt after retry, got %d", len(atts))
	}
	sawFailed := false
	for !sawFailed {
		select {
		case msg, ok := <-sub.Ch():
			if !ok {
				t.Fatal("SSE channel closed before failed event")
			}
			if msg.Name == "failed" {
				sawFailed = true
			}
		case <-time.After(time.Second):
			t.Fatal("timed out waiting for failed SSE event after retry")
		}
	}
}

func TestFinalizeJob_RejectsMissingAttemptAndUnclaimedQueuedJobs(t *testing.T) {
	ctx := context.Background()
	cat := makeTestCatalog("2026.12.19", "hash-strict-owner")
	store := newMemJobStore()
	broker := sse.NewBroker()
	mgr := NewManager(nil, nil, 0, broker, true)
	mgr.store = store
	mgr.SetControlCatalog(cat)

	// 1. Claimed running job must reject nil and uuid.Nil attempt IDs.
	runningJob, err := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "running-no-att", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
	if err != nil {
		t.Fatalf("Enqueue runningJob: %v", err)
	}
	claimed, err := store.ClaimJob(ctx, uuid.New())
	if err != nil || claimed == nil || claimed.ActiveAttemptID == nil {
		t.Fatalf("ClaimJob: err=%v job=%+v", err, claimed)
	}
	runID := uuid.New().String()
	ma := buildSyntheticAssurance(runID, cat, engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, "")
	mgr.verifyManifestFn = func(_ context.Context, _, _, _ string) (*engine.ManifestAssurance, error) {
		return ma, nil
	}
	sub := broker.Subscribe(runningJob.ID.String())
	defer broker.Unsubscribe(runningJob.ID.String(), sub)

	nilUUID := uuid.Nil
	failEv := &engine.ProgressEvent{Type: engine.EventRunFailed, Error: "unauthorized"}
	compEv := &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: runID, SuccessfulPolicies: 1,
		ResultQuality: engine.ResultQualityCompleted, PublicationStatus: engine.PublicationEligible,
	}
	for _, bad := range []*uuid.UUID{nil, &nilUUID} {
		if err := mgr.HandleRemoteCompletionForAttempt(ctx, runningJob.ID, bad, failEv); !errors.Is(err, ErrStaleAttempt) {
			t.Fatalf("running fail bad attempt %v: got %v, want ErrStaleAttempt", bad, err)
		}
		if err := mgr.HandleRemoteCompletionForAttempt(ctx, runningJob.ID, bad, compEv); !errors.Is(err, ErrStaleAttempt) {
			t.Fatalf("running complete bad attempt %v: got %v, want ErrStaleAttempt", bad, err)
		}
		if err := mgr.HandleRemoteProgressForAttempt(ctx, runningJob.ID, bad, []*engine.ProgressEvent{failEv}); !errors.Is(err, ErrStaleAttempt) {
			t.Fatalf("running progress bad attempt %v: got %v, want ErrStaleAttempt", bad, err)
		}
	}
	if out, _, err := store.FinalizeJob(ctx, FinalizeJobRequest{
		JobID: runningJob.ID, AttemptID: nil, TargetStatus: StatusFailed, ErrorMessage: "no-att",
	}); err != nil || out != FinalizeStaleAttempt {
		t.Fatalf("direct FinalizeJob running nil attempt: out=%v err=%v", out, err)
	}
	gotRunning, _ := store.GetJob(ctx, runningJob.ID)
	if gotRunning.Status != StatusRunning || gotRunning.ActiveAttemptID == nil || *gotRunning.ActiveAttemptID != *claimed.ActiveAttemptID {
		t.Fatalf("running job mutated by unauthorized attempt: %+v", gotRunning)
	}
	if atts, _ := store.ListControlAttempts(ctx, runningJob.ID); len(atts) != 0 {
		t.Fatalf("expected 0 attempts on running job, got %d", len(atts))
	}
	select {
	case msg := <-sub.Ch():
		t.Fatalf("unexpected SSE on running job: %+v", msg)
	default:
	}

	// 2. Unclaimed queued job must reject arbitrary and nil attempt IDs.
	queuedJob, err := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "queued-unclaimed", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
	if err != nil {
		t.Fatalf("Enqueue queuedJob: %v", err)
	}
	arbitraryAtt := uuid.New()
	for _, bad := range []*uuid.UUID{nil, &arbitraryAtt} {
		if err := mgr.HandleRemoteCompletionForAttempt(ctx, queuedJob.ID, bad, failEv); !errors.Is(err, ErrStaleAttempt) {
			t.Fatalf("queued fail attempt %v: got %v, want ErrStaleAttempt", bad, err)
		}
		if err := mgr.HandleRemoteCompletionForAttempt(ctx, queuedJob.ID, bad, compEv); !errors.Is(err, ErrStaleAttempt) {
			t.Fatalf("queued complete attempt %v: got %v, want ErrStaleAttempt", bad, err)
		}
		if err := mgr.HandleRemoteProgressForAttempt(ctx, queuedJob.ID, bad, []*engine.ProgressEvent{{Type: engine.EventPhase, Phase: "init"}}); !errors.Is(err, ErrStaleAttempt) {
			t.Fatalf("queued progress attempt %v: got %v, want ErrStaleAttempt", bad, err)
		}
	}
	if out, _, err := store.FinalizeJob(ctx, FinalizeJobRequest{
		JobID: queuedJob.ID, AttemptID: &arbitraryAtt, TargetStatus: StatusFailed, ErrorMessage: "unclaimed",
	}); err != nil || out != FinalizeStaleAttempt {
		t.Fatalf("direct FinalizeJob queued arbitrary attempt: out=%v err=%v", out, err)
	}
	gotQueued, _ := store.GetJob(ctx, queuedJob.ID)
	if gotQueued.Status != StatusQueued {
		t.Fatalf("queued job mutated: status=%s", gotQueued.Status)
	}
	if atts, _ := store.ListControlAttempts(ctx, queuedJob.ID); len(atts) != 0 {
		t.Fatalf("expected 0 attempts on queued job, got %d", len(atts))
	}

	// 3. Finalized job rejects non-terminal progress even with finalized attempt ID.
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, runningJob.ID, claimed.ActiveAttemptID, compEv); err != nil {
		t.Fatalf("valid completion failed: %v", err)
	}
	if err := mgr.HandleRemoteProgressForAttempt(ctx, runningJob.ID, claimed.ActiveAttemptID, []*engine.ProgressEvent{{Type: engine.EventPhase, Phase: "late"}}); !errors.Is(err, ErrStaleAttempt) {
		t.Fatalf("non-terminal progress on finalized job: got %v, want ErrStaleAttempt", err)
	}
}

func TestFinalizeJob_DeferredFailureNotAcknowledgedWhenCompletionFails(t *testing.T) {
	ctx := context.Background()
	cat := makeTestCatalog("2026.12.19", "hash-defer-comp-err")
	store := newMemJobStore()
	broker := sse.NewBroker()
	mgr := NewManager(nil, nil, 0, broker, true)
	mgr.store = store
	mgr.SetControlCatalog(cat)
	mgr.deferralWindowOverride = 200 * time.Millisecond

	job, err := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "defer-comp-err", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
	if err != nil {
		t.Fatalf("Enqueue: %v", err)
	}
	claimed, err := store.ClaimJob(ctx, uuid.New())
	if err != nil || claimed == nil || claimed.ActiveAttemptID == nil {
		t.Fatalf("ClaimJob: err=%v job=%+v", err, claimed)
	}
	attID := *claimed.ActiveAttemptID
	if err := store.SetJobTotals(ctx, job.ID, 2, 10); err != nil {
		t.Fatalf("SetJobTotals: %v", err)
	}

	sub := broker.Subscribe(job.ID.String())
	defer broker.Unsubscribe(job.ID.String(), sub)

	deferDone := make(chan error, 1)
	go func() {
		deferDone <- mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, &engine.ProgressEvent{Type: engine.EventRunFailed, Error: "transient"})
	}()
	deadline := time.Now().Add(time.Second)
	for {
		mgr.pendingFailuresMu.Lock()
		_, registered := mgr.pendingFailures[job.ID]
		mgr.pendingFailuresMu.Unlock()
		if registered {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("timed out waiting for deferred failure registration")
		}
		time.Sleep(2 * time.Millisecond)
	}

	runID := uuid.New().String()
	ma := buildSyntheticAssurance(runID, cat, engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, "")
	mgr.verifyManifestFn = func(_ context.Context, _, _, _ string) (*engine.ManifestAssurance, error) {
		return ma, nil
	}
	compEv := &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: runID, SuccessfulPolicies: 1,
		ResultQuality: engine.ResultQualityCompleted, PublicationStatus: engine.PublicationEligible,
	}

	store.failAttemptErr = errors.New("insert down")
	compErr := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, compEv)
	if compErr == nil {
		t.Fatal("expected completion error on attempt insert failure, got nil")
	}
	select {
	case failErr := <-deferDone:
		if failErr == nil {
			t.Fatal("deferred failure caller received nil despite completion insert failure")
		}
	case <-time.After(time.Second):
		t.Fatal("timed out waiting for deferred failure error propagation")
	}

	got, _ := store.GetJob(ctx, job.ID)
	if got.Status != StatusRunning || got.ActiveAttemptID == nil || *got.ActiveAttemptID != attID {
		t.Fatalf("expected job to remain running with active attempt, got %+v", got)
	}
	if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 0 {
		t.Fatalf("expected 0 control attempts after rollback, got %d", len(atts))
	}
	select {
	case msg := <-sub.Ch():
		t.Fatalf("unexpected SSE emitted before commit: %+v", msg)
	default:
	}

	// Clearing the transient error allows a clean completion retry.
	store.failAttemptErr = nil
	if err := mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, &attID, compEv); err != nil {
		t.Fatalf("retry completion failed: %v", err)
	}
	got, _ = store.GetJob(ctx, job.ID)
	if got.Status != StatusCompleted || got.FinalizedAttemptID == nil || *got.FinalizedAttemptID != attID {
		t.Fatalf("expected committed completion on retry, got %+v", got)
	}
	if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 1 {
		t.Fatalf("expected 1 control attempt after retry, got %d", len(atts))
	}
}

func TestHandleRemoteProgressForAttempt_RejectsEventsAfterTerminalWithoutMutation(t *testing.T) {
	ctx := context.Background()
	cat := makeTestCatalog("2026.12.19", "hash-batch-order")
	store := newMemJobStore()
	broker := sse.NewBroker()
	mgr := NewManager(nil, nil, 0, broker, true)
	mgr.store = store
	mgr.SetControlCatalog(cat)

	job, err := mgr.Enqueue(ctx, &CreateJobRequest{RunName: "batch-order", Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
	if err != nil {
		t.Fatalf("Enqueue: %v", err)
	}
	claimed, err := store.ClaimJob(ctx, uuid.New())
	if err != nil || claimed == nil || claimed.ActiveAttemptID == nil {
		t.Fatalf("ClaimJob: err=%v job=%+v", err, claimed)
	}
	attID := *claimed.ActiveAttemptID
	if err := store.SetJobTotals(ctx, job.ID, 2, 10); err != nil {
		t.Fatalf("SetJobTotals: %v", err)
	}

	runID := uuid.New().String()
	ma := buildSyntheticAssurance(runID, cat, engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, "")
	mgr.verifyManifestFn = func(_ context.Context, _, _, _ string) (*engine.ManifestAssurance, error) {
		return ma, nil
	}
	sub := broker.Subscribe(job.ID.String())
	defer broker.Unsubscribe(job.ID.String(), sub)

	compEv := &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: runID, SuccessfulPolicies: 1,
		ResultQuality: engine.ResultQualityCompleted, PublicationStatus: engine.PublicationEligible,
	}
	badBatch := []*engine.ProgressEvent{
		compEv,
		{Type: engine.EventRunStarted, RunID: runID, TotalBlocks: 999, TotalPolicies: 999},
	}
	if err := mgr.HandleRemoteProgressForAttempt(ctx, job.ID, &attID, badBatch); !errors.Is(err, ErrInvalidProgressBatch) {
		t.Fatalf("trailing run_started batch: got %v, want ErrInvalidProgressBatch", err)
	}

	got, _ := store.GetJob(ctx, job.ID)
	if got.Status != StatusRunning || got.BlocksTotal == nil || *got.BlocksTotal != 2 || got.PoliciesTotal == nil || *got.PoliciesTotal != 10 {
		t.Fatalf("bad batch mutated job: status=%s blocks=%v policies=%v", got.Status, got.BlocksTotal, got.PoliciesTotal)
	}
	if atts, _ := store.ListControlAttempts(ctx, job.ID); len(atts) != 0 {
		t.Fatalf("expected 0 control attempts after rejected batch, got %d", len(atts))
	}
	select {
	case msg := <-sub.Ch():
		t.Fatalf("unexpected SSE emitted for rejected batch: %+v", msg)
	default:
	}

	// Clean terminal batch commits, and subsequent direct store totals/progress writes are ignored.
	if err := mgr.HandleRemoteProgressForAttempt(ctx, job.ID, &attID, []*engine.ProgressEvent{compEv}); err != nil {
		t.Fatalf("clean terminal batch failed: %v", err)
	}
	if err := store.SetJobTotals(ctx, job.ID, 999, 999); err != nil {
		t.Fatalf("SetJobTotals after completion: %v", err)
	}
	if err := store.UpdateJobProgress(ctx, job.ID, "late-phase", 99, 99); err != nil {
		t.Fatalf("UpdateJobProgress after completion: %v", err)
	}
	got, _ = store.GetJob(ctx, job.ID)
	if got.Status != StatusCompleted || got.BlocksTotal == nil || *got.BlocksTotal != 2 || got.CurrentPhase != nil {
		t.Fatalf("finalized job mutated by late totals/progress: status=%s blocks=%v phase=%v", got.Status, got.BlocksTotal, got.CurrentPhase)
	}
}
