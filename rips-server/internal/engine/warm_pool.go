package engine

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"os"
	"os/exec"
	"path/filepath"
	"sync"
	"time"
)

const warmHandshakeTimeout = 10 * time.Second
const warmCloseWaitTimeout = 5 * time.Second

// warmKillGraceTimeout bounds the SIGTERM-to-SIGKILL escalation window when
// terminating an unhealthy or cancelled warm subprocess. Package-level var so
// unit tests can exercise SIGKILL escalation in milliseconds.
var warmKillGraceTimeout = warmCloseWaitTimeout

const stderrFenceMarkerByte = 0x1e
const stderrFencePrefix = "\x1e__RIPS_STDERR_END__:"
const maxStderrFenceLineLen = 256

// WarmJobRequest mirrors `src/bin/rips-engine/job_server.rs::JobRequest`.
type WarmJobRequest struct {
	Command           string   `json:"command"`
	Config            string   `json:"config"`
	DataDir           string   `json:"data_dir"`
	OutputDir         string   `json:"output_dir"`
	JobID             string   `json:"job_id,omitempty"`
	DryRun            bool     `json:"dry_run,omitempty"`
	WriteMonthlyJSON  bool     `json:"write_monthly_json,omitempty"`
	ScenarioDir       string   `json:"scenario_dir,omitempty"`
	CreditSpread      *float64 `json:"credit_spread,omitempty"`
	MaxScenarios      *int     `json:"max_scenarios,omitempty"`
	StderrFence       string   `json:"stderr_fence,omitempty"`
	PreservePanicFile bool     `json:"-"`
}

// swappableTailWriter forwards all engine stderr to sink (os.Stderr by default)
// while capturing only the currently executing job's stderr in a per-job
// TailBuffer. When a worker advertises `stderr_fence`, it emits a unique
// `\x1e__RIPS_STDERR_END__:<token>\n` marker on stderr before `job_done` on
// stdout; swappableTailWriter strips the marker from both the tail and the
// forwarded sink, detaches `tail` immediately at the fence boundary, and closes
// `fenceDone` so the caller has a strict happens-before guarantee with zero
// sleeps and zero cross-job leakage.
type swappableTailWriter struct {
	sink io.Writer // defaults to os.Stderr when nil

	mu          sync.Mutex
	tail        *TailBuffer
	activeFence string
	fenceDone   chan struct{}
	pending     []byte
}

// BeginJob attaches a per-job TailBuffer and arms a fence channel that closes
// as soon as the worker's stderr pipe delivers the matching fence sentinel.
func (w *swappableTailWriter) BeginJob(tail *TailBuffer, fence string) <-chan struct{} {
	ch := make(chan struct{})
	w.mu.Lock()
	w.tail = tail
	w.activeFence = fence
	w.fenceDone = ch
	w.mu.Unlock()
	return ch
}

// EndJob detaches any active TailBuffer and clears the armed fence.
func (w *swappableTailWriter) EndJob() {
	w.mu.Lock()
	w.tail = nil
	w.activeFence = ""
	w.fenceDone = nil
	w.mu.Unlock()
}

