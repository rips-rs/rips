package jobs

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

func writeFastCompleteEngineScript(t *testing.T, execDir string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell fake-engine script skipped on Windows")
	}
	scriptPath := filepath.Join(t.TempDir(), "fast-rips-engine.sh")
	// Lightweight POSIX shell stub so 50 invocations under `go test -race`
	// complete in ~150ms without paying Go race-runtime startup 50 times.
	script := fmt.Sprintf(`#!/bin/sh
set -e
f=$(mktemp %q/exec.XXXXXX)
rid="00000000-0000-4000-8000-$(printf '%%012d' $$)"
printf '{"type":"run_started","run_id":"%%s","total_blocks":1,"total_policies":10}\n' "$rid"
printf '{"type":"run_completed","run_id":"%%s","successful_policies":10,"failed_policies":0,"total_transactions":25,"elapsed_ms":1,"manifest_path":"output/runs/%%s.json"}\n' "$rid" "$rid"
`, execDir)
	if err := os.WriteFile(scriptPath, []byte(script), 0755); err != nil {
		t.Fatalf("write fast engine script: %v", err)
	}
	return scriptPath
}

func TestStartupSweep_MarksPreBootQueuedAndRunningFailedBeforeClaim(t *testing.T) {
	ctx := context.Background()
	memStore := newMemJobStore()

	runningJob, err := memStore.CreateJob(ctx, runSetReq("alice", "preboot-running"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob running: %v", err)
	}
	_, _ = memStore.markJobRunning(ctx, runningJob.ID)

	queuedJob, err := memStore.CreateJob(ctx, runSetReq("alice", "preboot-queued"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob queued: %v", err)
	}
	_ = memStore.UpdateJobStatus(ctx, queuedJob.ID, StatusQueued)

	cancelledQueued, err := memStore.CreateJob(ctx, runSetReq("alice", "preboot-cancelled"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob cancelled: %v", err)
	}
	_ = memStore.UpdateJobStatus(ctx, cancelledQueued.ID, StatusQueued)
	_, _ = memStore.CancelJob(ctx, cancelledQueued.ID)

	execDir := t.TempDir()
	fakeBin := writeFastCompleteEngineScript(t, execDir)
	runner := &engine.Runner{
		EngineBinary: fakeBin,
		DataDir:      execDir,
		OutputDir:    execDir,
	}
	mgr := NewManager(nil, runner, 2, sse.NewBroker(), false)
	mgr.store = memStore

	staleRun, staleQueued, err := mgr.SweepStartupJobs(ctx)
	if err != nil {
		t.Fatalf("SweepStartupJobs: %v", err)
	}
	if staleRun != 1 || staleQueued != 1 {
		t.Fatalf("SweepStartupJobs = (running=%d, queued=%d), want (1, 1)", staleRun, staleQueued)
	}

	gotQueued, _ := memStore.GetJob(ctx, queuedJob.ID)
	if gotQueued.Status != StatusFailed {
		t.Fatalf("preboot queued status = %q, want failed", gotQueued.Status)
	}
	if gotQueued.ErrorMessage == nil || *gotQueued.ErrorMessage != "interrupted by server restart" {
		t.Fatalf("preboot queued error_message = %v, want %q", gotQueued.ErrorMessage, "interrupted by server restart")
	}

	gotCancelled, _ := memStore.GetJob(ctx, cancelledQueued.ID)
	if gotCancelled.Status != StatusCancelled {
		t.Fatalf("cancelled job status = %q, want cancelled", gotCancelled.Status)
	}

	// Start WorkerPool and confirm none of the pre-boot jobs are executed.
	poolCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	mgr.Start(poolCtx)
	time.Sleep(50 * time.Millisecond)
	mgr.Stop()

	entries, _ := os.ReadDir(execDir)
	if len(entries) != 0 {
		t.Fatalf("expected 0 executions of swept pre-boot jobs, got %d", len(entries))
	}
}

func TestBurstRunSet50Variants_LocalAndHybridNoDropOrDuplicate(t *testing.T) {
	const variantCount = 50
	const concurrency = 2

	for _, mode := range []string{"local", "hybrid"} {
		t.Run(mode, func(t *testing.T) {
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()

			memStore := newMemJobStore()
			execDir := t.TempDir()
			fakeBin := writeFastCompleteEngineScript(t, execDir)
			runner := &engine.Runner{
				EngineBinary: fakeBin,
				DataDir:      execDir,
				OutputDir:    execDir,
			}
			broker := sse.NewBroker()
			acceptsRemote := mode == "hybrid"

			mgr := NewManager(nil, runner, concurrency, broker, acceptsRemote)
			mgr.store = memStore
			mgr.Start(ctx)
			stopped := false
			defer func() {
				if !stopped {
					mgr.Stop()
				}
			}()

			var remoteExecs atomic.Int32
			var remoteClaims sync.Map
			remoteWorkerID := uuid.New()
			var remoteWG sync.WaitGroup

			if acceptsRemote {
				// Simulate a concurrent remote worker claiming via ClaimRemoteJob.
				remoteWG.Add(1)
				go func() {
					defer remoteWG.Done()
					for {
						if ctx.Err() != nil {
							return
						}
						claimed, err := mgr.ClaimRemoteJob(ctx, remoteWorkerID)
						if err != nil {
							return
						}
						if claimed == nil {
							time.Sleep(2 * time.Millisecond)
							continue
						}
						if _, dup := remoteClaims.LoadOrStore(claimed.ID, true); dup {
							t.Errorf("duplicate remote claim for job %s", claimed.ID)
							return
						}
						remoteExecs.Add(1)
						runID := uuid.New().String()
						mgr.HandleRemoteCompletionForAttempt(ctx, claimed.ID, claimed.ActiveAttemptID, &engine.ProgressEvent{
							Type:               engine.EventRunCompleted,
							RunID:              runID,
							SuccessfulPolicies: 10,
							TotalTransactions:  25,
							ElapsedMs:          1,
							ManifestPath:       "output/runs/" + runID + ".json",
						})
					}
				}()
			}

			reqs := make([]*CreateJobRequest, variantCount)
			for i := range variantCount {
				reqs[i] = runSetReq("burst-owner", fmt.Sprintf("variant-%02d", i+1))
			}

			_, jobsOut, err := mgr.EnqueueRunSet(ctx, "burst-50", "burst-owner", reqs)
			if err != nil {
				t.Fatalf("EnqueueRunSet: %v", err)
			}
			if len(jobsOut) != variantCount {
				t.Fatalf("len(jobsOut) = %d, want %d", len(jobsOut), variantCount)
			}

			// Wait for all 50 jobs to reach StatusCompleted.
			deadline := time.Now().Add(20 * time.Second)
			for time.Now().Before(deadline) {
				completed := 0
				for _, j := range jobsOut {
					cur, _ := memStore.GetJob(ctx, j.ID)
					if cur != nil && cur.Status == StatusCompleted {
						completed++
					}
				}
				if completed == variantCount {
					break
				}
				time.Sleep(10 * time.Millisecond)
			}

			cancel()
			remoteWG.Wait()
			stopped = true
			mgr.Stop()

			localClaims := 0
			remoteWorkerClaims := 0
			for i, j := range jobsOut {
				got, err := memStore.GetJob(context.Background(), j.ID)
				if err != nil {
					t.Fatalf("GetJob[%d]: %v", i, err)
				}
				if got.Status != StatusCompleted {
					t.Fatalf("job[%d] (%s) status = %q, want completed", i, j.ID, got.Status)
				}
				if got.StartedAt == nil {
					t.Errorf("job[%d] started_at is nil", i)
				}
				if got.WorkerID == nil {
					localClaims++
				} else if *got.WorkerID == remoteWorkerID {
					remoteWorkerClaims++
				} else {
					t.Errorf("job[%d] unexpected worker_id = %v", i, got.WorkerID)
				}
			}

			entries, err := os.ReadDir(execDir)
			if err != nil {
				t.Fatalf("ReadDir(execDir): %v", err)
			}
			localExecCount := len(entries)
			totalExecCount := localExecCount + int(remoteExecs.Load())
			if totalExecCount != variantCount {
				t.Fatalf("total distinct executions = %d (local=%d, remote=%d), want %d (zero drops, zero duplicates)",
					totalExecCount, localExecCount, remoteExecs.Load(), variantCount)
			}
			if localClaims+remoteWorkerClaims != variantCount {
				t.Fatalf("claim attribution sum = %d, want %d", localClaims+remoteWorkerClaims, variantCount)
			}
			if !acceptsRemote && remoteWorkerClaims != 0 {
				t.Fatalf("local mode had %d remote claims, want 0", remoteWorkerClaims)
			}
		})
	}
}

func TestDBIntegration_StartupSweepAndClaimLocalNullWorkerID(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "srv2-db-claim-local-" + uuid.New().String()

	preBoot, err := store.CreateJob(ctx, runSetReq(owner, "preboot-q"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob preboot: %v", err)
	}
	t.Cleanup(func() {
		_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", preBoot.ID)
	})
	if err := store.UpdateJobStatus(ctx, preBoot.ID, StatusQueued); err != nil {
		t.Fatalf("UpdateJobStatus queued: %v", err)
	}

	swept, err := store.MarkStaleQueuedJobs(ctx)
	if err != nil {
		t.Fatalf("MarkStaleQueuedJobs: %v", err)
	}
	if swept < 1 {
		t.Fatalf("expected >= 1 swept queued job, got %d", swept)
	}
	gotPreBoot, err := store.GetJob(ctx, preBoot.ID)
	if err != nil {
		t.Fatalf("GetJob preboot: %v", err)
	}
	if gotPreBoot.Status != StatusFailed || gotPreBoot.ErrorMessage == nil || *gotPreBoot.ErrorMessage != "interrupted by server restart" {
		t.Fatalf("preboot job = (%s, %v), want (failed, 'interrupted by server restart')", gotPreBoot.Status, gotPreBoot.ErrorMessage)
	}

	fresh, err := store.CreateJob(ctx, runSetReq(owner, "fresh-q"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob fresh: %v", err)
	}
	t.Cleanup(func() {
		_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", fresh.ID)
	})
	if err := store.UpdateJobStatus(ctx, fresh.ID, StatusQueued); err != nil {
		t.Fatalf("UpdateJobStatus fresh queued: %v", err)
	}

	claimed, err := store.ClaimLocalJob(ctx)
	if err != nil {
		t.Fatalf("ClaimLocalJob: %v", err)
	}
	if claimed == nil || claimed.ID != fresh.ID {
		t.Fatalf("ClaimLocalJob got %v, want %s", claimed, fresh.ID)
	}
	if claimed.Status != StatusRunning {
		t.Errorf("claimed.Status = %q, want running", claimed.Status)
	}
	if claimed.WorkerID != nil {
		t.Errorf("claimed.WorkerID = %v, want nil (FK safe)", claimed.WorkerID)
	}
}
