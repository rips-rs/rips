package worker

import (
	"context"
	"log/slog"
	"os"
	"runtime"
	"sync"
	"sync/atomic"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

type listenConn interface {
	ExecListen(ctx context.Context) error
	WaitForNotification(ctx context.Context) error
	Release()
	CloseAndRelease()
}

type pgxListenConn struct {
	conn *pgxpool.Conn
}

func (c *pgxListenConn) ExecListen(ctx context.Context) error {
	_, err := c.conn.Exec(ctx, "LISTEN job_queued")
	return err
}

func (c *pgxListenConn) WaitForNotification(ctx context.Context) error {
	_, err := c.conn.Conn().WaitForNotification(ctx)
	return err
}

func (c *pgxListenConn) Release() {
	c.conn.Release()
}

func (c *pgxListenConn) CloseAndRelease() {
	_ = c.conn.Conn().Close(context.Background())
	c.conn.Release()
}

// Agent is the main worker loop that claims and executes projection jobs.
type Agent struct {
	cfg      *Config
	id       uuid.UUID
	client   *Client
	store    *jobs.Store
	pool     *pgxpool.Pool
	cache    *DataCache
	warmPool *engine.WarmPool

	acquireListen    func(ctx context.Context) (listenConn, error)
	listenRetryDelay time.Duration

	activeJobs atomic.Int32
	wg         sync.WaitGroup
}

// NewAgent creates a worker agent from the given configuration.
func NewAgent(cfg *Config, pool *pgxpool.Pool) *Agent {
	var store *jobs.Store
	if pool != nil {
		store = jobs.NewStore(pool)
	}
	var warmPool *engine.WarmPool
	if cfg.WarmWorkers && cfg.EngineBinary != "" {
		maxIdle := cfg.Capacity
		if maxIdle < 1 {
			maxIdle = 1
		}
		warmPool = engine.NewWarmPool(cfg.EngineBinary, maxIdle)
	}
	return &Agent{
		cfg:      cfg,
		id:       uuid.NewSHA1(uuid.NameSpaceURL, []byte("rips-worker://"+cfg.WorkerName)),
		client:   NewClient(cfg.ServerURL, cfg.APIKey),
		store:    store,
		pool:     pool,
		cache:    NewDataCache(cfg.CacheDir),
		warmPool: warmPool,
	}
}

// Run starts the worker agent. It blocks until ctx is cancelled.
func (a *Agent) Run(ctx context.Context) error {
	// Register with server
	if err := a.register(); err != nil {
		return err
	}

	// Start heartbeat
	go a.heartbeatLoop(ctx)

	// Start LISTEN for instant wakeup
	notifyCh := make(chan struct{}, 1)
	go a.listenLoop(ctx, notifyCh)

	// Main claim loop
	pollInterval := time.Duration(a.cfg.PollInterval) * time.Second
	if pollInterval <= 0 {
		pollInterval = 5 * time.Second
	}
	ticker := time.NewTicker(pollInterval)
	defer ticker.Stop()

	slog.Info("worker agent started",
		"worker_id", a.id,
		"name", a.cfg.WorkerName,
		"capacity", a.cfg.Capacity,
		"engine", a.cfg.EngineBinary,
	)

	a.tryClaimJobs(ctx)

	for {
		select {
		case <-ctx.Done():
			slog.Info("worker shutting down, waiting for running jobs")
			a.wg.Wait()
			if a.warmPool != nil {
				a.warmPool.Close()
			}
			a.deregister()
			slog.Info("worker stopped")
			return nil

		case <-notifyCh:
			a.tryClaimJobs(ctx)

		case <-ticker.C:
			a.tryClaimJobs(ctx)
		}
	}
}

// register registers the worker with the server.
func (a *Agent) register() error {
	hostname, _ := runtimeHostname()
	gpuInfo := probeGPU(a.cfg.EngineBinary)
	engineBuild := probeEngineBuild(a.cfg.EngineBinary)
	worker := &jobs.Worker{
		ID:          a.id,
		Name:        a.cfg.WorkerName,
		Hostname:    strPtr(hostname),
		OS:          strPtr(runtime.GOOS),
		Arch:        strPtr(runtime.GOARCH),
		Capacity:    a.cfg.Capacity,
		Version:     strPtr(Version),
		GpuInfo:     gpuInfo,
		EngineBuild: engineBuild,
	}

	// Register via HTTP (the coordinator writes to PostgreSQL); avoid a
	// duplicate direct DB write on the same worker row.
	if err := a.client.Register(worker); err != nil {
		return err
	}

	slog.Info("registered with server", "worker_id", a.id)
	return nil
}

// deregister marks the worker as offline.
func (a *Agent) deregister() {
	if a.pool == nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	_, err := a.pool.Exec(ctx,
		"UPDATE workers SET status = 'offline' WHERE id = $1", a.id,
	)
	if err != nil {
		slog.Warn("failed to deregister", "error", err)
	}
}

// tryClaimJobs attempts to claim jobs via POST /api/internal/jobs/claim up to available capacity.
func (a *Agent) tryClaimJobs(ctx context.Context) {
	for {
		if ctx.Err() != nil {
			return
		}
		active := int(a.activeJobs.Load())
		if active >= a.cfg.Capacity {
			return
		}

		job, err := a.client.ClaimJob(ctx, a.id)
		if err != nil {
			if ctx.Err() == nil {
				slog.Error("claim job failed", "error", err)
			}
			return
		}
		if job == nil {
			return // no jobs available (or coordinator in local mode)
		}

		a.activeJobs.Add(1)
		a.wg.Add(1)

		slog.Info("claimed job", "job_id", job.ID, "active", a.activeJobs.Load())

		go func(j *jobs.Job) {
			defer a.wg.Done()
			defer a.activeJobs.Add(-1)
			executeJobWithPool(ctx, a.client, a.cache, a.cfg.EngineBinary, a.warmPool, j)
		}(job)
	}
}

// heartbeatLoop sends periodic heartbeats to the server.
func (a *Agent) heartbeatLoop(ctx context.Context) {
	interval := time.Duration(a.cfg.HeartbeatInterval) * time.Second
	if interval <= 0 {
		interval = 15 * time.Second
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			active := int(a.activeJobs.Load())
			// HTTP heartbeat updates PostgreSQL via the coordinator; fall back
			// to direct DB heartbeat only if the HTTP call fails.
			if err := a.client.Heartbeat(a.id, active); err != nil {
				slog.Warn("heartbeat failed (HTTP)", "error", err)
				if a.store != nil {
					if dbErr := a.store.HeartbeatWorker(ctx, a.id, active); dbErr != nil {
						slog.Warn("heartbeat failed (DB)", "error", dbErr)
					}
				}
			}
		}
	}
}

