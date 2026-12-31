package jobs

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

// TestHelperFakeEngine is invoked as a subprocess in cancellation tests when
// RIPS_FAKE_ENGINE_MODE is set. The parent mode intentionally leaves SIGTERM
// unhandled so it dies by signal (exit -1), matching the Rust rips-engine.
func TestHelperFakeEngine(t *testing.T) {
	mode := os.Getenv("RIPS_FAKE_ENGINE_MODE")
	if mode == "" {
		return
	}

	switch mode {
	case "child":
		marker := os.Getenv("RIPS_FAKE_CHILD_MARKER")
		ready := os.Getenv("RIPS_FAKE_CHILD_READY")
		sigCh := make(chan os.Signal, 1)
		signal.Notify(sigCh, syscall.SIGTERM)
		if ready != "" {
			_ = os.WriteFile(ready, []byte("ready"), 0600)
		}
		<-sigCh
		if marker != "" {
			_ = os.WriteFile(marker, []byte("sigterm"), 0600)
		}
		os.Exit(0)

	case "parent":
		childReady := os.Getenv("RIPS_FAKE_CHILD_READY")
		exe, err := os.Executable()
		if err != nil {
			os.Exit(2)
		}
		child := exec.Command(exe, "-test.run=^TestHelperFakeEngine$")
		child.Env = append(os.Environ(), "RIPS_FAKE_ENGINE_MODE=child")
		if err := child.Start(); err != nil {
			os.Exit(2)
		}
		// Wait until child has installed its SIGTERM trap before reporting run_started.
		deadline := time.Now().Add(5 * time.Second)
		for time.Now().Before(deadline) {
			if _, statErr := os.Stat(childReady); statErr == nil {
				break
			}
			time.Sleep(10 * time.Millisecond)
		}

		// Emit run_started so Manager marks BlocksTotal/PoliciesTotal (>0 -> jobShowedProgress=true).
		ev := map[string]any{
			"type":           "run_started",
			"run_id":         uuid.New().String(),
			"total_blocks":   4,
			"total_policies": 100,
		}
		line, _ := json.Marshal(ev)
		_, _ = fmt.Fprintf(os.Stdout, "%s\n", line)

		// Block without catching SIGTERM so SIGTERM kills the process by signal (exit -1).
		// Use time.Sleep instead of empty select{} so Go's runtime deadlock detector does
		// not abort with exit code 2 when no background goroutine is scheduled.
		time.Sleep(time.Hour)
	}
}

func writeFakeEngineScript(t *testing.T, childReady, childMarker string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("Unix process-group SIGTERM test skipped on Windows")
	}
	exe, err := os.Executable()
	if err != nil {
		t.Fatalf("os.Executable: %v", err)
	}
	scriptPath := filepath.Join(t.TempDir(), "fake-rips-engine.sh")
	script := fmt.Sprintf("#!/bin/sh\nexport RIPS_FAKE_ENGINE_MODE=parent\nexport RIPS_FAKE_CHILD_READY=%q\nexport RIPS_FAKE_CHILD_MARKER=%q\nexec %q -test.run=^TestHelperFakeEngine$ -- \"$@\"\n",
		childReady, childMarker, exe,
	)
	if err := os.WriteFile(scriptPath, []byte(script), 0755); err != nil {
		t.Fatalf("write fake engine script: %v", err)
	}
	return scriptPath
}

type fakeErrorSink struct {
	mu      sync.Mutex
	runRows []ledger.RunErrorRow
	sysRows []ledger.SystemErrorRow
}

func (s *fakeErrorSink) InsertRunErrors(_ context.Context, rows []ledger.RunErrorRow) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.runRows = append(s.runRows, rows...)
	return nil
}

func (s *fakeErrorSink) InsertSystemErrors(_ context.Context, rows []ledger.SystemErrorRow) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.sysRows = append(s.sysRows, rows...)
	return nil
}

func (s *fakeErrorSink) counts() (runCount, sysCount int) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.runRows), len(s.sysRows)
}

// memJobStore is an in-memory managerStore faithful to the PostgreSQL
// cancelled_at IS NULL guards so Manager cancellation tests run under
// `go test -race ./...` even without TEST_DATABASE_URL.
type memJobStore struct {
	mu                sync.Mutex
	jobs              map[uuid.UUID]*Job
	order             []uuid.UUID
	runSets           map[uuid.UUID]*RunSet
	attempts          map[uuid.UUID][]JobControlAttempt
	nextAttempt       int64
	failCompletionErr error
	failAttemptErr    error
}

