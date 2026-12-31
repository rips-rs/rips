package jobs

import (
	"context"
	"log/slog"
	"sync"
	"time"
)

const defaultWorkerPollInterval = 5 * time.Second

// ClaimFunc atomically claims the next queued job from persistent storage,
// returning (nil, nil) when no job is available.
type ClaimFunc func(ctx context.Context) (*Job, error)

// WorkFunc executes a claimed job and blocks until execution completes.
type WorkFunc func(ctx context.Context, job *Job)

// WorkerPool runs a fixed number of goroutines that claim queued jobs directly
// from PostgreSQL upon a non-blocking nudge or fallback poll ticker.
type WorkerPool struct {
	concurrency  int
	pollInterval time.Duration
	claimFn      ClaimFunc
	workFn       WorkFunc
	nudgeCh      chan struct{}
	wg           sync.WaitGroup
	cancel       context.CancelFunc
}

// NewWorkerPool creates a worker pool with the given concurrency.
// Call Start() to begin processing.
func NewWorkerPool(concurrency int, claimFn ClaimFunc, workFn WorkFunc) *WorkerPool {
	if concurrency < 1 {
		concurrency = 1
	}
	return &WorkerPool{
		concurrency:  concurrency,
		pollInterval: defaultWorkerPollInterval,
		claimFn:      claimFn,
		workFn:       workFn,
		nudgeCh:      make(chan struct{}, concurrency),
	}
}

// Start launches the worker goroutines. They run until Stop() is called.
func (p *WorkerPool) Start(ctx context.Context) {
	workerCtx, cancel := context.WithCancel(ctx)
	p.cancel = cancel

	pollInterval := p.pollInterval
	if pollInterval <= 0 {
		pollInterval = defaultWorkerPollInterval
	}

	for i := range p.concurrency {
		p.wg.Add(1)
		go func(id int) {
			defer p.wg.Done()
			slog.Info("worker started", "worker_id", id)

			ticker := time.NewTicker(pollInterval)
			defer ticker.Stop()

			p.drainAvailable(workerCtx, id)

			for {
				select {
				case <-workerCtx.Done():
					slog.Info("worker stopping", "worker_id", id)
					return
				case <-p.nudgeCh:
					p.drainAvailable(workerCtx, id)
				case <-ticker.C:
					p.drainAvailable(workerCtx, id)
				}
			}
		}(i)
	}
}

func (p *WorkerPool) drainAvailable(ctx context.Context, workerID int) {
	if p.claimFn == nil || p.workFn == nil {
		return
	}
	for {
		if ctx.Err() != nil {
			return
		}
		job, err := p.claimFn(ctx)
		if err != nil {
			if ctx.Err() == nil {
				slog.Warn("worker claim failed", "worker_id", workerID, "error", err)
			}
			return
		}
		if job == nil {
			return
		}
		// Wake an idle sibling worker immediately in case additional jobs
		// remain queued while this goroutine executes `job`.
		p.Nudge()
		slog.Info("worker claimed job", "worker_id", workerID, "job_id", job.ID)
		p.workFn(ctx, job)
	}
}

// Nudge wakes an idle worker goroutine to check PostgreSQL for queued jobs.
// Non-blocking: if all nudge slots are already full, workers will drain the
// queue as they finish their current jobs.
func (p *WorkerPool) Nudge() {
	select {
	case p.nudgeCh <- struct{}{}:
	default:
	}
}

// Stop signals workers to finish and waits for them to drain.
func (p *WorkerPool) Stop() {
	if p.cancel != nil {
		p.cancel()
	}
	p.wg.Wait()
	slog.Info("all workers stopped")
}
