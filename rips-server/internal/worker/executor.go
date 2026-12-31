package worker

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// workerRetryBackoffs controls backoff delays between retry attempts for
// output uploads and terminal progress POSTs. Package-level var so tests can
// shrink delays without changing retry counts.
var workerRetryBackoffs = []time.Duration{
	200 * time.Millisecond,
	500 * time.Millisecond,
	1 * time.Second,
}

const maxBufferedProgressEvents = 10000

// executor runs a single remote projection job by wiring the shared
// engine.JobExecution lifecycle to the coordinator HTTP Client (progress
// batching, cancellation polling, and output artifact upload).
type executor struct {
	client       *Client
	cache        *DataCache
	engineBinary string
	warmPool     *engine.WarmPool
	jobID        uuid.UUID
	attemptID    *uuid.UUID
	runConfig    json.RawMessage
	logger       *slog.Logger

	// Progress batching
	mu       sync.Mutex
	eventBuf []engine.ProgressEvent
}

// executeJob runs the full lifecycle of a single job with a one-shot engine subprocess.
func executeJob(ctx context.Context, client *Client, cache *DataCache, engineBinary string, job *jobs.Job) {
	executeJobWithPool(ctx, client, cache, engineBinary, nil, job)
}

// executeJobWithPool runs the full lifecycle of a single job using `warmPool` when non-nil:
// 1. Ensure data is cached
// 2. Prepare run config and execute rips-engine via shared engine.JobExecution
// 3. Stream non-terminal progress to coordinator in batches
// 4. Upload output files before reporting terminal status
// 5. Report authoritative terminal status with retries
func executeJobWithPool(ctx context.Context, client *Client, cache *DataCache, engineBinary string, warmPool *engine.WarmPool, job *jobs.Job) {
	logger := slog.With("job_id", job.ID)

	ex := &executor{
		client:       client,
		cache:        cache,
		engineBinary: engineBinary,
		warmPool:     warmPool,
		jobID:        job.ID,
		attemptID:    job.ActiveAttemptID,
		runConfig:    job.RunConfig,
		logger:       logger,
	}

	ex.run(ctx)
}

func (ex *executor) run(ctx context.Context) {
	// Ensure data bundle is cached (singleflight-coalesced, streamed, ref-counted)
	dataDir, releaseData, err := ex.ensureData()
	if err != nil {
		ex.logger.Error("failed to fetch data bundle", "error", err)
		ex.reportFailure("failed to fetch data bundle: " + err.Error())
		return
	}
	defer releaseData()

	// Create local output directory
	outputDir, err := os.MkdirTemp("", "rips-output-*")
	if err != nil {
		ex.logger.Error("failed to create output dir", "error", err)
		ex.reportFailure("failed to create output dir: " + err.Error())
		return
	}
	defer os.RemoveAll(outputDir)

	runCtx, cancelRun := context.WithCancel(ctx)
	defer cancelRun()

	// Start periodic progress flusher before invoking the shared JobExecution.
	flushCtx, flushCancel := context.WithCancel(ctx)
	var flushWg sync.WaitGroup
	flushWg.Add(1)
	go func() {
		defer flushWg.Done()
		ex.progressFlusher(flushCtx, cancelRun)
	}()

	stopFlusher := func() {
		flushCancel()
		flushWg.Wait()
	}
	defer stopFlusher()

	sink := &remoteJobSink{
		ex:          ex,
		outputDir:   outputDir,
		stopFlusher: stopFlusher,
	}
	je := &engine.JobExecution{
		JobID:     ex.jobID.String(),
		RawConfig: ex.runConfig,
		Runner: &engine.Runner{
			EngineBinary: ex.engineBinary,
			DataDir:      dataDir,
			OutputDir:    outputDir,
			WarmPool:     ex.warmPool,
		},
		PreservePanicFile: true,
		KeepConfigOnError: true,
		Logger:            ex.logger,
	}
	je.Execute(ctx, runCtx, sink)
}

// remoteJobSink adapts engine.ProgressSink to the remote HTTP coordinator:
// non-terminal events are buffered for periodic flushing, terminal events are
// held back until output artifacts finish uploading in BeforeFinalize, and the
// final batch is posted with retries.
type remoteJobSink struct {
	ex          *executor
	outputDir   string
	stopFlusher func()
}

