package engine

import (
	"context"
	"fmt"
	"io"
	"log/slog"
	"os"
	"os/exec"
	"path/filepath"
	"time"
)

// ExitStatus categorizes the rips-engine exit code.
type ExitStatus int

const (
	ExitSuccess         ExitStatus = 0
	ExitValidationError ExitStatus = 1
	ExitRuntimeError    ExitStatus = 2
	ExitCancelled       ExitStatus = 3
)

// EventCallback is called for each parsed progress event from rips-engine stdout.
type EventCallback func(event *ProgressEvent)

// Runner spawns the rips-engine binary (or delegates to an optional WarmPool)
// and streams its JSON-lines output.
type Runner struct {
	// Path to the rips-engine binary.
	EngineBinary string
	// Base data directory passed via --data-dir.
	DataDir string
	// Output directory passed via --output-dir.
	OutputDir string
	// Optional persistent warm worker pool (`rips-engine serve-jobs`).
	// When nil, each Run spawns a fresh one-shot subprocess.
	WarmPool *WarmPool
}

// Close shuts down any attached WarmPool (no-op when WarmPool is nil).
func (r *Runner) Close() {
	if r != nil && r.WarmPool != nil {
		r.WarmPool.Close()
	}
}

// RunResult holds the outcome of a completed engine run.
type RunResult struct {
	ExitStatus ExitStatus
	// Set if the engine emitted a run_completed or run_failed event.
	FinalEvent *ProgressEvent
	// OS process ID (for cancellation tracking).
	PID int
	// Most recent `validation_error` event message from the engine, if any.
	// The engine emits these to STDOUT (not stderr) on validation failures
	// like missing files or bad config, and exits non-zero without a
	// run_failed event — so this is the primary signal for surfacing the
	// real error to users when a job fails.
	LastValidationError string
	// Tail of the engine's stderr output (last ~8KB). Last-resort fallback
	// for true crashes (panic, segfault) that happen before the engine can
	// emit a structured event.
	Stderr string
	// PanicInfo is populated when the Rust engine crashed and left a panic
	// file at output/runs/{run_id}_panic.json. Read by executeJob to write
	// a run_errors row with source=engine_panic (REQ-006, REQ-007).
	PanicInfo *PanicInfo
	// ScanErr holds any I/O error encountered while reading engine stdout JSON
	// lines so callers fail closed instead of treating a truncated stream as
	// success (#848).
	ScanErr error
}

// StderrCapBytes bounds how much engine stderr we hold in memory per run.
const StderrCapBytes = 8192

// stderrCapBytes is retained as a package-private alias for back-compat
// with internal callers that haven't migrated yet.
const stderrCapBytes = StderrCapBytes

// TailBuffer is an io.Writer that retains the last `Cap` bytes written to it.
// Older bytes are discarded as new ones arrive. Not safe for concurrent writers,
// but os/exec uses a single goroutine per pipe so that's fine here.
//
// Exported so the remote-worker executor can capture engine stderr the same
// way the local-mode runner does — without it, Rust panics, tokio shutdown
// errors, and other end-of-run diagnostics on a remote worker get lost.
type TailBuffer struct {
	Cap int
	buf []byte
}

// tailBuffer kept as a package-private alias so existing callers in this
// file continue to compile without churn.
type tailBuffer = TailBuffer

func (b *TailBuffer) Write(p []byte) (int, error) {
	n := len(p)
	if n >= b.Cap {
		b.buf = append(b.buf[:0], p[n-b.Cap:]...)
		return n, nil
	}
	if len(b.buf)+n > b.Cap {
		shift := (len(b.buf) + n) - b.Cap
		// Copy in place so the backing array keeps full capacity instead of
		// shrinking and reallocating on every subsequent append.
		copy(b.buf, b.buf[shift:])
		b.buf = b.buf[:len(b.buf)-shift]
	}
	b.buf = append(b.buf, p...)
	return n, nil
}

func (b *TailBuffer) String() string { return string(b.buf) }

