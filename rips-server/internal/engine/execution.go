package engine

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
)

// PreparedConfig holds an engine-ready JSON payload (orchestration-only keys
// stripped and server defaults applied while preserving all other JSON tokens
// byte-for-byte, including uint64 seeds > 2^53) alongside the extracted
// orchestration metadata used to construct rips-engine CLI flags.
type PreparedConfig struct {
	EngineJSON   []byte
	JobType      string
	ScenarioDir  string
	MaxScenarios *int
}

// PrepareRunConfig normalizes raw stored job JSON for execution by rips-engine:
//   - extracts orchestration-only keys (`job_type`, `scenario_dir`, `max_scenarios`)
//   - deletes those three keys so Rust's `#[serde(deny_unknown_fields)]` accepts the file
//   - defaults `"parallel"` to `true` when omitted or JSON null (consistent across
//     local Manager and remote worker execution)
//   - preserves every remaining field byte-for-byte via `map[string]json.RawMessage`,
//     preventing `float64` precision loss on `uint64` seeds > 2^53 and preserving
//     explicit zeros and nested engine-passthrough sections.
func PrepareRunConfig(rawConfig json.RawMessage) (*PreparedConfig, error) {
	var raw map[string]json.RawMessage
	if err := json.Unmarshal(rawConfig, &raw); err != nil {
		return nil, fmt.Errorf("parse run config: %w", err)
	}
	if raw == nil {
		return nil, fmt.Errorf("parse run config: empty JSON object")
	}

	var prep PreparedConfig
	if v, ok := raw["job_type"]; ok && !isJSONNull(v) {
		if err := json.Unmarshal(v, &prep.JobType); err != nil {
			return nil, fmt.Errorf("parse job_type: %w", err)
		}
	}
	if v, ok := raw["scenario_dir"]; ok && !isJSONNull(v) {
		if err := json.Unmarshal(v, &prep.ScenarioDir); err != nil {
			return nil, fmt.Errorf("parse scenario_dir: %w", err)
		}
	}
	if v, ok := raw["max_scenarios"]; ok && !isJSONNull(v) {
		var n int
		if err := json.Unmarshal(v, &n); err != nil {
			return nil, fmt.Errorf("parse max_scenarios: %w", err)
		}
		prep.MaxScenarios = &n
	}

	delete(raw, "job_type")
	delete(raw, "scenario_dir")
	delete(raw, "max_scenarios")

	if v, ok := raw["parallel"]; !ok || isJSONNull(v) {
		raw["parallel"] = json.RawMessage("true")
	}

	data, err := json.MarshalIndent(raw, "", "  ")
	if err != nil {
		return nil, fmt.Errorf("marshal run config: %w", err)
	}
	prep.EngineJSON = data
	return &prep, nil
}

func isJSONNull(raw json.RawMessage) bool {
	return strings.TrimSpace(string(raw)) == "null"
}

// WriteTempFile writes the prepared engine JSON to a mode-0600 temp file named
// rips-run-{jobID}.json and returns its path.
func (p *PreparedConfig) WriteTempFile(jobID string) (string, error) {
	path := filepath.Join(os.TempDir(), fmt.Sprintf("rips-run-%s.json", jobID))
	if err := os.WriteFile(path, p.EngineJSON, 0o600); err != nil {
		return "", fmt.Errorf("write config file: %w", err)
	}
	return path, nil
}

// FormatPanicError renders a concise single-line summary of a captured Rust
// engine panic (`panic at <location>: <message>`), returning "" if pi is nil
// or carries no message.
func FormatPanicError(pi *PanicInfo) string {
	if pi == nil || strings.TrimSpace(pi.Message) == "" {
		return ""
	}
	if strings.TrimSpace(pi.Location) != "" {
		return fmt.Sprintf("engine panic at %s: %s", pi.Location, pi.Message)
	}
	return fmt.Sprintf("engine panic: %s", pi.Message)
}