func (w *swappableTailWriter) Write(p []byte) (int, error) {
	if len(p) == 0 {
		return 0, nil
	}
	sink := w.sink
	if sink == nil {
		sink = os.Stderr
	}

	// Fast path: no buffered partial sentinel and no RS (0x1e) marker byte in p.
	w.mu.Lock()
	if len(w.pending) == 0 && bytes.IndexByte(p, stderrFenceMarkerByte) < 0 {
		if w.tail != nil {
			_, _ = w.tail.Write(p)
		}
		w.mu.Unlock()
		_, _ = sink.Write(p)
		return len(p), nil
	}

	w.pending = append(w.pending, p...)
	var forward []byte
	prefixBytes := []byte(stderrFencePrefix)

	for len(w.pending) > 0 {
		idx := bytes.IndexByte(w.pending, stderrFenceMarkerByte)
		if idx < 0 {
			if w.tail != nil {
				_, _ = w.tail.Write(w.pending)
			}
			forward = append(forward, w.pending...)
			w.pending = w.pending[:0]
			break
		}
		if idx > 0 {
			chunk := w.pending[:idx]
			if w.tail != nil {
				_, _ = w.tail.Write(chunk)
			}
			forward = append(forward, chunk...)
			w.pending = w.pending[idx:]
		}

		// w.pending[0] == stderrFenceMarkerByte.
		if len(w.pending) < len(prefixBytes) {
			if bytes.HasPrefix(prefixBytes, w.pending) {
				// Partial sentinel prefix split across pipe reads; wait for more bytes.
				break
			}
			// Not our sentinel: emit the single 0x1e byte and continue scanning.
			if w.tail != nil {
				_, _ = w.tail.Write(w.pending[:1])
			}
			forward = append(forward, w.pending[0])
			w.pending = w.pending[1:]
			continue
		}

		if !bytes.HasPrefix(w.pending, prefixBytes) {
			if w.tail != nil {
				_, _ = w.tail.Write(w.pending[:1])
			}
			forward = append(forward, w.pending[0])
			w.pending = w.pending[1:]
			continue
		}

		rest := w.pending[len(prefixBytes):]
		nl := bytes.IndexByte(rest, '\n')
		if nl < 0 {
			if len(w.pending) > maxStderrFenceLineLen {
				// Unterminated garbage starting with prefix; emit 0x1e and move on.
				if w.tail != nil {
					_, _ = w.tail.Write(w.pending[:1])
				}
				forward = append(forward, w.pending[0])
				w.pending = w.pending[1:]
				continue
			}
			// Fence token split across pipe reads; wait for the trailing newline.
			break
		}

		token := string(bytes.TrimSuffix(rest[:nl], []byte{'\r'}))
		w.pending = rest[nl+1:]
		if w.activeFence != "" && token == w.activeFence {
			// All bytes preceding the fence have already been recorded in w.tail.
			// Detach w.tail immediately before signaling fenceDone so no subsequent
			// bytes can ever contaminate this job's TailBuffer.
			w.tail = nil
			w.activeFence = ""
			ch := w.fenceDone
			w.fenceDone = nil
			if ch != nil {
				close(ch)
			}
		}
	}

	// Compact pending slice if its backing array grew past the tail.
	if len(w.pending) == 0 {
		w.pending = w.pending[:0]
	} else if cap(w.pending) > 4*maxStderrFenceLineLen && len(w.pending) <= maxStderrFenceLineLen {
		w.pending = append([]byte(nil), w.pending...)
	}
	w.mu.Unlock()

	if len(forward) > 0 {
		_, _ = sink.Write(forward)
	}
	return len(p), nil
}

type binaryIdentity struct {
	size        int64
	modTimeNano int64
	inode       fileInodeIdentity
}

func statBinaryIdentity(path string) (binaryIdentity, error) {
	info, err := os.Stat(path)
	if err != nil {
		return binaryIdentity{}, err
	}
	return binaryIdentity{
		size:        info.Size(),
		modTimeNano: info.ModTime().UnixNano(),
		inode:       statFileInode(info),
	}, nil
}

type warmProc struct {
	cmd                 *exec.Cmd
	pid                 int
	binID               binaryIdentity
	stdin               io.WriteCloser
	stdout              *bufio.Reader
	stderr              *swappableTailWriter
	waitDone            chan struct{}
	waitErr             error
	supportsStderrFence bool
	fenceSeq            uint64
}

// WarmPool manages a pool of persistent `rips-engine serve-jobs` subprocesses
// so repeated jobs reuse loaded rate tables, assumption bundles, methods, and
// prebaked mortality/lapse curves in RAM while keeping per-job crash isolation,
// stderr capture, panic files, and process-group cancellation intact.
type WarmPool struct {
	engineBinary string
	maxIdle      int

	mu     sync.Mutex
	idle   []*warmProc
	closed bool
}

// NewWarmPool creates a warm process pool that keeps up to `maxIdle` idle
// `rips-engine serve-jobs` processes ready for reuse.
func NewWarmPool(engineBinary string, maxIdle int) *WarmPool {
	if maxIdle < 1 {
		maxIdle = 1
	}
	return &WarmPool{
		engineBinary: engineBinary,
		maxIdle:      maxIdle,
	}
}