func cloneStrPtr(p *string) *string {
	if p == nil {
		return nil
	}
	v := *p
	return &v
}

func newMemJobStore() *memJobStore {
	return &memJobStore{
		jobs:     make(map[uuid.UUID]*Job),
		runSets:  make(map[uuid.UUID]*RunSet),
		attempts: make(map[uuid.UUID][]JobControlAttempt),
	}
}

func cloneJob(j *Job) *Job {
	cp := *j
	if j.RunConfig != nil {
		cp.RunConfig = append(json.RawMessage(nil), j.RunConfig...)
	}
	if j.PID != nil {
		v := *j.PID
		cp.PID = &v
	}
	if j.WorkerID != nil {
		v := *j.WorkerID
		cp.WorkerID = &v
	}
	if j.ActiveAttemptID != nil {
		v := *j.ActiveAttemptID
		cp.ActiveAttemptID = &v
	}
	if j.FinalizedAttemptID != nil {
		v := *j.FinalizedAttemptID
		cp.FinalizedAttemptID = &v
	}
	if j.StartedAt != nil {
		v := *j.StartedAt
		cp.StartedAt = &v
	}
	if j.BlocksTotal != nil {
		v := *j.BlocksTotal
		cp.BlocksTotal = &v
	}
	if j.PoliciesTotal != nil {
		v := *j.PoliciesTotal
		cp.PoliciesTotal = &v
	}
	if j.CancelledAt != nil {
		v := *j.CancelledAt
		cp.CancelledAt = &v
	}
	cp.ErrorMessage = cloneStrPtr(j.ErrorMessage)
	cp.ControlCatalogVersion = cloneStrPtr(j.ControlCatalogVersion)
	cp.ResultQuality = cloneStrPtr(j.ResultQuality)
	cp.PublicationStatus = cloneStrPtr(j.PublicationStatus)
	cp.AssuranceReason = cloneStrPtr(j.AssuranceReason)
	if j.HasControlReport != nil {
		v := *j.HasControlReport
		cp.HasControlReport = &v
	}
	cp.AggregationStatus = cloneStrPtr(j.AggregationStatus)
	cp.AggregationError = cloneStrPtr(j.AggregationError)
	return &cp
}

func (s *memJobStore) CreateJob(ctx context.Context, req *CreateJobRequest, parentID *uuid.UUID, runSetID *uuid.UUID) (*Job, error) {
	return s.CreateJobWithCatalog(ctx, req, parentID, runSetID, engine.CurrentControlCatalogVersion)
}

func (s *memJobStore) CreateJobWithCatalog(_ context.Context, req *CreateJobRequest, parentID *uuid.UUID, runSetID *uuid.UUID, catalogVersion string) (*Job, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	raw, err := json.Marshal(req)
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(catalogVersion) == "" {
		catalogVersion = engine.CurrentControlCatalogVersion
	}
	cv := catalogVersion
	id := uuid.New()
	j := &Job{
		ID:                    id,
		Status:                StatusQueued,
		RunName:               nilIfEmpty(req.RunName),
		Owner:                 req.Owner,
		ProjectionDate:        req.ProjectionDate,
		RunConfig:             raw,
		CreatedAt:             time.Now(),
		ParentJobID:           parentID,
		RunSetID:              runSetID,
		ControlCatalogVersion: &cv,
	}
	s.jobs[id] = j
	s.order = append(s.order, id)
	return cloneJob(j), nil
}

func (s *memJobStore) GetJob(_ context.Context, id uuid.UUID) (*Job, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	j, ok := s.jobs[id]
	if !ok {
		return nil, fmt.Errorf("not found: %s", id)
	}
	cp := cloneJob(j)
	hasRep := false
	for _, a := range s.attempts[id] {
		var rep engine.ControlEvaluationReport
		if len(a.ControlReport) > 2 && json.Unmarshal(a.ControlReport, &rep) == nil && rep.CatalogVersion != "" {
			hasRep = true
			break
		}
	}
	cp.HasControlReport = &hasRep
	return cp, nil
}