// BuildFailureMessage assembles a user-facing error message for a failed engine
// run following the priority ladder:
//  1. Structured `run_failed` event error (enriched with panic summary if missing)
//  2. Captured Rust panic file summary
//  3. Most recent `validation_error` stdout event
//  4. Captured stderr tail (up to 8KB)
//  5. Runner wait/start error (when non-nil)
//  6. Exit-code / generic fallback
func BuildFailureMessage(result *RunResult, runErr error) string {
	if result != nil {
		panicSummary := FormatPanicError(result.PanicInfo)
		if result.FinalEvent != nil && result.FinalEvent.Type == EventRunFailed && result.FinalEvent.Error != "" {
			errMsg := result.FinalEvent.Error
			if panicSummary != "" && !strings.Contains(errMsg, result.PanicInfo.Message) {
				return panicSummary + " (" + errMsg + ")"
			}
			return errMsg
		}
		if panicSummary != "" {
			return panicSummary
		}
		if msg := strings.TrimSpace(result.LastValidationError); msg != "" {
			return msg
		}
		if result.ScanErr != nil {
			return "engine stdout stream scan failed: " + result.ScanErr.Error()
		}
		if tail := strings.TrimSpace(result.Stderr); tail != "" {
			return tail
		}
	}
	if runErr != nil {
		return "engine error: " + runErr.Error()
	}
	if result != nil && result.ExitStatus != ExitSuccess {
		return fmt.Sprintf("engine exited with code %d", result.ExitStatus)
	}
	return "engine exited with error"
}

// ExecutionOutcomeKind classifies the terminal state of a JobExecution.
type ExecutionOutcomeKind int

const (
	OutcomeCompleted ExecutionOutcomeKind = iota
	OutcomeCancelled
	OutcomeFailed
)

// ExecutionOutcome carries the reconciled outcome of one JobExecution run.
type ExecutionOutcome struct {
	Kind              ExecutionOutcomeKind
	PreStartCancelled bool
	ExitStatus        ExitStatus
	PID               int
	StartedRunID      string
	FinalEvent        *ProgressEvent
	Result            *RunResult
	RunErr            error
	ArtifactErr       error
	ErrorMessage      string
	ElapsedMs         int64
	IsValidationError bool
}

// TerminalEvent returns the authoritative ProgressEvent representing this
// outcome (suitable for remote workers reporting terminal state to the
// coordinator).
func (o *ExecutionOutcome) TerminalEvent() ProgressEvent {
	switch o.Kind {
	case OutcomeCompleted:
		if o.FinalEvent != nil && o.FinalEvent.Type == EventRunCompleted {
			return *o.FinalEvent
		}
		return ProgressEvent{
			Type:  EventRunFailed,
			Error: "missing run_completed terminal event",
			RunID: o.StartedRunID,
		}
	case OutcomeCancelled:
		return ProgressEvent{Type: EventRunFailed, Error: "cancelled by user"}
	default:
		if o.FinalEvent != nil && o.FinalEvent.Type == EventRunFailed {
			ev := *o.FinalEvent
			if o.ErrorMessage != "" {
				ev.Error = o.ErrorMessage
			}
			return ev
		}
		ev := ProgressEvent{
			Type:  EventRunFailed,
			Error: o.ErrorMessage,
		}
		if o.FinalEvent != nil && o.FinalEvent.RunID != "" {
			ev.RunID = o.FinalEvent.RunID
		} else if o.StartedRunID != "" {
			ev.RunID = o.StartedRunID
		}
		return ev
	}
}

// ProgressSink decouples the shared JobExecution lifecycle from how a host
// observes progress, persists state, uploads outputs, and records terminal
// outcomes. Local execution (`internal/jobs`) and remote workers
// (`internal/worker`) each supply a thin concrete adapter.
type ProgressSink interface {
	// OnStart is called once the engine subprocess starts with its OS PID.
	OnStart(ctx context.Context, pid int)
	// OnEvent is called for every parsed progress event from engine stdout.
	OnEvent(ctx context.Context, ev *ProgressEvent)
	// BeforeFinalize runs after the engine exits and before terminal status is
	// dispatched. Remote workers stop their periodic progress flusher and upload
	// output files (manifests, traces, panic files) here; returning an error
	// converts a completed run into OutcomeFailed so the coordinator never marks
	// a job completed without its artifacts. Local runs return nil.
	BeforeFinalize(ctx context.Context, outcome *ExecutionOutcome) error
	// OnComplete records a successful run (after BeforeFinalize succeeded).
	OnComplete(ctx context.Context, outcome *ExecutionOutcome)
	// OnCancel records a cancelled run (pre-start or mid-run).
	OnCancel(ctx context.Context, outcome *ExecutionOutcome)
	// OnFail records a pre-execution, engine, or artifact-upload failure.
	OnFail(ctx context.Context, outcome *ExecutionOutcome)
}

