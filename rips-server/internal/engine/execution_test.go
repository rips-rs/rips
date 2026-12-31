package engine

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func TestPrepareRunConfig_PreservesU64SeedsExplicitZerosStripsKeysAndDefaultsParallel(t *testing.T) {
	raw := json.RawMessage(`{
		"projection_date": "2026-01-01",
		"job_type": "scenario",
		"scenario_dir": "scenarios/airg",
		"max_scenarios": 50,
		"premium_factor": 0.0,
		"credit_spread_grading_months": 0,
		"direction_change_detection": {},
		"audit": {"sample_rate": 0.01, "sample_seed": 9007199254740993},
		"inner_loop": {"frequency": "annual", "stochastic": {"seed": 18446744073709551615}}
	}`)

	prep, err := PrepareRunConfig(raw)
	if err != nil {
		t.Fatalf("PrepareRunConfig: %v", err)
	}
	if prep.JobType != "scenario" {
		t.Errorf("JobType = %q, want scenario", prep.JobType)
	}
	if prep.ScenarioDir != "scenarios/airg" {
		t.Errorf("ScenarioDir = %q, want scenarios/airg", prep.ScenarioDir)
	}
	if prep.MaxScenarios == nil || *prep.MaxScenarios != 50 {
		t.Errorf("MaxScenarios = %v, want 50", prep.MaxScenarios)
	}

	body := string(prep.EngineJSON)
	for _, stripped := range []string{`"job_type"`, `"scenario_dir"`, `"max_scenarios"`} {
		if strings.Contains(body, stripped) {
			t.Errorf("orchestration key %s was not stripped:\n%s", stripped, body)
		}
	}
	for _, want := range []string{
		`"parallel": true`,
		"9007199254740993",
		"18446744073709551615",
		`"premium_factor": 0.0`,
		`"credit_spread_grading_months": 0`,
		`"direction_change_detection": {}`,
	} {
		if !strings.Contains(body, want) {
			t.Errorf("prepared config missing %q:\n%s", want, body)
		}
	}

	// Explicit parallel: false must NOT be overwritten by the default.
	explicitFalse, err := PrepareRunConfig(json.RawMessage(`{"projection_date":"2026-01-01","parallel":false}`))
	if err != nil {
		t.Fatalf("PrepareRunConfig(parallel=false): %v", err)
	}
	if !strings.Contains(string(explicitFalse.EngineJSON), `"parallel": false`) {
		t.Errorf("explicit parallel: false was overwritten:\n%s", string(explicitFalse.EngineJSON))
	}
}

type recordingSink struct {
	startedPID    int
	events        []ProgressEvent
	beforeErr     error
	completed     *ExecutionOutcome
	cancelled     *ExecutionOutcome
	failed        *ExecutionOutcome
	beforeCalled  bool
	callbackOrder []string
}

func (s *recordingSink) OnStart(_ context.Context, pid int) {
	s.startedPID = pid
	s.callbackOrder = append(s.callbackOrder, "start")
}

func (s *recordingSink) OnEvent(_ context.Context, ev *ProgressEvent) {
	if ev != nil {
		s.events = append(s.events, *ev)
	}
}

func (s *recordingSink) BeforeFinalize(_ context.Context, _ *ExecutionOutcome) error {
	s.beforeCalled = true
	s.callbackOrder = append(s.callbackOrder, "before_finalize")
	return s.beforeErr
}

func (s *recordingSink) OnComplete(_ context.Context, out *ExecutionOutcome) {
	cp := *out
	s.completed = &cp
	s.callbackOrder = append(s.callbackOrder, "complete")
}

func (s *recordingSink) OnCancel(_ context.Context, out *ExecutionOutcome) {
	cp := *out
	s.cancelled = &cp
	s.callbackOrder = append(s.callbackOrder, "cancel")
}

func (s *recordingSink) OnFail(_ context.Context, out *ExecutionOutcome) {
	cp := *out
	s.failed = &cp
	s.callbackOrder = append(s.callbackOrder, "fail")
}