func (s *memJobStore) UpdateJobStatus(_ context.Context, id uuid.UUID, status Status) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	j, ok := s.jobs[id]
	if !ok {
		return nil
	}
	if status != StatusCancelled && j.CancelledAt != nil {
		return nil
	}
	j.Status = status
	if status == StatusCancelled && j.CancelledAt == nil {
		now := time.Now()
		j.CancelledAt = &now
	}
	return nil
}

func (s *memJobStore) markJobRunning(_ context.Context, id uuid.UUID) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	j, ok := s.jobs[id]
	if !ok || j.CancelledAt != nil {
		return false, nil
	}
	now := time.Now()
	j.Status = StatusRunning
	j.StartedAt = &now
	if j.ActiveAttemptID == nil {
		attID := uuid.New()
		j.ActiveAttemptID = &attID
	}
	j.FinalizedAttemptID = nil
	return true, nil
}

func (s *memJobStore) ClaimLocalJob(_ context.Context) (*Job, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, id := range s.order {
		j := s.jobs[id]
		if j != nil && j.Status == StatusQueued && j.CancelledAt == nil {
			now := time.Now()
			attID := uuid.New()
			j.Status = StatusRunning
			j.WorkerID = nil
			j.StartedAt = &now
			j.ActiveAttemptID = &attID
			j.FinalizedAttemptID = nil
			return cloneJob(j), nil
		}
	}
	return nil, nil
}

func (s *memJobStore) ClaimJob(_ context.Context, workerID uuid.UUID) (*Job, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, id := range s.order {
		j := s.jobs[id]
		if j != nil && j.Status == StatusQueued && j.CancelledAt == nil {
			now := time.Now()
			wID := workerID
			attID := uuid.New()
			j.Status = StatusRunning
			j.WorkerID = &wID
			j.StartedAt = &now
			j.ActiveAttemptID = &attID
			j.FinalizedAttemptID = nil
			return cloneJob(j), nil
		}
	}
	return nil, nil
}

func (s *memJobStore) MarkStaleRunningJobs(_ context.Context) (int64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var n int64
	now := time.Now()
	msg := "Server restarted while job was running"
	for _, j := range s.jobs {
		if j.Status == StatusRunning && j.CancelledAt == nil {
			j.Status = StatusFailed
			j.CompletedAt = &now
			j.ActiveAttemptID = nil
			msgCopy := msg
			j.ErrorMessage = &msgCopy
			n++
		}
	}
	return n, nil
}

func (s *memJobStore) MarkStaleQueuedJobs(_ context.Context) (int64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var n int64
	now := time.Now()
	msg := "interrupted by server restart"
	for _, j := range s.jobs {
		if (j.Status == StatusQueued || j.Status == StatusPending) && j.CancelledAt == nil {
			j.Status = StatusFailed
			j.CompletedAt = &now
			j.ActiveAttemptID = nil
			msgCopy := msg
			j.ErrorMessage = &msgCopy
			n++
		}
	}
	return n, nil
}

func (s *memJobStore) UpdateJobProgress(_ context.Context, id uuid.UUID, phase string, blocksCompleted, policiesCompleted int) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	j, ok := s.jobs[id]
	if !ok || j.Status != StatusRunning || j.CancelledAt != nil {
		return nil
	}
	j.CurrentPhase = &phase
	j.BlocksCompleted = blocksCompleted
	j.PoliciesCompleted = policiesCompleted
	return nil
}

func (s *memJobStore) SetJobPID(_ context.Context, id uuid.UUID, pid int) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if j, ok := s.jobs[id]; ok {
		j.PID = &pid
	}
	return nil
}

func (s *memJobStore) SetJobTotals(_ context.Context, id uuid.UUID, blocksTotal, policiesTotal int) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if j, ok := s.jobs[id]; ok && j.Status == StatusRunning && j.CancelledAt == nil {
		j.BlocksTotal = &blocksTotal
		j.PoliciesTotal = &policiesTotal
	}
	return nil
}

func (s *memJobStore) CancelJob(_ context.Context, id uuid.UUID) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	j, ok := s.jobs[id]
	if !ok {
		return false, nil
	}
	if j.Status != StatusPending && j.Status != StatusQueued && j.Status != StatusRunning {
		return false, nil
	}
	now := time.Now()
	j.Status = StatusCancelled
	if j.CancelledAt == nil {
		j.CancelledAt = &now
	}
	j.CompletedAt = &now
	j.ActiveAttemptID = nil
	j.CurrentPhase = nil
	return true, nil
}