// JobExecution owns the shared config preparation, engine invocation,
// exit/terminal reconciliation, and artifact-barrier finalization used by both
// local Manager jobs and remote worker jobs.
type JobExecution struct {
	JobID             string
	RawConfig         json.RawMessage
	Runner            *Runner
	PreservePanicFile bool
	KeepConfigOnError bool
	// AllowMissingTerminalEvent opts a non-projection command that genuinely
	// emits no terminal event out of the strict `run_completed` requirement (#848).
	// Projection jobs (`run`, `run-scenarios`, `run-dirsa`) must leave this false.
	AllowMissingTerminalEvent bool
	// IsCancelled optionally checks external cancellation state (e.g. Postgres
	// `jobs.status == 'cancelled'`) before starting and after the engine exits.
	IsCancelled func(ctx context.Context) bool
	Logger      *slog.Logger
}

// Execute runs the full job execution lifecycle using `lifecycleCtx` for
// post-exit persistence/reporting and `runCtx` for subprocess cancellation.
// If `runCtx` is nil, `lifecycleCtx` is used for both.
func (je *JobExecution) Execute(lifecycleCtx, runCtx context.Context, sink ProgressSink) {
	if runCtx == nil {
		runCtx = lifecycleCtx
	}
	logger := je.Logger
	if logger == nil {
		logger = slog.With("job_id", je.JobID)
	}

	prep, err := PrepareRunConfig(je.RawConfig)
	if err != nil {
		logger.Error("failed to prepare job config", "error", err)
		sink.OnFail(lifecycleCtx, &ExecutionOutcome{
			Kind:         OutcomeFailed,
			ExitStatus:   ExitValidationError,
			ErrorMessage: "invalid run config: " + err.Error(),
		})
		return
	}

	configPath, err := prep.WriteTempFile(je.JobID)
	if err != nil {
		logger.Error("failed to write config", "error", err)
		sink.OnFail(lifecycleCtx, &ExecutionOutcome{
			Kind:         OutcomeFailed,
			ExitStatus:   ExitRuntimeError,
			ErrorMessage: "failed to write config: " + err.Error(),
		})
		return
	}

	outcome := ExecutionOutcome{ExitStatus: ExitRuntimeError}
	defer func() {
		if !je.KeepConfigOnError || (outcome.Kind == OutcomeCompleted && outcome.ArtifactErr == nil) {
			if removeErr := os.Remove(configPath); removeErr != nil && !os.IsNotExist(removeErr) {
				logger.Warn("failed to remove temp config", "path", configPath, "error", removeErr)
			}
		} else {
			logger.Info("preserved engine config for diagnosis", "path", configPath)
		}
	}()

	if je.IsCancelled != nil && je.IsCancelled(lifecycleCtx) {
		outcome = ExecutionOutcome{
			Kind:              OutcomeCancelled,
			PreStartCancelled: true,
			ExitStatus:        ExitCancelled,
		}
		sink.OnCancel(lifecycleCtx, &outcome)
		return
	}

	var startedRunID string
	var pid int
	res, runErr := je.Runner.RunPreparedConfig(runCtx, PreparedRunRequest{
		JobID:             je.JobID,
		ConfigPath:        configPath,
		JobType:           prep.JobType,
		ScenarioDir:       prep.ScenarioDir,
		MaxScenarios:      prep.MaxScenarios,
		PreservePanicFile: je.PreservePanicFile,
	}, func(p int) {
		pid = p
		sink.OnStart(lifecycleCtx, p)
	}, func(ev *ProgressEvent) {
		if ev != nil && ev.Type == EventRunStarted && ev.RunID != "" {
			startedRunID = ev.RunID
		}
		sink.OnEvent(lifecycleCtx, ev)
	})

	cancelled := (je.IsCancelled != nil && je.IsCancelled(lifecycleCtx)) ||
		(runCtx.Err() != nil && lifecycleCtx.Err() == nil)
	outcome = reconcileExecutionOutcome(res, runErr, cancelled, pid, startedRunID, je.AllowMissingTerminalEvent)

	if je.KeepConfigOnError && outcome.Kind == OutcomeFailed {
		subcommand := SubcommandForJobType(prep.JobType)
		args := BuildSubprocessArgs(subcommand, configPath, je.Runner.DataDir, je.Runner.OutputDir, je.JobID, prep.ScenarioDir, prep.MaxScenarios)
		finalType := "<none>"
		if outcome.FinalEvent != nil {
			finalType = string(outcome.FinalEvent.Type)
		}
		stderrTail := ""
		if res != nil {
			stderrTail = strings.TrimSpace(res.Stderr)
		}
		logger.Warn("engine exited non-zero",
			"pid", pid,
			"exit_status", outcome.ExitStatus,
			"final_event_type", finalType,
			"stderr_tail", stderrTail,
		)
		logger.Warn("rerun command",
			"cmd", je.Runner.EngineBinary+" "+strings.Join(args, " "),
		)
	}

	if artifactErr := sink.BeforeFinalize(lifecycleCtx, &outcome); artifactErr != nil {
		outcome.ArtifactErr = artifactErr
		applyArtifactError(&outcome, artifactErr)
	}

	switch outcome.Kind {
	case OutcomeCompleted:
		sink.OnComplete(lifecycleCtx, &outcome)
	case OutcomeCancelled:
		sink.OnCancel(lifecycleCtx, &outcome)
	default:
		sink.OnFail(lifecycleCtx, &outcome)
	}
}