func (p *WarmPool) popIdle() *warmProc {
	curID, statErr := statBinaryIdentity(p.engineBinary)
	var stale []*warmProc

	p.mu.Lock()
	var selected *warmProc
	for len(p.idle) > 0 {
		n := len(p.idle)
		proc := p.idle[n-1]
		p.idle = p.idle[:n-1]
		select {
		case <-proc.waitDone:
			// Subprocess died while idle; discard and continue searching.
			_ = proc.stdin.Close()
		default:
			if statErr != nil || curID != proc.binID {
				slog.Info("warm engine binary changed on disk; discarding stale worker",
					"pid", proc.pid,
					"binary", p.engineBinary,
				)
				stale = append(stale, proc)
				continue
			}
			selected = proc
		}
		if selected != nil {
			break
		}
	}
	p.mu.Unlock()

	for _, proc := range stale {
		discardProc(proc)
	}
	return selected
}

func (p *WarmPool) returnOrDiscard(proc *warmProc) {
	p.mu.Lock()
	keep := !p.closed && len(p.idle) < p.maxIdle
	if keep {
		select {
		case <-proc.waitDone:
			keep = false
		default:
			p.idle = append(p.idle, proc)
		}
	}
	p.mu.Unlock()

	if !keep {
		discardProc(proc)
	}
}

func discardProc(proc *warmProc) {
	if proc == nil {
		return
	}
	_ = proc.stdin.Close()
	select {
	case <-proc.waitDone:
		return
	case <-time.After(warmKillGraceTimeout):
		terminateProc(proc, warmKillGraceTimeout)
	}
}

// terminateProc sends SIGTERM to the warm process group, closes stdin, and
// escalates to SIGKILL after grace if the process does not exit, ensuring
// callers never block indefinitely on <-proc.waitDone.
func terminateProc(proc *warmProc, grace time.Duration) {
	if proc == nil {
		return
	}
	_ = Kill(proc.pid)
	_ = proc.stdin.Close()
	select {
	case <-proc.waitDone:
	case <-time.After(grace):
		_ = ForceKill(proc.pid)
		if proc.cmd != nil && proc.cmd.Process != nil {
			_ = proc.cmd.Process.Kill()
		}
		<-proc.waitDone
	}
}

// Close terminates all idle warm processes gracefully (EOF on stdin with
// SIGTERM fallback) and prevents new idle processes from being retained.
func (p *WarmPool) Close() {
	p.mu.Lock()
	p.closed = true
	idle := p.idle
	p.idle = nil
	p.mu.Unlock()

	for _, proc := range idle {
		discardProc(proc)
	}
}

func (p *WarmPool) isClosed() bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.closed
}

func (p *WarmPool) spawn(ctx context.Context) (*warmProc, error) {
	if p.isClosed() {
		return nil, errors.New("warm pool closed")
	}

	binID, statErr := statBinaryIdentity(p.engineBinary)
	if statErr != nil {
		return nil, fmt.Errorf("stat engine binary: %w", statErr)
	}

	// Do NOT use exec.CommandContext here: the subprocess outlives individual
	// job contexts; active-job cancellation explicitly signals proc.pid.
	cmd := exec.Command(p.engineBinary, "serve-jobs")
	setupProcessGroup(cmd)

	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, fmt.Errorf("serve-jobs stdin pipe: %w", err)
	}
	stdoutPipe, err := cmd.StdoutPipe()
	if err != nil {
		return nil, fmt.Errorf("serve-jobs stdout pipe: %w", err)
	}
	stderrWriter := &swappableTailWriter{}
	cmd.Stderr = stderrWriter

	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("start serve-jobs: %w", err)
	}

	proc := &warmProc{
		cmd:      cmd,
		pid:      cmd.Process.Pid,
		binID:    binID,
		stdin:    stdin,
		stdout:   bufio.NewReaderSize(stdoutPipe, 64*1024),
		stderr:   stderrWriter,
		waitDone: make(chan struct{}),
	}

	go func() {
		proc.waitErr = cmd.Wait()
		close(proc.waitDone)
	}()

	readyErrCh := make(chan error, 1)
	go func() {
		var readyEv *ProgressEvent
		scanErr := scanEventsUntil(proc.stdout, func(ev *ProgressEvent) bool {
			if ev.Type == EventWorkerReady {
				readyEv = ev
				return true
			}
			return false
		})
		if readyEv != nil {
			proc.supportsStderrFence = readyEv.StderrFence
			slog.Debug("warm engine worker handshake",
				"pid", proc.pid,
				"git_sha", readyEv.GitSHA,
				"build_timestamp", readyEv.BuildTimestamp,
				"stderr_fence", readyEv.StderrFence,
			)
			readyErrCh <- nil
		} else if scanErr != nil {
			readyErrCh <- scanErr
		} else {
			readyErrCh <- io.EOF
		}
	}()

	timer := time.NewTimer(warmHandshakeTimeout)
	defer timer.Stop()

	select {
	case err := <-readyErrCh:
		if err != nil {
			discardProc(proc)
			return nil, fmt.Errorf("serve-jobs worker_ready handshake: %w", err)
		}
		slog.Debug("warm engine worker ready", "pid", proc.pid)
		return proc, nil
	case <-ctx.Done():
		_ = Kill(proc.pid)
		discardProc(proc)
		return nil, ctx.Err()
	case <-timer.C:
		_ = Kill(proc.pid)
		discardProc(proc)
		return nil, fmt.Errorf("serve-jobs worker_ready handshake timed out after %s", warmHandshakeTimeout)
	}
}