func (s *memJobStore) IsJobCancelled(_ context.Context, id uuid.UUID) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	j, ok := s.jobs[id]
	if !ok {
		return false, fmt.Errorf("not found")
	}
	return j.CancelledAt != nil, nil
}

func (s *memJobStore) NotifyJobQueued(_ context.Context, _ uuid.UUID) error { return nil }

func (s *memJobStore) UpdateAggregationStatus(_ context.Context, id uuid.UUID, status, errMsg string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if j, ok := s.jobs[id]; ok {
		st := status
		j.AggregationStatus = &st
		j.AggregationError = nilIfEmpty(errMsg)
		now := time.Now()
		j.AggregationCompletedAt = &now
	}
	return nil
}

func (s *memJobStore) CreateRunSetTx(ctx context.Context, name, owner string, reqs []*CreateJobRequest) (*RunSet, []*Job, error) {
	return s.CreateRunSetTxWithCatalog(ctx, name, owner, reqs, engine.CurrentControlCatalogVersion)
}

func (s *memJobStore) CreateRunSetTxWithCatalog(_ context.Context, name, owner string, reqs []*CreateJobRequest, catalogVersion string) (*RunSet, []*Job, error) {
	// Hold s.mu across the entire batch so memJobStore matches PostgreSQL
	// Store.CreateRunSetTx's single-transaction atomicity: concurrent workers
	// polling ClaimLocalJob / ClaimJob must never observe a partially inserted
	// batch or have an already-claimed StatusRunning job reset to StatusQueued.
	s.mu.Lock()
	defer s.mu.Unlock()
	if strings.TrimSpace(catalogVersion) == "" {
		catalogVersion = engine.CurrentControlCatalogVersion
	}

	now := time.Now()
	rs := &RunSet{ID: uuid.New(), Name: name, Owner: owner, CreatedAt: now}
	s.runSets[rs.ID] = rs

	out := make([]*Job, 0, len(reqs))
	for _, req := range reqs {
		raw, err := json.Marshal(req)
		if err != nil {
			return nil, nil, err
		}
		id := uuid.New()
		cv := catalogVersion
		j := &Job{
			ID:                    id,
			Status:                StatusQueued,
			RunName:               nilIfEmpty(req.RunName),
			Owner:                 req.Owner,
			ProjectionDate:        req.ProjectionDate,
			RunConfig:             raw,
			CreatedAt:             now,
			RunSetID:              &rs.ID,
			ControlCatalogVersion: &cv,
		}
		s.jobs[id] = j
		s.order = append(s.order, id)
		out = append(out, cloneJob(j))
	}
	return rs, out, nil
}

func (s *memJobStore) GetRunSet(_ context.Context, id uuid.UUID) (*RunSet, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rs, ok := s.runSets[id]
	if !ok {
		return nil, fmt.Errorf("not found")
	}
	cp := *rs
	return &cp, nil
}

func (s *memJobStore) CancelRunSetJobsWithIDs(_ context.Context, runSetID uuid.UUID) ([]uuid.UUID, int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var ids []uuid.UUID
	skipped := 0
	now := time.Now()
	for _, j := range s.jobs {
		if j.RunSetID == nil || *j.RunSetID != runSetID {
			continue
		}
		if j.Status != StatusPending && j.Status != StatusQueued && j.Status != StatusRunning {
			skipped++
			continue
		}
		j.Status = StatusCancelled
		if j.CancelledAt == nil {
			j.CancelledAt = &now
		}
		j.CompletedAt = &now
		j.ActiveAttemptID = nil
		j.CurrentPhase = nil
		ids = append(ids, j.ID)
	}
	return ids, skipped, nil
}

