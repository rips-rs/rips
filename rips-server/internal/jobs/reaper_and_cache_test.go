package jobs

import (
	"context"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

type stubStaleWorkerReaper struct {
	staleCount   int64
	reapedJobIDs []uuid.UUID
	err          error
}

func (s *stubStaleWorkerReaper) MarkStaleWorkers(_ context.Context, _ int) (int64, []uuid.UUID, error) {
	return s.staleCount, s.reapedJobIDs, s.err
}

func TestReapOnce_EvictsResultCacheAndPublishesSSEFailed(t *testing.T) {
	cache := NewResultCache()
	broker := sse.NewBroker()

	jobA := uuid.New()
	jobB := uuid.New()
	m1 := uint32(1)
	cache.Store(jobA.String(), &engine.ProgressEvent{Type: engine.EventBlockMonthResult, BlockID: "B1", Month: &m1})
	cache.StoreDirectionChange(jobA.String(), &engine.ProgressEvent{Type: engine.EventDirectionChange, Kind: "av_inflection", BlockID: "B1", Month: &m1})
	cache.Store(jobB.String(), &engine.ProgressEvent{Type: engine.EventBlockMonthResult, BlockID: "B1", Month: &m1})

	subA := broker.Subscribe(jobA.String())
	defer broker.Unsubscribe(jobA.String(), subA)
	subB := broker.Subscribe(jobB.String())
	defer broker.Unsubscribe(jobB.String(), subB)

	// Even when staleCount == 0 (worker was already marked offline on an earlier
	// tick), reaped orphaned job IDs must still be evicted and fail-published.
	reaper := &stubStaleWorkerReaper{
		staleCount:   0,
		reapedJobIDs: []uuid.UUID{jobA, jobB},
	}
	reapOnce(context.Background(), reaper, ledger.NewErrorWriter(nil), cache, broker)

	if cache.GetJob(jobA.String()) != nil || cache.GetDirectionChanges(jobA.String()) != nil {
		t.Fatalf("expected ResultCache evicted for reaped jobA")
	}
	if cache.GetJob(jobB.String()) != nil {
		t.Fatalf("expected ResultCache evicted for reaped jobB")
	}

	for name, ch := range map[string]<-chan sse.Event{"jobA": subA.Ch(), "jobB": subB.Ch()} {
		select {
		case ev, ok := <-ch:
			if !ok {
				t.Fatalf("%s SSE channel closed without receiving failed event", name)
			}
			if ev.Name != "failed" {
				t.Errorf("%s SSE event = %q, want failed", name, ev.Name)
			}
		case <-time.After(time.Second):
			t.Fatalf("timed out waiting for %s SSE failed event", name)
		}
		select {
		case _, ok := <-ch:
			if ok {
				t.Errorf("%s SSE channel remained open after PublishComplete", name)
			}
		case <-time.After(time.Second):
			t.Fatalf("timed out waiting for %s SSE channel close", name)
		}
	}
}

func TestEnqueue_InsertsDirectlyAsQueuedAndSweepsLegacyPending(t *testing.T) {
	ctx := context.Background()
	memStore := newMemJobStore()
	mgr := &Manager{
		store:                memStore,
		ResultCache:          NewResultCache(),
		acceptsRemoteWorkers: true,
	}

	job, err := mgr.Enqueue(ctx, runSetReq("alice", "direct-queued"))
	if err != nil {
		t.Fatalf("Enqueue: %v", err)
	}
	if job.Status != StatusQueued {
		t.Fatalf("job.Status = %q, want %q", job.Status, StatusQueued)
	}
	stored, err := memStore.GetJob(ctx, job.ID)
	if err != nil {
		t.Fatalf("GetJob: %v", err)
	}
	if stored.Status != StatusQueued {
		t.Fatalf("stored.Status = %q, want %q", stored.Status, StatusQueued)
	}

	// Simulate a legacy row stuck in StatusPending before restart and ensure
	// MarkStaleQueuedJobs sweeps both pending and queued rows.
	legacy, err := memStore.CreateJob(ctx, runSetReq("alice", "legacy-pending"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	if err := memStore.UpdateJobStatus(ctx, legacy.ID, StatusPending); err != nil {
		t.Fatalf("UpdateJobStatus(pending): %v", err)
	}

	swept, err := memStore.MarkStaleQueuedJobs(ctx)
	if err != nil {
		t.Fatalf("MarkStaleQueuedJobs: %v", err)
	}
	if swept != 2 {
		t.Fatalf("swept = %d, want 2 (1 queued + 1 legacy pending)", swept)
	}
	gotLegacy, _ := memStore.GetJob(ctx, legacy.ID)
	if gotLegacy.Status != StatusFailed {
		t.Fatalf("legacy pending job status = %q, want failed", gotLegacy.Status)
	}
}

func TestResultCache_DirectionChangesBounded(t *testing.T) {
	cache := NewResultCache()
	jobID := uuid.New().String()
	total := maxDirectionChangesPerJob + 250
	for i := 0; i < total; i++ {
		m := uint32(i)
		cache.StoreDirectionChange(jobID, &engine.ProgressEvent{
			Type:    engine.EventDirectionChange,
			Kind:    "av_inflection",
			BlockID: "B1",
			Month:   &m,
		})
	}
	got := cache.GetDirectionChanges(jobID)
	if len(got) != maxDirectionChangesPerJob {
		t.Fatalf("len(dirChanges) = %d, want bounded %d", len(got), maxDirectionChangesPerJob)
	}
	wantFirst := uint32(total - maxDirectionChangesPerJob)
	wantLast := uint32(total - 1)
	if got[0].Month != wantFirst || got[len(got)-1].Month != wantLast {
		t.Fatalf("retained months = [%d..%d], want [%d..%d]", got[0].Month, got[len(got)-1].Month, wantFirst, wantLast)
	}
}