// listenLoop subscribes to PostgreSQL LISTEN/NOTIFY for instant job wakeup,
// reconnecting pool.Acquire + LISTEN job_queued whenever the connection drops.
func (a *Agent) listenLoop(ctx context.Context, notifyCh chan<- struct{}) {
	acquire := a.acquireListen
	if acquire == nil {
		if a.pool == nil {
			return
		}
		acquire = func(ctx context.Context) (listenConn, error) {
			c, err := a.pool.Acquire(ctx)
			if err != nil {
				return nil, err
			}
			return &pgxListenConn{conn: c}, nil
		}
	}

	retryDelay := a.listenRetryDelay
	if retryDelay <= 0 {
		retryDelay = time.Second
	}
	sleepRetry := func() bool {
		timer := time.NewTimer(retryDelay)
		defer timer.Stop()
		select {
		case <-ctx.Done():
			return false
		case <-timer.C:
			return true
		}
	}

	for {
		if ctx.Err() != nil {
			return
		}

		conn, err := acquire(ctx)
		if err != nil {
			if ctx.Err() != nil {
				return
			}
			slog.Warn("failed to acquire connection for LISTEN, retrying", "error", err)
			if !sleepRetry() {
				return
			}
			continue
		}

		if err := conn.ExecListen(ctx); err != nil {
			conn.CloseAndRelease()
			if ctx.Err() != nil {
				return
			}
			slog.Warn("LISTEN failed, reconnecting", "error", err)
			if !sleepRetry() {
				return
			}
			continue
		}

		slog.Info("listening for job_queued notifications")
		// Trigger a catch-up claim check on (re)connect so jobs queued during
		// a disconnect window are picked up without waiting for the poll ticker.
		select {
		case notifyCh <- struct{}{}:
		default:
		}

		for {
			err := conn.WaitForNotification(ctx)
			if err != nil {
				if ctx.Err() != nil {
					conn.Release()
					return
				}
				conn.CloseAndRelease()
				slog.Warn("LISTEN error, reconnecting", "error", err)
				break
			}

			// Non-blocking signal to the main loop
			select {
			case notifyCh <- struct{}{}:
			default:
			}
		}

		if !sleepRetry() {
			return
		}
	}
}

func runtimeHostname() (string, error) {
	return os.Hostname()
}

func strPtr(s string) *string {
	if s == "" {
		return nil
	}
	return &s
}