func (s *memJobStore) RecordControlAttempt(_ context.Context, att *JobControlAttempt) error {
	if att == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.failAttemptErr != nil {
		return s.failAttemptErr
	}
	s.nextAttempt++
	cp := *att
	cp.AttemptID = s.nextAttempt
	cp.RecordedAt = time.Now().UTC()
	cp.AssuranceReason = cloneStrPtr(att.AssuranceReason)
	if !engine.IsValidResultQuality(cp.ResultQuality) || !engine.IsValidPublicationStatus(cp.PublicationStatus) {
		msg := fmt.Sprintf("missing or unrecognized attempt assurance status (quality=%q, publication=%q)", cp.ResultQuality, cp.PublicationStatus)
		if cp.AssuranceReason == nil || strings.TrimSpace(*cp.AssuranceReason) == "" {
			cp.AssuranceReason = &msg
		}
		cp.ResultQuality, cp.PublicationStatus = engine.ResultQualityIncomplete, engine.PublicationBlocked
	}
	if att.ControlReport != nil {
		cp.ControlReport = append(json.RawMessage(nil), att.ControlReport...)
	}
	if att.DiagnosticRollup != nil {
		cp.DiagnosticRollup = append(json.RawMessage(nil), att.DiagnosticRollup...)
	}
	s.attempts[att.JobID] = append(s.attempts[att.JobID], cp)
	return nil
}

func (s *memJobStore) ListControlAttempts(_ context.Context, jobID uuid.UUID) ([]JobControlAttempt, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	src := s.attempts[jobID]
	out := make([]JobControlAttempt, len(src))
	copy(out, src)
	return out, nil
}

func (s *memJobStore) FinalizeJob(_ context.Context, req FinalizeJobRequest) (FinalizeOutcome, *Job, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.failCompletionErr != nil {
		return FinalizeStaleAttempt, nil, s.failCompletionErr
	}
	j, ok := s.jobs[req.JobID]
	if !ok {
		return FinalizeStaleAttempt, nil, fmt.Errorf("not found: %s", req.JobID)
	}
	if j.Status == StatusCancelled || j.CancelledAt != nil {
		return FinalizeIgnoredCancelled, cloneJob(j), nil
	}
	if j.Status == StatusCompleted || j.Status == StatusFailed {
		if isDuplicateFinalize(j, req) {
			return FinalizeDuplicate, cloneJob(j), nil
		}
		return FinalizeStaleAttempt, cloneJob(j), nil
	}
	if j.Status != StatusRunning || j.ActiveAttemptID == nil || req.AttemptID == nil || *req.AttemptID == uuid.Nil || *j.ActiveAttemptID != *req.AttemptID {
		return FinalizeStaleAttempt, cloneJob(j), nil
	}
	if req.ControlAttempt != nil && s.failAttemptErr != nil {
		// Simulate atomic transaction rollback: leave job untouched on attempt insert error.
		return FinalizeStaleAttempt, nil, s.failAttemptErr
	}

	finalizedAttempt := *req.AttemptID
	j.FinalizedAttemptID = &finalizedAttempt
	j.ActiveAttemptID = nil

	now := time.Now()
	j.CompletedAt = &now
	rq, ps, reason := req.ResultQuality, req.PublicationStatus, req.AssuranceReason
	if req.TargetStatus == StatusCompleted {
		if !engine.IsValidResultQuality(rq) || !engine.IsValidPublicationStatus(ps) {
			if reason == "" {
				reason = fmt.Sprintf("missing or unrecognized assurance status (quality=%q, publication=%q)", rq, ps)
			}
			rq, ps = defaultCompletionQuality(req.Failed)
		}
		j.Status = StatusCompleted
		j.SuccessfulPolicies, j.FailedPolicies = &req.Successful, &req.Failed
		j.TotalTransactions, j.ElapsedMs, j.ManifestPath = &req.Transactions, &req.ElapsedMs, nilIfEmpty(req.ManifestPath)
		j.ResultQuality, j.PublicationStatus = nilIfEmpty(rq), nilIfEmpty(ps)
		j.AssuranceReason = nilIfEmpty(reason)
		j.ErrorMessage, j.CurrentPhase = nil, nil
	} else {
		if !engine.IsValidResultQuality(rq) {
			rq = engine.ResultQualityFailed
		}
		if !engine.IsValidPublicationStatus(ps) {
			ps = engine.PublicationBlocked
		}
		errMsg := req.ErrorMessage
		j.Status = StatusFailed
		j.ErrorMessage, j.ElapsedMs = &errMsg, &req.ElapsedMs
		j.ResultQuality, j.PublicationStatus = nilIfEmpty(rq), nilIfEmpty(ps)
		j.AssuranceReason = nilIfEmpty(reason)
	}
	if parsed, err := uuid.Parse(strings.TrimSpace(req.RunID)); err == nil && parsed != uuid.Nil {
		j.RunID = &parsed
	}

	if req.ControlAttempt != nil {
		s.nextAttempt++
		cp := *req.ControlAttempt
		cp.AttemptID = s.nextAttempt
		cp.RecordedAt = now.UTC()
		cp.AssuranceReason = cloneStrPtr(req.ControlAttempt.AssuranceReason)
		if !engine.IsValidResultQuality(cp.ResultQuality) || !engine.IsValidPublicationStatus(cp.PublicationStatus) {
			msg := fmt.Sprintf("missing or unrecognized attempt assurance status (quality=%q, publication=%q)", cp.ResultQuality, cp.PublicationStatus)
			if cp.AssuranceReason == nil || strings.TrimSpace(*cp.AssuranceReason) == "" {
				cp.AssuranceReason = &msg
			}
			cp.ResultQuality, cp.PublicationStatus = engine.ResultQualityIncomplete, engine.PublicationBlocked
		}
		if req.ControlAttempt.ControlReport != nil {
			cp.ControlReport = append(json.RawMessage(nil), req.ControlAttempt.ControlReport...)
		}
		if req.ControlAttempt.DiagnosticRollup != nil {
			cp.DiagnosticRollup = append(json.RawMessage(nil), req.ControlAttempt.DiagnosticRollup...)
		}
		s.attempts[req.ControlAttempt.JobID] = append(s.attempts[req.ControlAttempt.JobID], cp)
	}

	return FinalizeApplied, cloneJob(j), nil
}