func reconcileExecutionOutcome(
	res *RunResult,
	runErr error,
	cancelled bool,
	pid int,
	startedRunID string,
	allowMissingTerminal bool,
) ExecutionOutcome {
	out := ExecutionOutcome{
		PID:          pid,
		StartedRunID: startedRunID,
		Result:       res,
		RunErr:       runErr,
	}
	if res != nil {
		out.ExitStatus = res.ExitStatus
		out.FinalEvent = res.FinalEvent
		if out.PID == 0 {
			out.PID = res.PID
		}
	}

	if cancelled || (runErr == nil && res != nil && res.ExitStatus == ExitCancelled) {
		out.Kind = OutcomeCancelled
		out.ExitStatus = ExitCancelled
		return out
	}

	if runErr != nil {
		out.Kind = OutcomeFailed
		if res == nil || res.ExitStatus == ExitSuccess {
			out.ExitStatus = ExitRuntimeError
		}
		out.ErrorMessage = BuildFailureMessage(res, runErr)
		return out
	}

	if res == nil {
		out.Kind = OutcomeFailed
		out.ExitStatus = ExitRuntimeError
		out.ErrorMessage = "engine exited 0 without execution result"
		return out
	}

	if res.ExitStatus == ExitSuccess {
		if res.ScanErr != nil {
			out.Kind = OutcomeFailed
			out.ExitStatus = ExitRuntimeError
			out.ErrorMessage = "engine stdout stream scan failed: " + res.ScanErr.Error()
			return out
		}
		if res.FinalEvent != nil && res.FinalEvent.Type == EventRunFailed {
			out.Kind = OutcomeFailed
			out.ExitStatus = ExitRuntimeError
			out.ErrorMessage = BuildFailureMessage(res, nil)
			out.ElapsedMs = res.FinalEvent.ElapsedMs
			return out
		}
		if !allowMissingTerminal && (res.FinalEvent == nil || res.FinalEvent.Type != EventRunCompleted) {
			out.Kind = OutcomeFailed
			out.ExitStatus = ExitRuntimeError
			out.ErrorMessage = "engine exited 0 without emitting run_completed terminal event"
			return out
		}
		if res.FinalEvent != nil && res.FinalEvent.Type == EventRunCompleted {
			termRunID := strings.TrimSpace(res.FinalEvent.RunID)
			startRunID := strings.TrimSpace(startedRunID)
			if startRunID != "" && termRunID != startRunID {
				out.Kind = OutcomeFailed
				out.ExitStatus = ExitRuntimeError
				out.ErrorMessage = fmt.Sprintf("terminal event run_id %q disagrees with run_started run_id %q", termRunID, startRunID)
				return out
			}
			if !allowMissingTerminal && termRunID == "" {
				out.Kind = OutcomeFailed
				out.ExitStatus = ExitRuntimeError
				out.ErrorMessage = "engine emitted run_completed without run_id"
				return out
			}
		}
		out.Kind = OutcomeCompleted
		out.ExitStatus = ExitSuccess
		return out
	}

	out.Kind = OutcomeFailed
	out.IsValidationError = res.ExitStatus == ExitValidationError
	out.ErrorMessage = BuildFailureMessage(res, nil)
	if res.FinalEvent != nil && res.FinalEvent.Type == EventRunFailed {
		out.ElapsedMs = res.FinalEvent.ElapsedMs
	}
	return out
}

func applyArtifactError(outcome *ExecutionOutcome, artifactErr error) {
	if outcome.Kind == OutcomeCompleted {
		outcome.Kind = OutcomeFailed
		outcome.ErrorMessage = fmt.Sprintf("output upload failed after engine completion: %v", artifactErr)
		return
	}
	if outcome.Kind == OutcomeFailed {
		if strings.TrimSpace(outcome.ErrorMessage) != "" {
			outcome.ErrorMessage = fmt.Sprintf("%s (output upload also failed: %v)", outcome.ErrorMessage, artifactErr)
		} else {
			outcome.ErrorMessage = fmt.Sprintf("output upload failed: %v", artifactErr)
		}
	}
}