func (s *remoteJobSink) OnStart(_ context.Context, pid int) {
	s.ex.logger.Info("engine job started", "pid", pid, "warm", s.ex.warmPool != nil)
}

func (s *remoteJobSink) OnEvent(_ context.Context, ev *engine.ProgressEvent) {
	if ev == nil {
		return
	}
	// Hold terminal events out of the periodic progress buffer so
	// progressFlusher can never report run_completed before uploadOutputs has
	// persisted all artifacts on the coordinator.
	if ev.Type == engine.EventRunCompleted || ev.Type == engine.EventRunFailed {
		return
	}
	s.ex.bufferEvent(*ev)
}

func (s *remoteJobSink) BeforeFinalize(_ context.Context, outcome *engine.ExecutionOutcome) error {
	s.stopFlusher()
	if outcome.ExitStatus == engine.ExitSuccess {
		s.ex.logger.Info("engine exited", "pid", outcome.PID, "exit_status", outcome.ExitStatus)
	}
	return s.ex.uploadOutputs(s.outputDir)
}

func (s *remoteJobSink) OnComplete(_ context.Context, outcome *engine.ExecutionOutcome) {
	s.flushTerminal(outcome)
}

func (s *remoteJobSink) OnCancel(_ context.Context, outcome *engine.ExecutionOutcome) {
	s.flushTerminal(outcome)
}

func (s *remoteJobSink) OnFail(_ context.Context, outcome *engine.ExecutionOutcome) {
	s.stopFlusher()
	s.flushTerminal(outcome)
}

func (s *remoteJobSink) flushTerminal(outcome *engine.ExecutionOutcome) {
	batch := s.ex.drainBufferedEvents()
	batch = append(batch, outcome.TerminalEvent())
	_ = s.ex.postProgressWithRetry(batch)
}

// ensureData fetches the data bundle if needed, coalescing concurrent workers
// via singleflight and returning a ref-counted data directory path.
func (ex *executor) ensureData() (string, func(), error) {
	return ex.cache.EnsureFromClient(ex.client)
}

// bufferEvent adds an event to the batch buffer.
func (ex *executor) bufferEvent(ev engine.ProgressEvent) {
	ex.mu.Lock()
	defer ex.mu.Unlock()
	ex.eventBuf = append(ex.eventBuf, ev)
}

// progressFlusher periodically flushes buffered events to the server.
// If the server responds with a cancel signal, it cancels runCtx so cmd.Cancel
// sends SIGTERM to the engine process group (with WaitDelay fallback).
func (ex *executor) progressFlusher(ctx context.Context, cancelRun context.CancelFunc) {
	ticker := time.NewTicker(250 * time.Millisecond)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			result := ex.flushEvents()
			if result != nil && result.Cancel {
				ex.logger.Info("cancellation signal received, killing engine")
				cancelRun()
				return
			}
		}
	}
}

// flushEvents sends all buffered non-terminal events to the server.
// On transient HTTP failure, failed events are restored to the front of
// eventBuf (bounded to maxBufferedProgressEvents) so subsequent flushes retry
// them instead of silently dropping progress.
func (ex *executor) flushEvents() *PostProgressResult {
	ex.mu.Lock()
	if len(ex.eventBuf) == 0 {
		ex.mu.Unlock()
		return nil
	}
	events := ex.eventBuf
	ex.eventBuf = nil
	ex.mu.Unlock()

	result, err := ex.client.PostProgressForAttempt(ex.jobID, ex.attemptID, events)
	if err != nil {
		ex.logger.Warn("failed to post progress; retaining events for retry", "error", err, "events", len(events))
		ex.requeueEvents(events)
		return nil
	}
	return result
}

func (ex *executor) requeueEvents(events []engine.ProgressEvent) {
	if len(events) == 0 {
		return
	}
	ex.mu.Lock()
	defer ex.mu.Unlock()
	combined := make([]engine.ProgressEvent, 0, len(events)+len(ex.eventBuf))
	combined = append(combined, events...)
	combined = append(combined, ex.eventBuf...)
	if len(combined) > maxBufferedProgressEvents {
		combined = combined[len(combined)-maxBufferedProgressEvents:]
	}
	ex.eventBuf = combined
}