func TestManagerCancelLocalJob_ProcessGroupSIGTERMCancelledZeroRunErrors(t *testing.T) {
	tmp := t.TempDir()
	childReady := filepath.Join(tmp, "child.ready")
	childMarker := filepath.Join(tmp, "child.sigterm")
	fakeBin := writeFakeEngineScript(t, childReady, childMarker)

	memStore := newMemJobStore()
	runner := &engine.Runner{
		EngineBinary: fakeBin,
		DataDir:      tmp,
		OutputDir:    tmp,
	}
	broker := sse.NewBroker()
	errSink := &fakeErrorSink{}

	mgr := NewManager(nil, runner, 1, broker, false)
	mgr.store = memStore
	mgr.SetErrorWriter(ledger.NewErrorWriterFromSink(errSink))

	ctx, cancelPool := context.WithCancel(context.Background())
	defer cancelPool()
	mgr.Start(ctx)
	stopped := false
	defer func() {
		if !stopped {
			mgr.Stop()
		}
	}()

	job, err := mgr.Enqueue(ctx, runSetReq("alice", "local-cancel"))
	if err != nil {
		t.Fatalf("Enqueue: %v", err)
	}
	sub := broker.Subscribe(job.ID.String())
	defer broker.Unsubscribe(job.ID.String(), sub)

	// Wait until onStart recorded PID and run_started populated BlocksTotal.
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		cur, _ := memStore.GetJob(ctx, job.ID)
		if cur != nil && cur.PID != nil && *cur.PID > 0 && cur.BlocksTotal != nil && *cur.BlocksTotal == 4 {
			break
		}
		time.Sleep(15 * time.Millisecond)
	}
	curBefore, _ := memStore.GetJob(ctx, job.ID)
	if curBefore.PID == nil || *curBefore.PID <= 0 {
		t.Fatalf("expected PID recorded via onStart, got %v", curBefore.PID)
	}

	if err := mgr.Cancel(ctx, job.ID); err != nil {
		t.Fatalf("Manager.Cancel: %v", err)
	}

	// Drain worker pool to ensure executeJob completed post-exit handling.
	stopped = true
	mgr.Stop()

	// Verify child process in the engine's process group received SIGTERM.
	markerDeadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(markerDeadline) {
		if _, err := os.Stat(childMarker); err == nil {
			break
		}
		time.Sleep(15 * time.Millisecond)
	}
	if _, err := os.Stat(childMarker); err != nil {
		t.Fatalf("expected child process in process group to receive SIGTERM (%v)", err)
	}

	got, err := memStore.GetJob(ctx, job.ID)
	if err != nil {
		t.Fatalf("GetJob: %v", err)
	}
	if got.Status != StatusCancelled {
		t.Fatalf("job status = %q, want %q", got.Status, StatusCancelled)
	}
	if got.CancelledAt == nil {
		t.Fatal("expected cancelled_at to be set")
	}
	if got.ErrorMessage != nil {
		t.Fatalf("expected nil error_message on cancelled job, got %q", *got.ErrorMessage)
	}

	runErrs, sysErrs := errSink.counts()
	if runErrs != 0 || sysErrs != 0 {
		t.Fatalf("expected 0 run_errors and 0 system_errors on cancelled job, got run=%d sys=%d", runErrs, sysErrs)
	}
}