// Run executes one job on an idle warm process (spawning one if needed) and
// returns a RunResult compatible with Runner.Run.
func (p *WarmPool) Run(
	ctx context.Context,
	req WarmJobRequest,
	onStart func(pid int),
	onEvent EventCallback,
) (*RunResult, error) {
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}

	var proc *warmProc
	var fromIdle bool
	var err error
	for attempt := 0; attempt < 2; attempt++ {
		if proc = p.popIdle(); proc != nil {
			fromIdle = true
		} else {
			fromIdle = false
			proc, err = p.spawn(ctx)
			if err != nil {
				return nil, err
			}
		}

		reqCopy := req
		var fence string
		if proc.supportsStderrFence {
			proc.fenceSeq++
			fence = fmt.Sprintf("%d-%d", proc.pid, proc.fenceSeq)
			reqCopy.StderrFence = fence
		}
		payload, err := json.Marshal(reqCopy)
		if err != nil {
			p.returnOrDiscard(proc)
			return nil, fmt.Errorf("marshal warm job request: %w", err)
		}
		payload = append(payload, '\n')

		stderrTail := &TailBuffer{Cap: StderrCapBytes}
		fenceDone := proc.stderr.BeginJob(stderrTail, fence)

		if _, writeErr := proc.stdin.Write(payload); writeErr != nil {
			proc.stderr.EndJob()
			discardProc(proc)
			if fromIdle && attempt == 0 {
				continue
			}
			return nil, fmt.Errorf("write warm job request: %w", writeErr)
		}

		slog.Info("warm job dispatched", "pid", proc.pid, "job_id", req.JobID, "reused", fromIdle)
		if onStart != nil {
			onStart(proc.pid)
		}

		// Cancel in-flight job by killing the process group when ctx cancels,
		// matching Runner.Run's Kill + 10s WaitDelay escalation.
		stopWatch := make(chan struct{})
		watchDone := make(chan struct{})
		go func(pid int, cmd *exec.Cmd) {
			defer close(watchDone)
			var killTimer *time.Timer
			defer func() {
				if killTimer != nil {
					killTimer.Stop()
				}
			}()
			select {
			case <-ctx.Done():
				_ = Kill(pid)
				killTimer = time.AfterFunc(10*time.Second, func() {
					_ = ForceKill(pid)
					if cmd.Process != nil {
						_ = cmd.Process.Kill()
					}
				})
				<-stopWatch
			case <-stopWatch:
			}
		}(proc.pid, proc.cmd)

		result := &RunResult{PID: proc.pid}
		var doneEv *ProgressEvent
		sawEvents := false
		scanErr := scanEventsUntil(proc.stdout, func(ev *ProgressEvent) bool {
			if ev.Type == EventWorkerReady {
				return false
			}
			if ev.Type == EventJobDone {
				doneEv = ev
				return true
			}
			sawEvents = true
			if ev.Type == EventRunCompleted || ev.Type == EventRunFailed {
				result.FinalEvent = ev
			}
			if ev.Type == EventValidationError && ev.Message != "" {
				result.LastValidationError = ev.Message
			}
			if onEvent != nil {
				onEvent(ev)
			}
			return false
		})

		close(stopWatch)
		<-watchDone

		if scanErr != nil && scanErr != io.EOF {
			result.ScanErr = scanErr
			slog.Warn("warm engine stdout stream ended early", "error", scanErr, "job_id", req.JobID)
		}

		if doneEv != nil && scanErr == nil && ctx.Err() == nil {
			if doneEv.ExitCode != nil {
				result.ExitStatus = ExitStatus(*doneEv.ExitCode)
			} else {
				result.ExitStatus = ExitSuccess
			}
			reuseProc := true
			if proc.supportsStderrFence {
				fenceTimer := time.NewTimer(warmCloseWaitTimeout)
				select {
				case <-fenceDone:
				case <-proc.waitDone:
					// Worker exited before delivering the stderr fence; do not reuse.
					reuseProc = false
				case <-fenceTimer.C:
					slog.Warn("warm worker stderr fence timed out; discarding worker",
						"pid", proc.pid,
						"job_id", req.JobID,
					)
					reuseProc = false
				}
				fenceTimer.Stop()
			}
			proc.stderr.EndJob()
			result.Stderr = stderrTail.String()
			if result.ExitStatus != ExitSuccess && req.OutputDir != "" && req.JobID != "" {
				if pi, piErr := readPanicFileWithOpt(filepath.Join(req.OutputDir, "runs"), req.JobID, !req.PreservePanicFile); piErr != nil {
					slog.Warn("panic file read failed", "job_id", req.JobID, "error", piErr)
				} else {
					result.PanicInfo = pi
				}
			}
			cacheHit := doneEv.CacheHit != nil && *doneEv.CacheHit
			if reuseProc {
				p.returnOrDiscard(proc)
			} else {
				discardProc(proc)
			}
			slog.Info("warm job finished",
				"pid", proc.pid,
				"job_id", req.JobID,
				"exit_status", result.ExitStatus,
				"cache_hit", cacheHit,
			)
			return result, nil
		}

		// Subprocess exited unexpectedly, closed stdout early, or was cancelled:
		// kill and reap with bounded SIGTERM->SIGKILL escalation FIRST while
		// tail is still attached so the stderr copy goroutine drains through
		// EOF before we read stderrTail (stopWatch above already cancelled its
		// own killTimer, so we must escalate here rather than blocking forever).
		terminateProc(proc, warmKillGraceTimeout)
		waitErr := proc.waitErr
		proc.stderr.EndJob()

		result.Stderr = stderrTail.String()
		if waitErr != nil {
			if exitErr, ok := waitErr.(*exec.ExitError); ok {
				result.ExitStatus = ExitStatus(exitErr.ExitCode())
			} else if ctx.Err() == nil {
				result.ExitStatus = ExitRuntimeError
				if req.OutputDir != "" && req.JobID != "" {
					if pi, piErr := readPanicFileWithOpt(filepath.Join(req.OutputDir, "runs"), req.JobID, !req.PreservePanicFile); piErr != nil {
						slog.Warn("panic file read failed", "job_id", req.JobID, "error", piErr)
					} else {
						result.PanicInfo = pi
					}
				}
				return result, fmt.Errorf("wait for warm engine: %w", waitErr)
			} else {
				result.ExitStatus = ExitRuntimeError
			}
		} else if doneEv != nil && doneEv.ExitCode != nil {
			result.ExitStatus = ExitStatus(*doneEv.ExitCode)
		} else if ctx.Err() != nil {
			result.ExitStatus = ExitCancelled
		} else {
			result.ExitStatus = ExitRuntimeError
		}

		if result.ExitStatus != ExitSuccess && req.OutputDir != "" && req.JobID != "" {
			if pi, piErr := readPanicFileWithOpt(filepath.Join(req.OutputDir, "runs"), req.JobID, !req.PreservePanicFile); piErr != nil {
				slog.Warn("panic file read failed", "job_id", req.JobID, "error", piErr)
			} else {
				result.PanicInfo = pi
			}
		}

		if fromIdle && !sawEvents && result.FinalEvent == nil && result.PanicInfo == nil && result.Stderr == "" && scanErr == io.EOF && ctx.Err() == nil && attempt == 0 {
			// Idle worker died right before receiving our request; retry once.
			continue
		}

		slog.Info("warm engine worker exited", "pid", proc.pid, "exit_status", result.ExitStatus, "job_id", req.JobID)
		return result, nil
	}

	return nil, errors.New("warm pool failed to execute job after retry")
}