func (ex *executor) drainBufferedEvents() []engine.ProgressEvent {
	ex.mu.Lock()
	defer ex.mu.Unlock()
	events := ex.eventBuf
	ex.eventBuf = nil
	return events
}

func (ex *executor) postProgressWithRetry(events []engine.ProgressEvent) error {
	if len(events) == 0 {
		return nil
	}
	var lastErr error
	attempts := 1 + len(workerRetryBackoffs)
	for attempt := 0; attempt < attempts; attempt++ {
		if attempt > 0 {
			time.Sleep(workerRetryBackoffs[attempt-1])
		}
		res, err := ex.client.PostProgressForAttempt(ex.jobID, ex.attemptID, events)
		if err == nil {
			if res != nil && res.Cancel {
				ex.logger.Info("coordinator returned cancel on progress POST")
			}
			return nil
		}
		lastErr = err
		ex.logger.Warn("progress POST failed",
			"attempt", attempt+1,
			"max_attempts", attempts,
			"events", len(events),
			"error", err,
		)
	}
	ex.logger.Error("exhausted retries posting progress events", "events", len(events), "error", lastErr)
	return lastErr
}

// collectRunOutputFiles enumerates top-level files in runsDir (manifests,
// monthly summaries, _panic.json) plus single-level files inside any
// {run_id}_trace/ subdirectory.
func collectRunOutputFiles(runsDir string) ([]OutputFile, error) {
	entries, err := os.ReadDir(runsDir)
	if err != nil {
		return nil, err
	}

	var files []OutputFile
	for _, e := range entries {
		name := e.Name()
		if !e.IsDir() {
			files = append(files, OutputFile{
				LocalPath: filepath.Join(runsDir, name),
				RelPath:   name,
			})
			continue
		}
		if len(name) > len("_trace") && strings.HasSuffix(name, "_trace") {
			traceDir := filepath.Join(runsDir, name)
			traceEntries, tErr := os.ReadDir(traceDir)
			if tErr != nil {
				continue
			}
			for _, te := range traceEntries {
				if !te.IsDir() {
					files = append(files, OutputFile{
						LocalPath: filepath.Join(traceDir, te.Name()),
						RelPath:   name + "/" + te.Name(),
					})
				}
			}
		}
	}
	return files, nil
}

// uploadOutputs finds and uploads output files from the given directory,
// retrying transient upload errors with backoff. Returns a non-nil error if
// reading the output directory fails or all upload attempts fail.
func (ex *executor) uploadOutputs(outputDir string) error {
	runsDir := filepath.Join(outputDir, "runs")
	files, err := collectRunOutputFiles(runsDir)
	if err != nil {
		if os.IsNotExist(err) {
			return nil
		}
		ex.logger.Error("failed to read output directory", "error", err)
		return fmt.Errorf("read output directory: %w", err)
	}

	if len(files) == 0 {
		return nil
	}

	var lastErr error
	attempts := 1 + len(workerRetryBackoffs)
	for attempt := 0; attempt < attempts; attempt++ {
		if attempt > 0 {
			time.Sleep(workerRetryBackoffs[attempt-1])
		}
		if err := ex.client.UploadOutputFiles(ex.jobID, files); err != nil {
			lastErr = err
			ex.logger.Warn("output upload attempt failed",
				"attempt", attempt+1,
				"max_attempts", attempts,
				"count", len(files),
				"error", err,
			)
			continue
		}
		ex.logger.Info("uploaded output files", "count", len(files), "attempt", attempt+1)
		return nil
	}

	ex.logger.Error("failed to upload output files after retries", "count", len(files), "error", lastErr)
	return lastErr
}

// reportFailure reports a pre-execution failure to the server with retries.
func (ex *executor) reportFailure(msg string) {
	ev := engine.ProgressEvent{
		Type:  engine.EventRunFailed,
		Error: msg,
	}
	_ = ex.postProgressWithRetry([]engine.ProgressEvent{ev})
}