func TestManagerCancelRunSet_CancelsRunningAndQueuedJobs(t *testing.T) {
	tmp := t.TempDir()
	childReady := filepath.Join(tmp, "rs-child.ready")
	childMarker := filepath.Join(tmp, "rs-child.sigterm")
	fakeBin := writeFakeEngineScript(t, childReady, childMarker)

	memStore := newMemJobStore()
	runner := &engine.Runner{
		EngineBinary: fakeBin,
		DataDir:      tmp,
		OutputDir:    tmp,
	}
	broker := sse.NewBroker()
	errSink := &fakeErrorSink{}

	// Concurrency 1 ensures job 0 is running while job 1 stays queued.
	mgr := NewManager(nil, runner, 1, broker, false)
	mgr.store = memStore
	mgr.SetErrorWriter(ledger.NewErrorWriterFromSink(errSink))

	ctx, cancelPool := context.WithCancel(context.Background())
	defer cancelPool()
	mgr.Start(ctx)
	stopped := false
	defer func() {
		if !stopped {
			mgr.Stop()
		}
	}()

	rs, jobsOut, err := mgr.EnqueueRunSet(ctx, "sweep", "alice", []*CreateJobRequest{
		runSetReq("alice", "v1"),
		runSetReq("alice", "v2"),
	})
	if err != nil {
		t.Fatalf("EnqueueRunSet: %v", err)
	}

	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		cur, _ := memStore.GetJob(ctx, jobsOut[0].ID)
		if cur != nil && cur.PID != nil && *cur.PID > 0 && cur.BlocksTotal != nil {
			break
		}
		time.Sleep(15 * time.Millisecond)
	}

	cancelled, skipped, err := mgr.CancelRunSet(ctx, rs.ID, "alice")
	if err != nil {
		t.Fatalf("CancelRunSet: %v", err)
	}
	if cancelled != 2 || skipped != 0 {
		t.Fatalf("CancelRunSet = (cancelled=%d, skipped=%d), want (2, 0)", cancelled, skipped)
	}

	stopped = true
	mgr.Stop()

	for i, j := range jobsOut {
		got, _ := memStore.GetJob(ctx, j.ID)
		if got.Status != StatusCancelled {
			t.Errorf("job[%d] status = %q, want cancelled", i, got.Status)
		}
		if got.CancelledAt == nil {
			t.Errorf("job[%d] cancelled_at should be set", i)
		}
	}
	if jobsOut1, _ := memStore.GetJob(ctx, jobsOut[1].ID); jobsOut1.PID != nil {
		t.Errorf("queued job should never have spawned engine after CancelRunSet, got pid=%d", *jobsOut1.PID)
	}
	runErrs, sysErrs := errSink.counts()
	if runErrs != 0 || sysErrs != 0 {
		t.Fatalf("expected 0 errors on cancelled run-set, got run=%d sys=%d", runErrs, sysErrs)
	}
}