// Run executes rips-engine with the given config and streams progress events
// to the callback. It blocks until the engine process exits.
//
// The context is used to kill the process on cancellation. When the context
// is cancelled, SIGTERM is sent to the engine process group (with a 10s
// WaitDelay before SIGKILL). If onStart is non-nil, it is invoked with the
// subprocess PID immediately after Start succeeds.
func (r *Runner) Run(ctx context.Context, jobID string, cfg *RunConfig, onStart func(pid int), onEvent EventCallback) (*RunResult, error) {
	// Write config to temp file
	configPath, err := cfg.WriteTempFile(jobID)
	if err != nil {
		return nil, fmt.Errorf("write config: %w", err)
	}
	defer func() {
		if removeErr := os.Remove(configPath); removeErr != nil {
			slog.Warn("failed to remove temp config", "path", configPath, "error", removeErr)
		}
	}()

	return r.RunPreparedConfig(ctx, PreparedRunRequest{
		JobID:        jobID,
		ConfigPath:   configPath,
		JobType:      cfg.JobType,
		ScenarioDir:  cfg.ScenarioDir,
		MaxScenarios: cfg.MaxScenarios,
	}, onStart, onEvent)
}

// PreparedRunRequest describes an engine invocation whose config JSON file has
// already been written to disk (shared by local Runner.Run and remote
// worker.executor).
type PreparedRunRequest struct {
	JobID             string
	ConfigPath        string
	JobType           string
	ScenarioDir       string
	MaxScenarios      *int
	PreservePanicFile bool
}

// SubcommandForJobType maps RunConfig.JobType to the rips-engine subcommand.
func SubcommandForJobType(jobType string) string {
	switch jobType {
	case "scenario":
		return "run-scenarios"
	case "dirsa":
		return "run-dirsa"
	default:
		return "run"
	}
}

// BuildSubprocessArgs builds the CLI arguments for a one-shot rips-engine run.
func BuildSubprocessArgs(subcommand, configPath, dataDir, outputDir, jobID, scenarioDir string, maxScenarios *int) []string {
	args := []string{
		subcommand,
		"--config", configPath,
		"--data-dir", dataDir,
		"--output-dir", outputDir,
		"--job-id", jobID,
	}
	if subcommand == "run-scenarios" && scenarioDir != "" {
		args = append(args, "--scenario-dir", scenarioDir)
	}
	if subcommand == "run-scenarios" && maxScenarios != nil {
		args = append(args, "--max-scenarios", fmt.Sprintf("%d", *maxScenarios))
	}
	return args
}