func TestJobExecution_LifecycleCompletionArtifactFailureAndValidation(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}

	t.Run("success_writes_parallel_true_and_cleans_config", func(t *testing.T) {
		capturePath := filepath.Join(t.TempDir(), "captured.json")
		scriptPath := filepath.Join(t.TempDir(), "ok.sh")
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
printf '{"type":"run_started","run_id":"run-1","total_blocks":1,"total_policies":2}\n'
printf '{"type":"run_completed","run_id":"run-1","status":"completed","successful_policies":2}\n'
`
		if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
			t.Fatalf("write script: %v", err)
		}

		sink := &recordingSink{}
		je := &JobExecution{
			JobID:     "job-exec-ok",
			RawConfig: json.RawMessage(`{"projection_date":"2026-01-01","audit":{"sample_seed":9007199254740993}}`),
			Runner:    &Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: t.TempDir()},
		}
		je.Execute(context.Background(), context.Background(), sink)

		if sink.completed == nil || sink.failed != nil || sink.cancelled != nil {
			t.Fatalf("expected OutcomeCompleted, got completed=%v failed=%v cancelled=%v", sink.completed, sink.failed, sink.cancelled)
		}
		if sink.startedPID == 0 {
			t.Errorf("expected OnStart to receive non-zero PID")
		}
		if !sink.beforeCalled {
			t.Errorf("expected BeforeFinalize to be called")
		}
		captured, err := os.ReadFile(capturePath)
		if err != nil {
			t.Fatalf("read captured config: %v", err)
		}
		if !strings.Contains(string(captured), `"parallel": true`) || !strings.Contains(string(captured), "9007199254740993") {
			t.Errorf("captured engine config missing parallel:true or u64 seed:\n%s", string(captured))
		}
		tempCfg := filepath.Join(os.TempDir(), "rips-run-job-exec-ok.json")
		if _, err := os.Stat(tempCfg); !os.IsNotExist(err) {
			t.Errorf("expected temp config %s removed on success", tempCfg)
		}
	})

	t.Run("before_finalize_error_converts_completion_to_failure", func(t *testing.T) {
		scriptPath := filepath.Join(t.TempDir(), "ok2.sh")
		script := `#!/bin/sh
printf '{"type":"run_completed","run_id":"run-2","status":"completed"}\n'
`
		if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
			t.Fatalf("write script: %v", err)
		}

		sink := &recordingSink{beforeErr: errors.New("disk full")}
		je := &JobExecution{
			JobID:             "job-exec-upload-fail",
			RawConfig:         json.RawMessage(`{"projection_date":"2026-01-01"}`),
			Runner:            &Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: t.TempDir()},
			KeepConfigOnError: true,
		}
		defer os.Remove(filepath.Join(os.TempDir(), "rips-run-job-exec-upload-fail.json"))
		je.Execute(context.Background(), context.Background(), sink)

		if sink.failed == nil || sink.completed != nil {
			t.Fatalf("expected OutcomeFailed when BeforeFinalize fails, got completed=%v failed=%v", sink.completed, sink.failed)
		}
		if !strings.Contains(sink.failed.ErrorMessage, "output upload failed after engine completion") {
			t.Errorf("ErrorMessage = %q, want upload failure message", sink.failed.ErrorMessage)
		}
		if ev := sink.failed.TerminalEvent(); ev.Type != EventRunFailed || ev.RunID != "run-2" {
			t.Errorf("TerminalEvent = %+v, want EventRunFailed with RunID=run-2", ev)
		}
		tempCfg := filepath.Join(os.TempDir(), "rips-run-job-exec-upload-fail.json")
		if _, err := os.Stat(tempCfg); err != nil {
			t.Errorf("expected KeepConfigOnError to preserve %s on upload failure", tempCfg)
		}
	})

	t.Run("validation_error_and_pre_start_cancel", func(t *testing.T) {
		scriptPath := filepath.Join(t.TempDir(), "val.sh")
		script := `#!/bin/sh
printf '{"type":"validation_error","message":"missing mortality table"}\n'
exit 1
`
		if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
			t.Fatalf("write script: %v", err)
		}

		sink := &recordingSink{}
		je := &JobExecution{
			JobID:     "job-exec-val",
			RawConfig: json.RawMessage(`{"projection_date":"2026-01-01"}`),
			Runner:    &Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: t.TempDir()},
		}
		je.Execute(context.Background(), context.Background(), sink)

		if sink.failed == nil || !sink.failed.IsValidationError {
			t.Fatalf("expected validation failure, got %+v", sink.failed)
		}
		if sink.failed.ErrorMessage != "missing mortality table" {
			t.Errorf("ErrorMessage = %q, want missing mortality table", sink.failed.ErrorMessage)
		}

		cancelSink := &recordingSink{}
		jeCancel := &JobExecution{
			JobID:       "job-exec-cancel",
			RawConfig:   json.RawMessage(`{"projection_date":"2026-01-01"}`),
			Runner:      &Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: t.TempDir()},
			IsCancelled: func(context.Context) bool { return true },
		}
		jeCancel.Execute(context.Background(), context.Background(), cancelSink)
		if cancelSink.cancelled == nil || !cancelSink.cancelled.PreStartCancelled {
			t.Fatalf("expected PreStartCancelled outcome, got %+v", cancelSink.cancelled)
		}
	})

	t.Run("exit_zero_without_terminal_event_fails_unless_opted_in", func(t *testing.T) {
		scriptPath := filepath.Join(t.TempDir(), "silent-ok.sh")
		script := "#!/bin/sh\nprintf '{\"type\":\"run_started\",\"run_id\":\"run-silent\"}\\n'\nexit 0\n"
		if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
			t.Fatalf("write script: %v", err)
		}

		// Projection jobs (default AllowMissingTerminalEvent=false) must fail.
		sink := &recordingSink{}
		je := &JobExecution{
			JobID:     "job-exec-silent-fail",
			RawConfig: json.RawMessage(`{"projection_date":"2026-01-01"}`),
			Runner:    &Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: t.TempDir()},
		}
		je.Execute(context.Background(), context.Background(), sink)
		if sink.failed == nil || sink.completed != nil {
			t.Fatalf("expected OutcomeFailed on exit 0 without run_completed, got completed=%v failed=%v", sink.completed, sink.failed)
		}
		if !strings.Contains(sink.failed.ErrorMessage, "run_completed") {
			t.Errorf("ErrorMessage = %q, want missing run_completed message", sink.failed.ErrorMessage)
		}

		// Non-projection commands explicitly opting into AllowMissingTerminalEvent succeed.
		optSink := &recordingSink{}
		jeOpt := &JobExecution{
			JobID:                     "job-exec-silent-opt",
			RawConfig:                 json.RawMessage(`{"projection_date":"2026-01-01"}`),
			Runner:                    &Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: t.TempDir()},
			AllowMissingTerminalEvent: true,
		}
		jeOpt.Execute(context.Background(), context.Background(), optSink)
		if optSink.completed == nil || optSink.failed != nil {
			t.Fatalf("expected OutcomeCompleted with AllowMissingTerminalEvent, got completed=%v failed=%v", optSink.completed, optSink.failed)
		}
		// TerminalEvent must still never synthesize a bare run_completed.
		if ev := optSink.completed.TerminalEvent(); ev.Type != EventRunFailed {
			t.Errorf("TerminalEvent() = %+v, want EventRunFailed when FinalEvent is nil", ev)
		}
	})

	t.Run("exit_zero_with_explicit_run_failed_is_failure", func(t *testing.T) {
		scriptPath := filepath.Join(t.TempDir(), "zero-failed.sh")
		script := "#!/bin/sh\nprintf '{\"type\":\"run_failed\",\"run_id\":\"run-zf\",\"error\":\"boom\",\"elapsed_ms\":77}\\n'\nexit 0\n"
		if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
			t.Fatalf("write script: %v", err)
		}

		sink := &recordingSink{}
		je := &JobExecution{
			JobID:     "job-exec-zero-failed",
			RawConfig: json.RawMessage(`{"projection_date":"2026-01-01"}`),
			Runner:    &Runner{EngineBinary: scriptPath, DataDir: t.TempDir(), OutputDir: t.TempDir()},
		}
		je.Execute(context.Background(), context.Background(), sink)
		if sink.failed == nil || sink.completed != nil {
			t.Fatalf("expected OutcomeFailed on exit 0 with run_failed, got completed=%v failed=%v", sink.completed, sink.failed)
		}
		if sink.failed.ErrorMessage != "boom" || sink.failed.ElapsedMs != 77 {
			t.Errorf("failed = %+v, want error=boom elapsed_ms=77", sink.failed)
		}
		if ev := sink.failed.TerminalEvent(); ev.Type != EventRunFailed || ev.Error != "boom" {
			t.Errorf("TerminalEvent() = %+v, want EventRunFailed/boom", ev)
		}
	})

	t.Run("stdout_scan_error_and_mismatched_run_id_fail", func(t *testing.T) {
		scanOut := reconcileExecutionOutcome(&RunResult{
			ExitStatus: ExitSuccess,
			FinalEvent: &ProgressEvent{Type: EventRunCompleted, RunID: "r1"},
			ScanErr:    errors.New("pipe read error"),
		}, nil, false, 12, "r1", false)
		if scanOut.Kind != OutcomeFailed || !strings.Contains(scanOut.ErrorMessage, "pipe read error") {
			t.Fatalf("expected OutcomeFailed on ScanErr, got %+v", scanOut)
		}

		mismatchOut := reconcileExecutionOutcome(&RunResult{
			ExitStatus: ExitSuccess,
			FinalEvent: &ProgressEvent{Type: EventRunCompleted, RunID: "r2"},
		}, nil, false, 12, "r1", false)
		if mismatchOut.Kind != OutcomeFailed || !strings.Contains(mismatchOut.ErrorMessage, "disagrees with run_started") {
			t.Fatalf("expected OutcomeFailed on mismatched run_id, got %+v", mismatchOut)
		}

		emptyAfterStartOut := reconcileExecutionOutcome(&RunResult{
			ExitStatus: ExitSuccess,
			FinalEvent: &ProgressEvent{Type: EventRunCompleted, RunID: ""},
		}, nil, false, 12, "r1", false)
		if emptyAfterStartOut.Kind != OutcomeFailed || !strings.Contains(emptyAfterStartOut.ErrorMessage, "disagrees with run_started") {
			t.Fatalf("expected OutcomeFailed on empty terminal run_id after run_started, got %+v", emptyAfterStartOut)
		}

		emptyBothOut := reconcileExecutionOutcome(&RunResult{
			ExitStatus: ExitSuccess,
			FinalEvent: &ProgressEvent{Type: EventRunCompleted, RunID: ""},
		}, nil, false, 12, "", false)
		if emptyBothOut.Kind != OutcomeFailed || !strings.Contains(emptyBothOut.ErrorMessage, "without run_id") {
			t.Fatalf("expected OutcomeFailed on empty terminal run_id without run_started, got %+v", emptyBothOut)
		}
	})
}