func TestManagerRemoteCancel_GatesCompletionFailureAndRunErrors(t *testing.T) {
	ctx := context.Background()
	memStore := newMemJobStore()
	broker := sse.NewBroker()
	errSink := &fakeErrorSink{}

	mgr := NewManager(nil, nil, 0, broker, true)
	mgr.store = memStore
	mgr.SetErrorWriter(ledger.NewErrorWriterFromSink(errSink))

	job, err := mgr.Enqueue(ctx, runSetReq("bob", "remote-cancel"))
	if err != nil {
		t.Fatalf("Enqueue: %v", err)
	}
	_, _ = memStore.markJobRunning(ctx, job.ID)
	running, _ := memStore.GetJob(ctx, job.ID)
	attID := running.ActiveAttemptID
	_ = memStore.SetJobTotals(ctx, job.ID, 3, 50)

	if err := mgr.Cancel(ctx, job.ID); err != nil {
		t.Fatalf("Cancel: %v", err)
	}

	// Late worker-synthesized failure and completion events must be ignored.
	_ = mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, attID, &engine.ProgressEvent{
		Type:  engine.EventRunFailed,
		Error: "engine exited (code -1): signal: terminated",
	})
	_, _ = mgr.finalizeFailure(ctx, job.ID, nil, attID, &engine.ProgressEvent{
		Type:  engine.EventRunFailed,
		Error: "engine exited (code -1)",
	}, ledger.RunErrSrcWorkerDispatch, nil, false)
	_ = mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, attID, &engine.ProgressEvent{
		Type:               engine.EventRunCompleted,
		RunID:              uuid.New().String(),
		SuccessfulPolicies: 50,
	})
	_, _ = mgr.finalizeCompletion(ctx, job.ID, nil, attID, "", &engine.ProgressEvent{
		Type:               engine.EventRunCompleted,
		RunID:              uuid.New().String(),
		SuccessfulPolicies: 50,
	})

	got, _ := memStore.GetJob(ctx, job.ID)
	if got.Status != StatusCancelled {
		t.Fatalf("status = %q, want cancelled", got.Status)
	}
	runErrs, sysErrs := errSink.counts()
	if runErrs != 0 || sysErrs != 0 {
		t.Fatalf("expected 0 run_errors/system_errors after remote cancel, got run=%d sys=%d", runErrs, sysErrs)
	}
}

func TestCancelJobAndGatedTransitions_DBIntegration(t *testing.T) {
	store, ctx := testDBStore(t)
	owner := "cancel-gated-db-test"

	for _, initial := range []Status{StatusPending, StatusQueued, StatusRunning} {
		job, err := store.CreateJob(ctx, runSetReq(owner, "cancel-"+string(initial)), nil, nil)
		if err != nil {
			t.Fatalf("CreateJob(%s): %v", initial, err)
		}
		jobID := job.ID
		t.Cleanup(func() {
			_, _ = store.pool.Exec(ctx, "DELETE FROM jobs WHERE id = $1", jobID)
		})

		if initial != job.Status {
			if err := store.UpdateJobStatus(ctx, jobID, initial); err != nil {
				t.Fatalf("UpdateJobStatus(%s): %v", initial, err)
			}
		}

		updated, err := store.CancelJob(ctx, jobID)
		if err != nil {
			t.Fatalf("CancelJob(%s): %v", initial, err)
		}
		if !updated {
			t.Fatalf("CancelJob(%s): expected updated=true", initial)
		}

		// Subsequent terminal transitions must be gated by cancelled_at IS NULL.
		fakeAtt := uuid.New()
		_, _, _ = store.FinalizeJob(ctx, FinalizeJobRequest{
			JobID:             jobID,
			AttemptID:         &fakeAtt,
			TargetStatus:      StatusFailed,
			ErrorMessage:      "late failure",
			ElapsedMs:         100,
			ResultQuality:     engine.ResultQualityFailed,
			PublicationStatus: engine.PublicationBlocked,
		})
		_, _, _ = store.FinalizeJob(ctx, FinalizeJobRequest{
			JobID:             jobID,
			AttemptID:         &fakeAtt,
			TargetStatus:      StatusCompleted,
			RunID:             uuid.New().String(),
			Successful:        10,
			Transactions:      20,
			ElapsedMs:         100,
			ManifestPath:      "m.json",
			ResultQuality:     engine.ResultQualityIncomplete,
			PublicationStatus: engine.PublicationBlocked,
		})
		_ = store.UpdateJobStatus(ctx, jobID, StatusFailed)

		got, err := store.GetJob(ctx, jobID)
		if err != nil {
			t.Fatalf("GetJob(%s): %v", initial, err)
		}
		if got.Status != StatusCancelled {
			t.Errorf("initial=%s: status = %q, want cancelled", initial, got.Status)
		}
		if got.CancelledAt == nil {
			t.Errorf("initial=%s: cancelled_at should be set", initial)
		}
		if got.ErrorMessage != nil {
			t.Errorf("initial=%s: error_message = %q, want nil", initial, *got.ErrorMessage)
		}
	}
}
