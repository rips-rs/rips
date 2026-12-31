package jobs

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

func TestHandleRemoteProgress_SingleSSEAndPopulatesResultCacheAndRunErrors(t *testing.T) {
	ctx := context.Background()
	memStore := newMemJobStore()
	job, err := memStore.CreateJob(ctx, runSetReq("alice", "remote-progress"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	workerID := uuid.New()
	attID := uuid.New()
	memStore.mu.Lock()
	memStore.jobs[job.ID].Status = StatusRunning
	memStore.jobs[job.ID].WorkerID = &workerID
	memStore.jobs[job.ID].ActiveAttemptID = &attID
	memStore.mu.Unlock()

	broker := sse.NewBroker()
	sub := broker.Subscribe(job.ID.String())
	defer broker.Unsubscribe(job.ID.String(), sub)

	sink := &fakeErrorSink{}
	mgr := NewManager(nil, nil, 0, broker, true)
	mgr.store = memStore
	mgr.SetErrorWriter(ledger.NewErrorWriterFromSink(sink))

	runID := uuid.New().String()
	month := uint32(3)
	av := 125000.5
	pct := 14.2
	batch := []*engine.ProgressEvent{
		{
			Type:          engine.EventRunStarted,
			RunID:         runID,
			TotalBlocks:   2,
			TotalPolicies: 50,
		},
		{
			Type:              engine.EventBlockMonthResult,
			BlockID:           "blk-ul",
			Month:             &month,
			TotalAccountValue: &av,
		},
		{
			Type:             engine.EventDirectionChange,
			Kind:             "av_inflection",
			BlockID:          "blk-ul",
			Month:            &month,
			PercentageChange: &pct,
			Detail:           "account value inflection",
		},
		{
			Type:    engine.EventValidationError,
			RunID:   runID,
			Message: "non-fatal validation diagnostic",
		},
	}

	if err := mgr.HandleRemoteProgressForAttempt(ctx, job.ID, &attID, batch); err != nil {
		t.Fatalf("HandleRemoteProgressForAttempt: %v", err)
	}

	// Verify ResultCache received both block_month_result and direction_change.
	cached := mgr.ResultCache.GetBlock(job.ID.String(), "blk-ul")
	if len(cached) != 1 || cached[0].Month != 3 || cached[0].TotalAccountValue != av {
		t.Fatalf("ResultCache.GetBlock = %+v, want 1 entry at month 3 with AV %v", cached, av)
	}
	dcs := mgr.ResultCache.GetDirectionChanges(job.ID.String())
	if len(dcs) != 1 || dcs[0].Kind != "av_inflection" {
		t.Fatalf("ResultCache.GetDirectionChanges = %+v, want 1 av_inflection entry", dcs)
	}

	// Verify run_errors captured the in-projection validation_error with WorkerID.
	sink.mu.Lock()
	if len(sink.runRows) != 1 {
		t.Fatalf("run_errors count = %d, want 1", len(sink.runRows))
	}
	gotErr := sink.runRows[0]
	sink.mu.Unlock()
	if gotErr.Source != ledger.RunErrSrcEngineValidation || gotErr.Message != "non-fatal validation diagnostic" {
		t.Errorf("unexpected run_errors row: %+v", gotErr)
	}
	if gotErr.WorkerID != workerID.String() {
		t.Errorf("WorkerID = %q, want %q", gotErr.WorkerID, workerID.String())
	}

	// Verify SSE subscriber received each event exactly once (4 events, not 8).
	var sseNames []string
	for len(sub.Ch()) > 0 {
		ev := <-sub.Ch()
		sseNames = append(sseNames, ev.Name)
	}
	wantNames := []string{"run_started", "block_month_result", "direction_change", "validation_error"}
	if len(sseNames) != len(wantNames) {
		t.Fatalf("SSE event count = %d (%v), want %d (%v)", len(sseNames), sseNames, len(wantNames), wantNames)
	}
	for i := range wantNames {
		if sseNames[i] != wantNames[i] {
			t.Errorf("SSE[%d] = %q, want %q", i, sseNames[i], wantNames[i])
		}
	}

	// Now send terminal run_completed through HandleRemoteProgress with an active
	// reader goroutine (matching jobEvents) and verify terminal SSE events and cache eviction.
	termDone := make(chan []string, 1)
	go func() {
		var names []string
		for ev := range sub.Ch() {
			names = append(names, ev.Name)
		}
		termDone <- names
	}()
	if err := mgr.HandleRemoteProgressForAttempt(ctx, job.ID, &attID, []*engine.ProgressEvent{
		{
			Type:               engine.EventRunCompleted,
			RunID:              runID,
			SuccessfulPolicies: 50,
			TotalTransactions:  200,
			ElapsedMs:          42,
			ManifestPath:       "output/runs/" + runID + ".json",
		},
	}); err != nil {
		t.Fatalf("HandleRemoteProgressForAttempt terminal: %v", err)
	}

	termNames := <-termDone
	if len(termNames) == 0 || termNames[len(termNames)-1] != "completed" {
		t.Fatalf("terminal SSE events = %v, want terminal 'completed'", termNames)
	}
	if len(termNames) > 2 {
		t.Fatalf("expected at most [run_completed completed] without duplicates, got %v", termNames)
	}
	if mgr.ResultCache.GetJob(job.ID.String()) != nil {
		t.Errorf("expected ResultCache evicted after completion")
	}
}

func TestHandleRemoteProgress_IngestsPanicFileIntoRunErrorsAndJobError(t *testing.T) {
	ctx := context.Background()
	memStore := newMemJobStore()
	job, err := memStore.CreateJob(ctx, runSetReq("alice", "remote-panic"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	workerID := uuid.New()
	attID := uuid.New()
	memStore.mu.Lock()
	memStore.jobs[job.ID].Status = StatusRunning
	memStore.jobs[job.ID].WorkerID = &workerID
	memStore.jobs[job.ID].ActiveAttemptID = &attID
	memStore.mu.Unlock()

	tmpOut := t.TempDir()
	runsDir := filepath.Join(tmpOut, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}

	bt := "0: rips_engine::alm::step\n1: main"
	panicPayload := engine.PanicInfo{
		RunID:      job.ID.String(),
		OccurredAt: "2026-11-18T12:00:00.123Z",
		Message:    "index out of bounds: the len is 12 but the index is 12",
		Location:   "src/alm/waterfall.rs:88",
		Backtrace:  &bt,
	}
	rawPanic, _ := json.Marshal(panicPayload)
	panicPath := filepath.Join(runsDir, job.ID.String()+"_panic.json")
	if err := os.WriteFile(panicPath, rawPanic, 0o600); err != nil {
		t.Fatalf("write panic file: %v", err)
	}

	sink := &fakeErrorSink{}
	mgr := NewManager(nil, nil, 0, sse.NewBroker(), true)
	mgr.store = memStore
	mgr.SetOutputDir(tmpOut)
	mgr.SetErrorWriter(ledger.NewErrorWriterFromSink(sink))

	// Pre-progress crash (no run_started -> applyFailure executes immediately).
	if err := mgr.HandleRemoteProgressForAttempt(ctx, job.ID, &attID, []*engine.ProgressEvent{
		{
			Type:  engine.EventRunFailed,
			Error: "engine exited with code 2",
		},
	}); err != nil {
		t.Fatalf("HandleRemoteProgressForAttempt panic fail: %v", err)
	}

	// Panic file must be deleted after ingestion.
	if _, statErr := os.Stat(panicPath); !os.IsNotExist(statErr) {
		t.Errorf("expected panic file %s to be deleted after ingestion", panicPath)
	}

	gotJob, err := memStore.GetJob(ctx, job.ID)
	if err != nil {
		t.Fatalf("GetJob: %v", err)
	}
	if gotJob.Status != StatusFailed {
		t.Fatalf("job status = %q, want failed", gotJob.Status)
	}
	if gotJob.ErrorMessage == nil || !strings.Contains(*gotJob.ErrorMessage, "src/alm/waterfall.rs:88") || !strings.Contains(*gotJob.ErrorMessage, panicPayload.Message) {
		t.Fatalf("job ErrorMessage = %v, want panic location and message", gotJob.ErrorMessage)
	}

	sink.mu.Lock()
	defer sink.mu.Unlock()
	var foundPanic *ledger.RunErrorRow
	for i := range sink.runRows {
		if sink.runRows[i].Source == ledger.RunErrSrcEnginePanic {
			foundPanic = &sink.runRows[i]
			break
		}
	}
	if foundPanic == nil {
		t.Fatalf("expected engine_panic row in run_errors, got %+v", sink.runRows)
	}
	if foundPanic.Message != panicPayload.Message {
		t.Errorf("panic Message = %q, want %q", foundPanic.Message, panicPayload.Message)
	}
	if foundPanic.WorkerID != workerID.String() {
		t.Errorf("panic WorkerID = %q, want %q", foundPanic.WorkerID, workerID.String())
	}
	var details map[string]string
	if err := json.Unmarshal([]byte(foundPanic.Details), &details); err != nil {
		t.Fatalf("unmarshal panic Details %q: %v", foundPanic.Details, err)
	}
	if details["location"] != "src/alm/waterfall.rs:88" {
		t.Errorf("details.location = %q, want src/alm/waterfall.rs:88", details["location"])
	}
	if details["backtrace"] != bt {
		t.Errorf("details.backtrace = %q, want %q", details["backtrace"], bt)
	}
}

func TestLocalExecuteJob_Exit101PanicPreservesTelemetryAndRunID(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}
	ctx := context.Background()
	tmpOut := t.TempDir()
	startedRunID := uuid.New()

	scriptPath := filepath.Join(t.TempDir(), "fake-local-panic-101.sh")
	script := `#!/bin/sh
mkdir -p "$RIPS_PANIC_DIR"
printf '{"type":"run_started","run_id":"` + startedRunID.String() + `","total_blocks":1,"total_policies":10}\n'
printf '{"type":"block_progress","blocks_completed":1,"policies_completed":5}\n'
printf '{"run_id":"` + startedRunID.String() + `","occurred_at":"2026-05-11T12:00:00.000Z","message":"index out of bounds","location":"src/alm/mod.rs:42"}' > "$RIPS_PANIC_DIR/${RIPS_RUN_ID}_panic.json"
echo "thread main panicked at src/alm/mod.rs:42: index out of bounds" >&2
exit 101
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	memStore := newMemJobStore()
	job, err := memStore.CreateJob(ctx, runSetReq("alice", "local-panic-101"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	claimed, err := memStore.ClaimLocalJob(ctx)
	if err != nil || claimed == nil {
		t.Fatalf("ClaimLocalJob: err=%v job=%+v", err, claimed)
	}
	job = claimed

	runner := &engine.Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: tmpOut}
	sink := &fakeErrorSink{}
	mgr := NewManager(nil, runner, 0, sse.NewBroker(), true)
	mgr.store = memStore
	mgr.SetErrorWriter(ledger.NewErrorWriterFromSink(sink))

	mgr.executeJob(ctx, job)

	gotJob, err := memStore.GetJob(ctx, job.ID)
	if err != nil {
		t.Fatalf("GetJob: %v", err)
	}
	if gotJob.Status != StatusFailed {
		t.Fatalf("status = %q, want failed", gotJob.Status)
	}
	if gotJob.ErrorMessage == nil || strings.Contains(*gotJob.ErrorMessage, "unexpected exit code") || !strings.Contains(*gotJob.ErrorMessage, "index out of bounds") {
		t.Fatalf("ErrorMessage = %v, want panic message (not unexpected exit code)", gotJob.ErrorMessage)
	}

	sink.mu.Lock()
	defer sink.mu.Unlock()
	var foundFail, foundPanic *ledger.RunErrorRow
	for i := range sink.runRows {
		switch sink.runRows[i].Source {
		case ledger.RunErrSrcEngineRunFailed:
			foundFail = &sink.runRows[i]
		case ledger.RunErrSrcEnginePanic:
			foundPanic = &sink.runRows[i]
		}
	}
	if foundFail == nil {
		t.Fatalf("expected engine_run_failed row in run_errors, got %+v", sink.runRows)
	}
	if foundFail.RunID != startedRunID {
		t.Errorf("engine_run_failed RunID = %s, want %s", foundFail.RunID, startedRunID)
	}
	if foundPanic == nil {
		t.Fatalf("expected engine_panic row in run_errors, got %+v", sink.runRows)
	}
	if foundPanic.RunID != startedRunID || foundPanic.Message != "index out of bounds" {
		t.Errorf("unexpected engine_panic row: %+v", foundPanic)
	}
}

func TestLocalExecuteJob_PreProgressExit101PersistsEnginePanicAndSystemError(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}
	ctx := context.Background()
	tmpOut := t.TempDir()

	scriptPath := filepath.Join(t.TempDir(), "fake-local-preprogress-panic.sh")
	script := `#!/bin/sh
mkdir -p "$RIPS_PANIC_DIR"
printf '{"run_id":"","occurred_at":"2026-05-11T12:00:00.000Z","message":"startup panic","location":"src/main.rs:17"}' > "$RIPS_PANIC_DIR/${RIPS_RUN_ID}_panic.json"
echo "startup panic" >&2
exit 101
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	memStore := newMemJobStore()
	job, err := memStore.CreateJob(ctx, runSetReq("alice", "local-preprogress-panic"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	claimed, err := memStore.ClaimLocalJob(ctx)
	if err != nil || claimed == nil {
		t.Fatalf("ClaimLocalJob: err=%v job=%+v", err, claimed)
	}
	job = claimed

	runner := &engine.Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: tmpOut}
	sink := &fakeErrorSink{}
	mgr := NewManager(nil, runner, 0, sse.NewBroker(), true)
	mgr.store = memStore
	mgr.SetErrorWriter(ledger.NewErrorWriterFromSink(sink))

	mgr.executeJob(ctx, job)

	sink.mu.Lock()
	defer sink.mu.Unlock()
	if len(sink.sysRows) != 1 || sink.sysRows[0].Severity != ledger.SeverityCritical {
		t.Fatalf("expected 1 critical system_errors row, got %+v", sink.sysRows)
	}
	if len(sink.runRows) != 1 || sink.runRows[0].Source != ledger.RunErrSrcEnginePanic {
		t.Fatalf("expected engine_panic row even when showed==false, got %+v", sink.runRows)
	}
	if sink.runRows[0].RunID != job.ID {
		t.Errorf("engine_panic RunID = %s, want fallback job.ID %s", sink.runRows[0].RunID, job.ID)
	}
}

func TestLocalExecuteJob_ProgressWithoutRunIDFallsBackToJobID(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}
	ctx := context.Background()
	tmpOut := t.TempDir()

	scriptPath := filepath.Join(t.TempDir(), "fake-local-exit2-norunid.sh")
	script := `#!/bin/sh
printf '{"type":"run_started","run_id":"","total_blocks":1,"total_policies":5}\n'
printf '{"type":"block_progress","blocks_completed":1,"policies_completed":1}\n'
echo "boom during projection" >&2
exit 2
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	memStore := newMemJobStore()
	job, err := memStore.CreateJob(ctx, runSetReq("alice", "local-exit2-norunid"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	claimed, err := memStore.ClaimLocalJob(ctx)
	if err != nil || claimed == nil {
		t.Fatalf("ClaimLocalJob: err=%v job=%+v", err, claimed)
	}
	job = claimed

	runner := &engine.Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: tmpOut}
	sink := &fakeErrorSink{}
	mgr := NewManager(nil, runner, 0, sse.NewBroker(), true)
	mgr.store = memStore
	mgr.SetErrorWriter(ledger.NewErrorWriterFromSink(sink))

	mgr.executeJob(ctx, job)

	sink.mu.Lock()
	defer sink.mu.Unlock()
	if len(sink.runRows) != 1 {
		t.Fatalf("expected 1 run_errors row, got %+v", sink.runRows)
	}
	if sink.runRows[0].RunID != job.ID {
		t.Errorf("run_errors RunID = %s, want fallback job.ID %s (not uuid.Nil)", sink.runRows[0].RunID, job.ID)
	}
}

func TestBlockMonthResult_PreservesAllCashFlowFieldsAndRealizedGains(t *testing.T) {
	raw := `{
		"type": "block_month_result",
		"block_id": "BLK_UL",
		"month": 6,
		"credited_rate": 0.04,
		"earned_rate": 0.05,
		"total_account_value": 100000.0,
		"policy_count": 25,
		"premiums_received": 5000.0,
		"death_claims_paid": 300.0,
		"surrender_benefits_paid": 200.0,
		"maturity_benefits_paid": 150.0,
		"expenses_paid": 80.0,
		"policy_charges_deducted": 95.0,
		"acquisition_expense": 40.0,
		"maintenance_expense": 30.0,
		"net_cash_flow": 4175.0,
		"asset_market_value": 105000.0,
		"policy_loans": 500.0,
		"realized_gains": 12.25
	}`

	var ev engine.ProgressEvent
	if err := json.Unmarshal([]byte(raw), &ev); err != nil {
		t.Fatalf("unmarshal ProgressEvent: %v", err)
	}

	cache := NewResultCache()
	cache.Store("job-fields", &ev)
	rows := cache.GetBlock("job-fields", "BLK_UL")
	if len(rows) != 1 {
		t.Fatalf("GetBlock returned %d rows, want 1", len(rows))
	}
	got := rows[0]
	if got.MaturityBenefitsPaid != 150.0 {
		t.Errorf("MaturityBenefitsPaid = %v, want 150.0", got.MaturityBenefitsPaid)
	}
	if got.PolicyChargesDeducted != 95.0 {
		t.Errorf("PolicyChargesDeducted = %v, want 95.0", got.PolicyChargesDeducted)
	}
	if got.AcquisitionExpense != 40.0 {
		t.Errorf("AcquisitionExpense = %v, want 40.0", got.AcquisitionExpense)
	}
	if got.MaintenanceExpense != 30.0 {
		t.Errorf("MaintenanceExpense = %v, want 30.0", got.MaintenanceExpense)
	}
	if got.RealizedGains != 12.25 {
		t.Errorf("RealizedGains = %v, want 12.25", got.RealizedGains)
	}
}

func TestLocalExecuteJob_UsesSharedPrepareRunConfigForParallelDefaultAndU64Seeds(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}
	ctx := context.Background()
	tmpDir := t.TempDir()
	capturePath := filepath.Join(tmpDir, "captured-config.json")
	runID := uuid.New().String()

	scriptPath := filepath.Join(tmpDir, "fake-local-capture.sh")
	script := `#!/bin/sh
set -e
cfg=""
while [ $# -gt 0 ]; do
  case "$1" in
    --config) cfg="$2"; shift 2 ;;
    *) shift ;;
  esac
done
cp "$cfg" "` + capturePath + `"
printf '{"type":"run_started","run_id":"` + runID + `","total_blocks":1,"total_policies":1}\n'
printf '{"type":"run_completed","run_id":"` + runID + `","status":"completed","successful_policies":1}\n'
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	memStore := newMemJobStore()
	job, err := memStore.CreateJob(ctx, runSetReq("alice", "local-shared-config"), nil, nil)
	if err != nil {
		t.Fatalf("CreateJob: %v", err)
	}
	claimed, err := memStore.ClaimLocalJob(ctx)
	if err != nil || claimed == nil {
		t.Fatalf("ClaimLocalJob: err=%v job=%+v", err, claimed)
	}
	memStore.mu.Lock()
	memStore.jobs[job.ID].RunConfig = json.RawMessage(`{
		"projection_date": "2026-01-01",
		"job_type": "projection",
		"audit": {"sample_rate": 0.01, "sample_seed": 9007199254740993}
	}`)
	claimed.RunConfig = memStore.jobs[job.ID].RunConfig
	memStore.mu.Unlock()

	runner := &engine.Runner{EngineBinary: scriptPath, DataDir: tmpDir, OutputDir: tmpDir}
	mgr := NewManager(nil, runner, 0, sse.NewBroker(), true)
	mgr.store = memStore
	mgr.executeJob(ctx, claimed)

	got, err := memStore.GetJob(ctx, job.ID)
	if err != nil {
		t.Fatalf("GetJob: %v", err)
	}
	if got.Status != StatusCompleted {
		t.Fatalf("status = %q, want completed (err=%v)", got.Status, got.ErrorMessage)
	}
	raw, err := os.ReadFile(capturePath)
	if err != nil {
		t.Fatalf("read captured config: %v", err)
	}
	body := string(raw)
	if strings.Contains(body, `"job_type"`) {
		t.Errorf("job_type must be stripped:\n%s", body)
	}
	if !strings.Contains(body, `"parallel": true`) {
		t.Errorf("parallel must default to true:\n%s", body)
	}
	if !strings.Contains(body, "9007199254740993") {
		t.Errorf("uint64 seed > 2^53 must survive byte-for-byte:\n%s", body)
	}
}