// RunPreparedConfig executes rips-engine (either via WarmPool when configured
// or as a one-shot subprocess) against a pre-written config file.
func (r *Runner) RunPreparedConfig(
	ctx context.Context,
	req PreparedRunRequest,
	onStart func(pid int),
	onEvent func(ev *ProgressEvent),
) (*RunResult, error) {
	subcommand := SubcommandForJobType(req.JobType)
	if r.WarmPool != nil {
		return r.WarmPool.Run(ctx, WarmJobRequest{
			Command:           subcommand,
			Config:            req.ConfigPath,
			DataDir:           r.DataDir,
			OutputDir:         r.OutputDir,
			JobID:             req.JobID,
			ScenarioDir:       req.ScenarioDir,
			MaxScenarios:      req.MaxScenarios,
			PreservePanicFile: req.PreservePanicFile,
		}, onStart, onEvent)
	}

	args := BuildSubprocessArgs(subcommand, req.ConfigPath, r.DataDir, r.OutputDir, req.JobID, req.ScenarioDir, req.MaxScenarios)
	cmd := exec.CommandContext(ctx, r.EngineBinary, args...)

	// Inject RIPS_RUN_ID so the Rust panic hook can name its output file
	// {run_id}_panic.json. Go reads this file post-mortem after any non-zero
	// exit and writes a run_errors row to ClickHouse (REQ-028). Also point
	// RIPS_PANIC_DIR at {OutputDir}/runs when not explicitly set so non-default
	// OutputDir values receive the panic file in the directory readPanicFile inspects.
	env := append(os.Environ(), "RIPS_RUN_ID="+req.JobID)
	if os.Getenv("RIPS_PANIC_DIR") == "" && r.OutputDir != "" {
		env = append(env, "RIPS_PANIC_DIR="+filepath.Join(r.OutputDir, "runs"))
	}
	cmd.Env = env

	// Tee engine stderr: still flows to the console for live debugging,
	// but we also keep the tail in memory so failed jobs can surface the actual
	// error in the web UI instead of a generic "engine exited with error".
	stderrTail := &TailBuffer{Cap: StderrCapBytes}
	cmd.Stderr = io.MultiWriter(os.Stderr, stderrTail)

	// Set up process group so we can signal the whole group on cancel.
	// No-op on Windows (see runner_windows.go for why).
	setupProcessGroup(cmd)
	cmd.Cancel = func() error {
		return Kill(cmd.Process.Pid)
	}
	cmd.WaitDelay = 10 * time.Second

	// Capture stdout for JSON-lines parsing
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, fmt.Errorf("stdout pipe: %w", err)
	}

	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("start engine: %w", err)
	}

	pid := cmd.Process.Pid
	slog.Info("engine started", "pid", pid, "job_id", req.JobID)
	if onStart != nil {
		onStart(pid)
	}

	result := &RunResult{PID: pid}

	// Parse stdout line by line. ScanEvents drains oversized lines instead of
	// aborting, so the engine can never wedge blocking on a full stdout pipe.
	scanErr := ScanEvents(stdout, func(ev *ProgressEvent) {
		if ev.Type == EventRunCompleted || ev.Type == EventRunFailed {
			result.FinalEvent = ev
		}
		if ev.Type == EventValidationError && ev.Message != "" {
			result.LastValidationError = ev.Message
		}
		if onEvent != nil {
			onEvent(ev)
		}
	})
	if scanErr != nil {
		result.ScanErr = scanErr
		slog.Warn("engine stdout stream ended early", "error", scanErr, "job_id", req.JobID)
	}

	// Wait for process to exit
	waitErr := cmd.Wait()

	if waitErr != nil {
		if exitErr, ok := waitErr.(*exec.ExitError); ok {
			result.ExitStatus = ExitStatus(exitErr.ExitCode())
		} else {
			result.ExitStatus = ExitRuntimeError
			result.Stderr = stderrTail.String()
			if r.OutputDir != "" && req.JobID != "" {
				if pi, piErr := readPanicFileWithOpt(filepath.Join(r.OutputDir, "runs"), req.JobID, !req.PreservePanicFile); piErr != nil {
					slog.Warn("panic file read failed", "job_id", req.JobID, "error", piErr)
				} else {
					result.PanicInfo = pi
				}
			}
			return result, fmt.Errorf("wait for engine: %w", waitErr)
		}
	} else {
		result.ExitStatus = ExitSuccess
	}

	result.Stderr = stderrTail.String()

	// Post-mortem panic file read. The Rust engine writes
	// output/runs/{run_id}_panic.json synchronously in its panic hook.
	// We only attempt this when the exit code is non-zero — a successful
	// run will never produce a panic file (REQ-006, REQ-029).
	if result.ExitStatus != ExitSuccess && r.OutputDir != "" && req.JobID != "" {
		if pi, piErr := readPanicFileWithOpt(filepath.Join(r.OutputDir, "runs"), req.JobID, !req.PreservePanicFile); piErr != nil {
			slog.Warn("panic file read failed", "job_id", req.JobID, "error", piErr)
		} else {
			result.PanicInfo = pi
		}
	}

	slog.Info("engine exited", "pid", pid, "exit_status", result.ExitStatus, "job_id", req.JobID)
	return result, nil
}

// Kill is implemented in runner_unix.go and runner_windows.go with
// platform-specific semantics: Unix sends SIGTERM to the engine's
// process group, Windows uses TerminateProcess on the PID directly.
