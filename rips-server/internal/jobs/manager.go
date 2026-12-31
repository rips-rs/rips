package jobs

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/prune"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

type ledgerAggregator interface {
	AggregateRun(ctx context.Context, runID uuid.UUID, projDate, runName, owner string) (string, error)
}

type managerStore interface {
	CreateJob(ctx context.Context, req *CreateJobRequest, parentID *uuid.UUID, runSetID *uuid.UUID) (*Job, error)
	CreateJobWithCatalog(ctx context.Context, req *CreateJobRequest, parentID *uuid.UUID, runSetID *uuid.UUID, catalogVersion string) (*Job, error)
	GetJob(ctx context.Context, id uuid.UUID) (*Job, error)
	UpdateJobStatus(ctx context.Context, id uuid.UUID, status Status) error
	UpdateJobProgress(ctx context.Context, id uuid.UUID, phase string, blocksCompleted, policiesCompleted int) error
	SetJobPID(ctx context.Context, id uuid.UUID, pid int) error
	SetJobTotals(ctx context.Context, id uuid.UUID, blocksTotal, policiesTotal int) error
	CancelJob(ctx context.Context, id uuid.UUID) (bool, error)
	IsJobCancelled(ctx context.Context, id uuid.UUID) (bool, error)
	NotifyJobQueued(ctx context.Context, jobID uuid.UUID) error
	UpdateAggregationStatus(ctx context.Context, id uuid.UUID, status string, errMsg string) error
	CreateRunSetTx(ctx context.Context, name, owner string, reqs []*CreateJobRequest) (*RunSet, []*Job, error)
	CreateRunSetTxWithCatalog(ctx context.Context, name, owner string, reqs []*CreateJobRequest, catalogVersion string) (*RunSet, []*Job, error)
	GetRunSet(ctx context.Context, id uuid.UUID) (*RunSet, error)
	CancelRunSetJobsWithIDs(ctx context.Context, runSetID uuid.UUID) (cancelledIDs []uuid.UUID, skipped int, err error)
	ClaimLocalJob(ctx context.Context) (*Job, error)
	ClaimJob(ctx context.Context, workerID uuid.UUID) (*Job, error)
	MarkStaleRunningJobs(ctx context.Context) (int64, error)
	MarkStaleQueuedJobs(ctx context.Context) (int64, error)
	ListControlAttempts(ctx context.Context, jobID uuid.UUID) ([]JobControlAttempt, error)
	FinalizeJob(ctx context.Context, req FinalizeJobRequest) (FinalizeOutcome, *Job, error)
}

// Manager orchestrates job lifecycle: creation, queuing, execution, and cancellation.
// In local/hybrid mode, it runs an embedded worker pool.
// In remote mode, it only creates jobs and relies on external workers.
type Manager struct {
	store            managerStore
	runner           *engine.Runner
	engineBinary     string // path to rips-engine for verify-manifest (falls back to runner.EngineBinary)
	verifyManifestFn func(ctx context.Context, runsDir, manifestPath, expectedRunID string) (*engine.ManifestAssurance, error)
	outputDir        string
	pool             *WorkerPool // nil in remote-only mode
	broker           *sse.Broker
	aggregator       ledgerAggregator // nil if ClickHouse aggregation is disabled
	pruner           *prune.Pruner    // nil if auto-prune is disabled or CH unreachable
	autoPruneKeep    int              // 0 = auto-prune disabled
	ResultCache      *ResultCache     // in-flight block-month results for live dashboards

	catalogVersionMu sync.RWMutex
	catalogVersion   string                            // frozen onto newly submitted jobs; defaults to engine.CurrentControlCatalogVersion
	trustedCatalogs  map[string]*engine.ControlCatalog // authoritative definitions loaded from rips-engine inspect

	startedRunIDsMu sync.Mutex
	startedRunIDs   map[uuid.UUID]string

	aggWG sync.WaitGroup

	// errWriter writes error events to ClickHouse for observability.
	// Set via SetErrorWriter after construction; nil-safe (no-op when nil).
	// Not concurrency-safe to replace after the manager loop starts.
	errWriter *ledger.ErrorWriter

	// onRunChanged is invoked whenever a job completes or auto-prune deletes
	// runs so the web layer can invalidate its cached catalog snapshot.
	onRunChanged func()

	// acceptsRemoteWorkers controls whether enqueue notifies remote workers
	// via pg_notify and whether ClaimJob requests succeed. False in
	// worker_mode=local — the local pool has exclusive ownership of every
	// job, eliminating the dual-pickup race where a remote worker's
	// engine failure (e.g. environmental) surfaces as a spurious "Run
	// failed" UI flash for a job the local pool is running successfully.
	acceptsRemoteWorkers bool

	// Deferred run_failed events keyed by job_id. See HandleRemoteCompletion
	// for the why: a run_failed for a job that has shown progress is held
	// briefly before being applied. If a run_completed arrives in the
	// deferral window, the failure is cancelled — eliminating the race
	// where an engine-emitted run_completed and a worker-synthesized or
	// late-engine run_failed arrive in indeterminate order.
	pendingFailuresMu sync.Mutex
	pendingFailures   map[uuid.UUID]*pendingFailure

	// Optional test override for failureDeferralWindow.
	deferralWindowOverride time.Duration

	// Active local runner cancel functions keyed by job_id, derived from
	// executeJob's worker context so cancelling a job kills only the engine
	// subprocess without cancelling post-exit database writes.
	activeCancelsMu sync.Mutex
	activeCancels   map[uuid.UUID]context.CancelFunc

	// Guards maybeAutoPrune so concurrent job completions do not launch
	// overlapping prune sweeps.
	autoPruneRunning atomic.Bool
}

type pendingFailure struct {
	attemptID           *uuid.UUID
	claimedByCompletion bool
	cancelCh            chan struct{} // closed by cancelDeferredFailure or replacement under pendingFailuresMu
	doneCh              chan struct{} // closed by the owning waiter once finalErr is set
	cancelErr           error         // written under pendingFailuresMu before closing cancelCh
	finalErr            error         // written by owning waiter before closing doneCh
	source              string        // captured at scheduling time; passed to finalizeFailure when timer fires
}

func (m *Manager) deferralWindow() time.Duration {
	if m.deferralWindowOverride > 0 {
		return m.deferralWindowOverride
	}
	return failureDeferralWindow
}

// NewManager creates a Manager that ties together the store, engine runner,
// worker pool, and SSE broker. Set concurrency to 0 to disable local workers
// (remote-only mode).
// SetAggregator attaches a ledger aggregator that will be triggered after
// each successful job completion. Pass nil to disable aggregation.
func (m *Manager) SetAggregator(a *ledger.Aggregator) {
	if a == nil {
		m.aggregator = nil
		return
	}
	m.aggregator = a
}

// SetControlCatalogVersion overrides the control catalog version frozen onto
// newly submitted jobs (used in rolling-upgrade / REQ-502 version-freeze tests).
// Defaults to engine.CurrentControlCatalogVersion when unset or empty.
func (m *Manager) SetControlCatalogVersion(version string) {
	m.catalogVersionMu.Lock()
	m.catalogVersion = strings.TrimSpace(version)
	m.catalogVersionMu.Unlock()
}

// SetControlCatalog registers an authoritative control catalog loaded from
// `rips-engine inspect` and makes its version active for newly submitted jobs (#847).
func (m *Manager) SetControlCatalog(cat *engine.ControlCatalog) {
	if cat == nil {
		return
	}
	m.catalogVersionMu.Lock()
	if m.trustedCatalogs == nil {
		m.trustedCatalogs = make(map[string]*engine.ControlCatalog)
	}
	m.trustedCatalogs[cat.CatalogVersion] = cat
	m.catalogVersion = strings.TrimSpace(cat.CatalogVersion)
	m.catalogVersionMu.Unlock()
}

// RegisterControlCatalog adds an authoritative catalog definition (e.g. a
// historical version during rolling upgrades) without changing the active version.
func (m *Manager) RegisterControlCatalog(cat *engine.ControlCatalog) {
	if cat == nil {
		return
	}
	m.catalogVersionMu.Lock()
	if m.trustedCatalogs == nil {
		m.trustedCatalogs = make(map[string]*engine.ControlCatalog)
	}
	m.trustedCatalogs[cat.CatalogVersion] = cat
	m.catalogVersionMu.Unlock()
}

func (m *Manager) trustedControlCatalog(version string) *engine.ControlCatalog {
	m.catalogVersionMu.RLock()
	cat := m.trustedCatalogs[strings.TrimSpace(version)]
	m.catalogVersionMu.RUnlock()
	return cat
}

func (m *Manager) recordStartedRunID(jobID uuid.UUID, runID string) {
	runID = strings.TrimSpace(runID)
	if runID == "" {
		return
	}
	m.startedRunIDsMu.Lock()
	if m.startedRunIDs == nil {
		m.startedRunIDs = make(map[uuid.UUID]string)
	}
	m.startedRunIDs[jobID] = runID
	m.startedRunIDsMu.Unlock()
}

func (m *Manager) peekStartedRunID(jobID uuid.UUID) string {
	m.startedRunIDsMu.Lock()
	id := m.startedRunIDs[jobID]
	m.startedRunIDsMu.Unlock()
	return id
}

func (m *Manager) popStartedRunID(jobID uuid.UUID) string {
	m.startedRunIDsMu.Lock()
	id := m.startedRunIDs[jobID]
	delete(m.startedRunIDs, jobID)
	m.startedRunIDsMu.Unlock()
	return id
}

// WaitForAggregations blocks until all launched background aggregation goroutines exit.
func (m *Manager) WaitForAggregations() {
	m.aggWG.Wait()
}

// ControlCatalogVersion returns the active control catalog version frozen onto
// newly submitted jobs (#631 CTL-01).
func (m *Manager) ControlCatalogVersion() string {
	m.catalogVersionMu.RLock()
	v := m.catalogVersion
	m.catalogVersionMu.RUnlock()
	if v == "" {
		return engine.CurrentControlCatalogVersion
	}
	return v
}

// SetAutoPrune enables background pruning after each successful job
// completion. Pass keep > 0 with a non-nil pruner to enable; either
// nil or keep <= 0 disables.
//
// The trigger is the same code path that fires ledger aggregation: a
// run_completed event landing on the manager. The prune runs in a
// goroutine so it never delays the completion response. Errors are
// logged at WARN.
func (m *Manager) SetAutoPrune(p *prune.Pruner, keep int) {
	m.pruner = p
	m.autoPruneKeep = keep
}

// SetErrorWriter attaches the ErrorWriter used to capture run and system errors
// to ClickHouse. Call before the manager loop starts; not concurrency-safe
// after that. Follows the same pattern as SetAggregator.
func (m *Manager) SetErrorWriter(w *ledger.ErrorWriter) {
	m.errWriter = w
}

// SetOnRunChanged registers a callback invoked after job completion or
// auto-prune deletion so catalog caches can be invalidated immediately.
func (m *Manager) SetOnRunChanged(fn func()) {
	m.onRunChanged = fn
}

// SetOutputDir configures the base output directory where uploaded remote run
// artifacts ({run_id}.json, {run_id}_panic.json, {run_id}_trace/) live when no
// local Runner is attached.
func (m *Manager) SetOutputDir(dir string) {
	m.outputDir = dir
}

// SetEngineBinary configures the rips-engine executable used to invoke
// `verify-manifest` when no local Runner is attached (e.g. remote-only mode).
func (m *Manager) SetEngineBinary(bin string) {
	m.engineBinary = strings.TrimSpace(bin)
}

func (m *Manager) engineBinaryPath() string {
	if m.engineBinary != "" {
		return m.engineBinary
	}
	if m.runner != nil {
		return strings.TrimSpace(m.runner.EngineBinary)
	}
	return ""
}

func (m *Manager) readManifestAssurance(ctx context.Context, manifestPath, expectedRunID string) (*engine.ManifestAssurance, error) {
	if m.verifyManifestFn != nil {
		return m.verifyManifestFn(ctx, m.runsOutputDir(), manifestPath, expectedRunID)
	}
	return engine.ReadManifestAssurance(ctx, m.engineBinaryPath(), m.runsOutputDir(), manifestPath, expectedRunID)
}

func (m *Manager) runsOutputDir() string {
	if m.outputDir != "" {
		return filepath.Join(m.outputDir, "runs")
	}
	if m.runner != nil && m.runner.OutputDir != "" {
		return filepath.Join(m.runner.OutputDir, "runs")
	}
	return ""
}

// IsJobCancelled reports whether jobID has been marked cancelled in the store.
func (m *Manager) IsJobCancelled(ctx context.Context, jobID uuid.UUID) (bool, error) {
	if m.store == nil {
		return false, nil
	}
	return m.store.IsJobCancelled(ctx, jobID)
}

func (m *Manager) notifyRunChanged() {
	if m.onRunChanged != nil {
		m.onRunChanged()
	}
}

func NewManager(store *Store, runner *engine.Runner, concurrency int, broker *sse.Broker, acceptsRemoteWorkers bool) *Manager {
	var ms managerStore
	if store != nil {
		ms = store
	}
	m := &Manager{
		store:                ms,
		runner:               runner,
		broker:               broker,
		ResultCache:          NewResultCache(),
		pendingFailures:      make(map[uuid.UUID]*pendingFailure),
		activeCancels:        make(map[uuid.UUID]context.CancelFunc),
		acceptsRemoteWorkers: acceptsRemoteWorkers,
	}

	if concurrency > 0 {
		m.pool = NewWorkerPool(concurrency, m.claimLocalJob, m.executeJob)
	}
	return m
}

func (m *Manager) claimLocalJob(ctx context.Context) (*Job, error) {
	if m.store == nil {
		return nil, nil
	}
	return m.store.ClaimLocalJob(ctx)
}

// ClaimRemoteJob claims the next queued job for a remote worker when remote
// workers are accepted (remote or hybrid mode), returning (nil, nil) in local
// mode or when no job is queued.
func (m *Manager) ClaimRemoteJob(ctx context.Context, workerID uuid.UUID) (*Job, error) {
	if !m.acceptsRemoteWorkers || m.store == nil {
		return nil, nil
	}
	return m.store.ClaimJob(ctx, workerID)
}

// SweepStartupJobs marks stale running jobs and pre-boot queued jobs as failed
// prior to starting the local WorkerPool.
func (m *Manager) SweepStartupJobs(ctx context.Context) (staleRunning, staleQueued int64, err error) {
	if m.store == nil {
		return 0, 0, nil
	}
	staleRunning, err = m.store.MarkStaleRunningJobs(ctx)
	if err != nil {
		return staleRunning, 0, err
	}
	staleQueued, err = m.store.MarkStaleQueuedJobs(ctx)
	return staleRunning, staleQueued, err
}

// AcceptsRemoteWorkers reports whether remote-worker claim requests
// should be honored. Read by the /api/internal/jobs/claim handler so
// claims are rejected with 204 in worker_mode=local — preventing the
// dual-pickup race where the local pool and a remote worker both run
// the same job.
func (m *Manager) AcceptsRemoteWorkers() bool {
	return m.acceptsRemoteWorkers
}

// failureDeferralWindow is how long a run_failed event for an
// active-with-progress job waits before being applied. The window must
// be long enough to cover the typical engine→worker→server delivery
// gap between an in-flight run_completed and a follow-up run_failed
// (worker stdout pipe + tokio runtime drop + cmd.Wait + HTTP POST + JSON
// parse on the server).
//
// Empirically observed gaps on this cluster have been ~1 s for a 1.7 s
// run; 500 ms left the deferral expiring before the run_completed
// arrived. 3 s gives generous headroom — the trade-off is that *real*
// failures take 3 s longer to surface in the UI (invisible at this
// scale), in exchange for never showing a spurious "Run failed" flash.
const failureDeferralWindow = 3 * time.Second

// Start launches the worker pool (if configured).
func (m *Manager) Start(ctx context.Context) {
	if m.pool != nil {
		m.pool.Start(ctx)
	}
}

// Stop drains the worker pool and waits for running jobs.
func (m *Manager) Stop() {
	if m.pool != nil {
		m.pool.Stop()
	}
}

// Enqueue creates a top-level job (no parent) and dispatches it. Most
// callers use this — form submissions, API submissions, the dashboard.
func (m *Manager) Enqueue(ctx context.Context, req *CreateJobRequest) (*Job, error) {
	return m.enqueueInternal(ctx, req, nil)
}

// EnqueueChild creates a sensitivity child job forked from an existing
// parent. The parent ID is persisted on the jobs table so the parent's
// detail page can group its children.
func (m *Manager) EnqueueChild(ctx context.Context, req *CreateJobRequest, parentID uuid.UUID) (*Job, error) {
	return m.enqueueInternal(ctx, req, &parentID)
}

// enqueueInternal is the shared implementation behind Enqueue and
// EnqueueChild. The only thing that differs between top-level and child
// jobs is the parentID passed to the store.
func (m *Manager) enqueueInternal(ctx context.Context, req *CreateJobRequest, parentID *uuid.UUID) (*Job, error) {
	req.NormalizeTracestore()
	// CreateJobWithCatalog inserts directly in StatusQueued with the active
	// control_catalog_version frozen at submission time (#631 CTL-01 REQ-102).
	job, err := m.store.CreateJobWithCatalog(ctx, req, parentID, nil, m.ControlCatalogVersion())
	if err != nil {
		return nil, fmt.Errorf("create job: %w", err)
	}

	// Notify remote workers via PostgreSQL LISTEN/NOTIFY — but only when
	// the manager actually accepts remote work. In worker_mode=local the
	// local pool owns every job and a notify here would let any
	// registered remote worker race the local pool to claim the same row.
	if m.acceptsRemoteWorkers {
		if err := m.store.NotifyJobQueued(ctx, job.ID); err != nil {
			slog.Warn("failed to notify job_queued", "job_id", job.ID, "error", err)
		}
	}

	// Wake the embedded local worker pool to claim from PostgreSQL.
	if m.pool != nil {
		m.pool.Nudge()
	}

	return job, nil
}

// EnqueueRunSet creates a run-set and dispatches every child job. It inserts
// the run_sets row and N child jobs in a single store transaction, then —
// after commit — fires pg_notify and wakes the local worker pool for each
// child. Notify and pool dispatch happen outside the txn so a stuck channel
// or unreachable LISTEN client cannot hold a DB connection open. A failed
// notify on one child does not abort the rest; the affected child is still
// claimable via the polling fallback.
func (m *Manager) EnqueueRunSet(ctx context.Context, name, owner string,
	reqs []*CreateJobRequest,
) (*RunSet, []*Job, error) {
	for _, req := range reqs {
		req.NormalizeTracestore()
	}
	rs, jobsOut, err := m.store.CreateRunSetTxWithCatalog(ctx, name, owner, reqs, m.ControlCatalogVersion())
	if err != nil {
		return nil, nil, fmt.Errorf("create run-set: %w", err)
	}

	if m.acceptsRemoteWorkers && len(jobsOut) > 0 {
		// One pg_notify wakes idle remote workers, which loop tryClaimJobs up
		// to capacity; notifying per child job issues N redundant round-trips.
		if err := m.store.NotifyJobQueued(ctx, jobsOut[0].ID); err != nil {
			slog.Warn("failed to notify job_queued", "job_id", jobsOut[0].ID, "error", err)
		}
	}
	if m.pool != nil && len(jobsOut) > 0 {
		m.pool.Nudge()
	}

	return rs, jobsOut, nil
}

// CancelRunSet cancels every non-terminal child job (pending, queued, or
// running) in a run-set after verifying caller ownership. Returns the count of
// cancelled and skipped (already terminal) jobs. Returns ErrForbidden when the
// caller does not own the run-set; a wrapped pgx.ErrNoRows when the run-set
// does not exist.
//
// For active local workers, each cancelled child's derived runner context is
// cancelled immediately (sending process-group SIGTERM via cmd.Cancel with a
// 10s WaitDelay). Remote workers detect cancelled_at via the 409 response on
// their next progress POST.
func (m *Manager) CancelRunSet(ctx context.Context, runSetID uuid.UUID, callerOwner string) (cancelled, skipped int, err error) {
	rs, err := m.store.GetRunSet(ctx, runSetID)
	if err != nil {
		return 0, 0, err // caller maps pgx.ErrNoRows → 404
	}
	if rs.Owner != callerOwner {
		return 0, 0, ErrForbidden // caller maps → 403
	}

	cancelledIDs, skipped, err := m.store.CancelRunSetJobsWithIDs(ctx, runSetID)
	if err != nil {
		return 0, 0, fmt.Errorf("cancel run-set jobs: %w", err)
	}
	for _, jobID := range cancelledIDs {
		m.finishCancelSideEffects(jobID, nil)
	}
	return len(cancelledIDs), skipped, nil
}

// Cancel marks a non-terminal job (pending, queued, or running) as cancelled.
// Active local jobs have their derived runner context cancelled immediately
// (triggering process-group SIGTERM via cmd.Cancel); remote workers detect
// cancellation via the 409 response on progress POSTs.
func (m *Manager) Cancel(ctx context.Context, jobID uuid.UUID) error {
	job, err := m.store.GetJob(ctx, jobID)
	if err != nil {
		return fmt.Errorf("get job: %w", err)
	}

	if job.Status != StatusPending && job.Status != StatusQueued && job.Status != StatusRunning {
		return fmt.Errorf("job is not active (status: %s)", job.Status)
	}

	updated, err := m.store.CancelJob(ctx, jobID)
	if err != nil {
		return fmt.Errorf("set cancelled: %w", err)
	}
	if !updated {
		return fmt.Errorf("job is no longer active")
	}

	m.finishCancelSideEffects(jobID, job.PID)
	return nil
}

func (m *Manager) registerActiveCancel(jobID uuid.UUID, cancel context.CancelFunc) {
	m.activeCancelsMu.Lock()
	if m.activeCancels == nil {
		m.activeCancels = make(map[uuid.UUID]context.CancelFunc)
	}
	m.activeCancels[jobID] = cancel
	m.activeCancelsMu.Unlock()
}

func (m *Manager) clearActiveCancel(jobID uuid.UUID) {
	m.activeCancelsMu.Lock()
	delete(m.activeCancels, jobID)
	m.activeCancelsMu.Unlock()
}

func (m *Manager) cancelActiveJob(jobID uuid.UUID) bool {
	m.activeCancelsMu.Lock()
	cancel, ok := m.activeCancels[jobID]
	m.activeCancelsMu.Unlock()
	if ok && cancel != nil {
		cancel()
		return true
	}
	return false
}

func (m *Manager) finishCancelSideEffects(jobID uuid.UUID, pid *int) {
	m.cancelDeferredFailure(jobID, nil, ErrJobCancelled)
	m.ResultCache.Evict(jobID.String())
	if m.cancelActiveJob(jobID) {
		slog.Info("cancelling job (local runner)", "job_id", jobID)
	} else if pid != nil && *pid != 0 {
		slog.Info("cancelling job (local pid fallback)", "job_id", jobID, "pid", *pid)
		if err := engine.Kill(*pid); err != nil && !errors.Is(err, os.ErrProcessDone) {
			slog.Warn("kill process failed", "job_id", jobID, "error", err)
		}
	} else {
		slog.Info("cancelling job", "job_id", jobID)
	}
	if m.broker != nil {
		m.broker.PublishComplete(jobID.String(), sse.NewEvent("cancelled", map[string]any{
			"status": "cancelled",
		}))
	}
}

// HandleRemoteProgress processes a batch of progress events from a remote worker
// without an explicit attempt ID (delegating to HandleRemoteProgressForAttempt).
func (m *Manager) HandleRemoteProgress(ctx context.Context, jobID uuid.UUID, events []*engine.ProgressEvent) error {
	return m.HandleRemoteProgressForAttempt(ctx, jobID, nil, events)
}

// HandleRemoteProgressForAttempt processes a batch of progress events scoped
// to attemptID (when non-nil). Returns ErrJobCancelled if cancelled,
// ErrStaleAttempt if attemptID does not match the job's active/finalized
// attempt, or a persistence error so callers can respond with HTTP 503 (#848).
func (m *Manager) HandleRemoteProgressForAttempt(ctx context.Context, jobID uuid.UUID, attemptID *uuid.UUID, events []*engine.ProgressEvent) error {
	hasTerminal := false
	for _, ev := range events {
		if ev == nil {
			continue
		}
		if hasTerminal {
			return ErrInvalidProgressBatch
		}
		if ev.Type == engine.EventRunCompleted || ev.Type == engine.EventRunFailed {
			hasTerminal = true
		}
	}
	if m.store != nil {
		if attemptID == nil || *attemptID == uuid.Nil {
			return ErrStaleAttempt
		}
		cur, err := m.store.GetJob(ctx, jobID)
		if err != nil {
			return err
		}
		if isCancelledJob(cur) {
			m.cancelDeferredFailure(jobID, nil, ErrJobCancelled)
			return ErrJobCancelled
		}
		if cur.Status == StatusCompleted || cur.Status == StatusFailed {
			if !hasTerminal || cur.FinalizedAttemptID == nil || *cur.FinalizedAttemptID != *attemptID {
				return ErrStaleAttempt
			}
			for _, ev := range events {
				if ev == nil || (ev.Type != engine.EventRunCompleted && ev.Type != engine.EventRunFailed) {
					continue
				}
				if err := m.HandleRemoteCompletionForAttempt(ctx, jobID, attemptID, ev); err != nil {
					return err
				}
			}
			return nil
		}
		if cur.Status != StatusRunning || cur.ActiveAttemptID == nil || *cur.ActiveAttemptID != *attemptID {
			return ErrStaleAttempt
		}
	}

	// Coalesce intermediate phase / block_progress DB writes within a single
	// remote batch so only the latest progress update hits PostgreSQL, while
	// still caching every block_month_result/direction_change and publishing
	// every event to SSE subscribers.
	lastProgressIdx := -1
	for i, ev := range events {
		if ev != nil && (ev.Type == engine.EventPhase || ev.Type == engine.EventBlockProgress) {
			lastProgressIdx = i
		}
	}
	for i, ev := range events {
		if ev == nil {
			continue
		}
		switch ev.Type {
		case engine.EventRunCompleted, engine.EventRunFailed:
			if err := m.HandleRemoteCompletionForAttempt(ctx, jobID, attemptID, ev); err != nil {
				return err
			}
		case engine.EventPhase, engine.EventBlockProgress:
			if i == lastProgressIdx {
				m.handleEvent(ctx, jobID, ev)
			} else if m.broker != nil {
				m.broker.Publish(jobID.String(), sse.NewEvent(string(ev.Type), ev))
			}
		default:
			m.handleEvent(ctx, jobID, ev)
		}
	}
	return nil
}

// HandleRemoteCompletion processes a terminal event from a remote worker without
// an explicit attempt ID (delegating to HandleRemoteCompletionForAttempt).
func (m *Manager) HandleRemoteCompletion(ctx context.Context, jobID uuid.UUID, ev *engine.ProgressEvent) error {
	return m.HandleRemoteCompletionForAttempt(ctx, jobID, nil, ev)
}

// HandleRemoteCompletionForAttempt processes a terminal event scoped to
// attemptID. Matching duplicate retries return nil (idempotent); cancelled or
// stale/reaped attempts return ErrJobCancelled or ErrStaleAttempt; DB failures
// return the error so the worker can retry (#848).
func (m *Manager) HandleRemoteCompletionForAttempt(ctx context.Context, jobID uuid.UUID, attemptID *uuid.UUID, ev *engine.ProgressEvent) error {
	if ev == nil {
		return nil
	}
	var cur *Job
	if m.store != nil {
		if attemptID == nil || *attemptID == uuid.Nil {
			return ErrStaleAttempt
		}
		var err error
		cur, err = m.store.GetJob(ctx, jobID)
		if err != nil {
			return err
		}
		if isCancelledJob(cur) {
			m.cancelDeferredFailure(jobID, nil, ErrJobCancelled)
			slog.Info("ignoring terminal event for cancelled job",
				"job_id", jobID, "event_type", ev.Type)
			return ErrJobCancelled
		}
		if cur.Status != StatusCompleted && cur.Status != StatusFailed {
			if cur.Status != StatusRunning || cur.ActiveAttemptID == nil || *cur.ActiveAttemptID != *attemptID {
				slog.Info("ignoring terminal event for non-active attempt",
					"job_id", jobID, "status", cur.Status, "attempt_id", *attemptID, "active_attempt_id", cur.ActiveAttemptID, "event_type", ev.Type)
				return ErrStaleAttempt
			}
		}
	}

	switch ev.Type {
	case engine.EventRunCompleted:
		// If already finalized, let FinalizeJob decide duplicate vs stale without
		// touching any active attempt's deferred failure timer.
		if cur != nil && (cur.Status == StatusCompleted || cur.Status == StatusFailed) {
			out, err := m.finalizeCompletion(ctx, jobID, cur, attemptID, "", ev)
			if err != nil {
				return err
			}
			return mapFinalizeErr(out)
		}
		// Claim any pending failure deferral for THIS attempt so the timer does
		// not race ahead, while withholding acknowledgement until completion
		// actually commits (or propagating completion's error to the waiter).
		m.claimDeferredFailure(jobID, attemptID)
		out, err := m.finalizeCompletion(ctx, jobID, cur, attemptID, "", ev)
		if err != nil {
			m.cancelDeferredFailure(jobID, attemptID, err)
			return err
		}
		mappedErr := mapFinalizeErr(out)
		if errors.Is(mappedErr, ErrJobCancelled) {
			m.cancelDeferredFailure(jobID, nil, ErrJobCancelled)
		} else {
			m.cancelDeferredFailure(jobID, attemptID, mappedErr)
		}
		return mappedErr

	case engine.EventRunFailed:
		// Already finalized (completed, failed, or reaped): delegate to FinalizeJob
		// so matching duplicates return nil and stale/conflicting attempts return
		// ErrStaleAttempt instead of being deferred.
		if cur != nil && (cur.Status == StatusCompleted || cur.Status == StatusFailed) {
			out, err := m.finalizeFailure(ctx, jobID, cur, attemptID, ev, ledger.RunErrSrcWorkerDispatch, nil, false)
			if err != nil {
				return err
			}
			return mapFinalizeErr(out)
		}
		if jobRecordShowedProgress(cur) {
			return m.deferAndFinalizeFailure(ctx, jobID, attemptID, ev, ledger.RunErrSrcWorkerDispatch)
		}
		out, err := m.finalizeFailure(ctx, jobID, cur, attemptID, ev, ledger.RunErrSrcEngineRunFailed, nil, false)
		if err != nil {
			return err
		}
		return mapFinalizeErr(out)
	}
	return nil
}

func mapFinalizeErr(out FinalizeOutcome) error {
	switch out {
	case FinalizeIgnoredCancelled:
		return ErrJobCancelled
	case FinalizeStaleAttempt:
		return ErrStaleAttempt
	default:
		return nil
	}
}

func (m *Manager) resolveCompletionAssurance(ctx context.Context, job *Job, jobID uuid.UUID, expectedRunID string, ev *engine.ProgressEvent) (engine.AssuranceDecision, *JobControlAttempt) {
	var frozenVer string
	var runCfg json.RawMessage
	if job != nil {
		if job.ControlCatalogVersion != nil {
			frozenVer = strings.TrimSpace(*job.ControlCatalogVersion)
		}
		runCfg = job.RunConfig
		if expectedRunID == "" && (job.Status == StatusRunning || job.Status == StatusQueued) && job.RunID != nil && *job.RunID != uuid.Nil {
			expectedRunID = job.RunID.String()
		}
	}
	var decision engine.AssuranceDecision
	var ma *engine.ManifestAssurance
	var runIDStr string
	if ev == nil {
		decision = engine.AssuranceDecision{
			ResultQuality:     engine.ResultQualityIncomplete,
			PublicationStatus: engine.PublicationBlocked,
			Reason:            "missing run_completed terminal event",
		}
		runIDStr = expectedRunID
	} else {
		runIDStr = ev.RunID
		var maErr error
		if strings.TrimSpace(ev.RunID) != "" {
			ma, maErr = m.readManifestAssurance(ctx, ev.ManifestPath, ev.RunID)
		}
		decision = engine.VerifyCompletionAssurance(engine.AssuranceVerificationInput{
			EventRunID:              ev.RunID,
			ExpectedRunID:           expectedRunID,
			EventStatus:             ev.Status,
			EventResultQuality:      ev.ResultQuality,
			EventPublication:        ev.PublicationStatus,
			EventTotalPolicies:      ev.TotalPolicies,
			EventSuccessfulPolicies: ev.SuccessfulPolicies,
			FailedPolicies:          ev.FailedPolicies,
			EventBlocksProcessed:    ev.BlocksProcessed,
			EventTotalTransactions:  ev.TotalTransactions,
			FrozenCatalogVersion:    frozenVer,
			TrustedCatalog:          m.trustedControlCatalog(frozenVer),
			RunConfigRaw:            runCfg,
			Manifest:                ma,
			ManifestErr:             maErr,
		})
	}
	return decision, m.buildControlAttempt(jobID, frozenVer, runIDStr, decision, ma)
}

func (m *Manager) resolveFailureAssurance(ctx context.Context, jobID uuid.UUID, frozenVer *string, runIDStr, manifestPath string) (string, string, string, *JobControlAttempt) {
	var fver string
	if frozenVer != nil {
		fver = strings.TrimSpace(*frozenVer)
	}
	var ma *engine.ManifestAssurance
	var reason string
	attachReport := false
	attachRollup := false
	if strings.TrimSpace(runIDStr) != "" {
		var err error
		ma, err = m.readManifestAssurance(ctx, manifestPath, runIDStr)
		if err != nil {
			reason = fmt.Sprintf("failure manifest unavailable or invalid: %v", err)
		} else {
			attachRollup = ma.DiagnosticRollup != nil
			if ma.ControlReport != nil {
				if fver == "" {
					reason = "missing frozen control_catalog_version on job"
				} else if ma.ControlReport.CatalogVersion != fver {
					reason = fmt.Sprintf("failure manifest catalog_version %q does not match frozen version %q", ma.ControlReport.CatalogVersion, fver)
				} else if trusted := m.trustedControlCatalog(fver); trusted == nil {
					reason = fmt.Sprintf("trusted control catalog metadata unavailable for version %q", fver)
				} else if err := trusted.Validate(); err != nil {
					reason = fmt.Sprintf("invalid trusted control catalog metadata: %v", err)
				} else if trusted.CatalogVersion != fver {
					reason = fmt.Sprintf("trusted control catalog version %q does not match frozen version %q", trusted.CatalogVersion, fver)
				} else if ma.ControlReport.CatalogHash == "" || ma.ControlReport.CatalogHash != trusted.CatalogHash {
					reason = fmt.Sprintf("failure manifest catalog_hash %q does not match trusted hash %q for version %q", ma.ControlReport.CatalogHash, trusted.CatalogHash, fver)
				} else {
					attachReport = true
				}
			}
		}
	}
	rq := engine.ResultQualityFailed
	if ma != nil && (ma.ResultQuality == engine.ResultQualityFailed || ma.ResultQuality == engine.ResultQualityIncomplete) {
		rq = ma.ResultQuality
	}
	decision := engine.AssuranceDecision{
		ResultQuality:     rq,
		PublicationStatus: engine.PublicationBlocked,
		Reason:            reason,
		AttachReport:      attachReport,
		AttachRollup:      attachRollup,
	}
	return rq, engine.PublicationBlocked, reason, m.buildControlAttempt(jobID, fver, runIDStr, decision, ma)
}

func (m *Manager) buildControlAttempt(jobID uuid.UUID, frozenVer, runIDStr string, decision engine.AssuranceDecision, ma *engine.ManifestAssurance) *JobControlAttempt {
	catVer := frozenVer
	if catVer == "" {
		catVer = m.ControlCatalogVersion()
	}
	var runUUID *uuid.UUID
	if parsed := parseRunIDOrZero(runIDStr); parsed != uuid.Nil {
		runUUID = &parsed
	}
	var catHash *string
	repRaw, rollRaw := json.RawMessage(`{}`), json.RawMessage(`{}`)
	if ma != nil {
		if decision.AttachReport && ma.ControlReport != nil {
			if ma.ControlReport.CatalogHash != "" {
				catHash = nilIfEmpty(ma.ControlReport.CatalogHash)
			}
			if len(ma.ControlReportRaw) > 0 {
				repRaw = ma.ControlReportRaw
			}
		}
		if decision.AttachRollup && len(ma.DiagnosticRollupRaw) > 0 {
			rollRaw = ma.DiagnosticRollupRaw
		}
	}
	return &JobControlAttempt{
		JobID: jobID, RunID: runUUID, ControlCatalogVersion: catVer, ControlCatalogHash: catHash,
		ResultQuality: decision.ResultQuality, PublicationStatus: decision.PublicationStatus,
		AssuranceReason: nilIfEmpty(decision.Reason),
		ControlReport:   repRaw, DiagnosticRollup: rollRaw,
	}
}

// finalizeCompletion writes the resolved completion state through the shared
// atomic transactional finalizer used by both remote and local execution paths (#847, #848).
func (m *Manager) finalizeCompletion(ctx context.Context, jobID uuid.UUID, preloadedJob *Job, attemptID *uuid.UUID, startedRunID string, ev *engine.ProgressEvent) (FinalizeOutcome, error) {
	jobIDStr := jobID.String()
	trackedStart := m.peekStartedRunID(jobID)
	expectedRunID := strings.TrimSpace(startedRunID)
	if expectedRunID == "" {
		expectedRunID = trackedStart
	}

	job := preloadedJob
	if job == nil && m.store != nil {
		var jobErr error
		job, jobErr = m.store.GetJob(ctx, jobID)
		if jobErr != nil {
			slog.Error("failed to load job for completion; blocking aggregation", "job_id", jobID, "error", jobErr)
			return FinalizeStaleAttempt, jobErr
		}
	}
	if isCancelledJob(job) {
		m.ResultCache.Evict(jobIDStr)
		return FinalizeIgnoredCancelled, nil
	}

	decision, att := m.resolveCompletionAssurance(ctx, job, jobID, expectedRunID, ev)
	rq, ps, reason := decision.ResultQuality, decision.PublicationStatus, decision.Reason

	var evRunID, manifestPath string
	var succPol, failPol int
	var totalTx, elapsedMs int64
	if ev != nil {
		evRunID, manifestPath = ev.RunID, ev.ManifestPath
		succPol, failPol = ev.SuccessfulPolicies, ev.FailedPolicies
		totalTx, elapsedMs = ev.TotalTransactions, ev.ElapsedMs
	} else {
		evRunID = expectedRunID
	}

	var updatedJob *Job
	if m.store != nil {
		var out FinalizeOutcome
		var err error
		out, updatedJob, err = m.store.FinalizeJob(ctx, FinalizeJobRequest{
			JobID:             jobID,
			AttemptID:         attemptID,
			TargetStatus:      StatusCompleted,
			RunID:             evRunID,
			Successful:        succPol,
			Failed:            failPol,
			Transactions:      totalTx,
			ElapsedMs:         elapsedMs,
			ManifestPath:      manifestPath,
			ResultQuality:     rq,
			PublicationStatus: ps,
			AssuranceReason:   reason,
			ControlAttempt:    att,
		})
		if err != nil {
			slog.Error("failed to finalize job completion; skipping SSE and aggregation", "job_id", jobID, "error", err)
			return FinalizeStaleAttempt, err
		}
		m.popStartedRunID(jobID)
		switch out {
		case FinalizeIgnoredCancelled:
			m.ResultCache.Evict(jobIDStr)
			return FinalizeIgnoredCancelled, nil
		case FinalizeDuplicate:
			return FinalizeDuplicate, nil
		case FinalizeStaleAttempt:
			return FinalizeStaleAttempt, nil
		}
	} else {
		m.popStartedRunID(jobID)
		if job != nil {
			jobSnap := *job
			jobSnap.Status = StatusCompleted
			if parsed := parseRunIDOrZero(evRunID); parsed != uuid.Nil {
				jobSnap.RunID = &parsed
			}
			rqCopy, psCopy := rq, ps
			jobSnap.ResultQuality = &rqCopy
			jobSnap.PublicationStatus = &psCopy
			jobSnap.AssuranceReason = nilIfEmpty(reason)
			updatedJob = &jobSnap
		}
	}

	// Only dispatch aggregation, cache invalidation, pruning, and SSE AFTER commit (#848).
	if updatedJob != nil {
		m.maybeAggregate(ctx, jobID, evRunID, updatedJob)
	}

	m.notifyRunChanged()
	m.maybeAutoPrune(jobID)
	m.ResultCache.Evict(jobIDStr)
	if m.broker != nil {
		if ev != nil {
			evOut := *ev
			evOut.ResultQuality = rq
			evOut.PublicationStatus = ps
			m.broker.Publish(jobIDStr, sse.NewEvent("run_completed", &evOut))
		}
		payload := map[string]any{
			"status":             "completed",
			"result_quality":     rq,
			"publication_status": ps,
		}
		if reason != "" {
			payload["assurance_reason"] = reason
		}
		m.broker.PublishComplete(jobIDStr, sse.NewEvent("completed", payload))
	}
	return FinalizeApplied, nil
}

func panicDetailsJSON(pi *engine.PanicInfo) string {
	if pi == nil {
		return "{}"
	}
	fields := make(map[string]any, 2)
	if pi.Location != "" {
		fields["location"] = pi.Location
	}
	if pi.Backtrace != nil && *pi.Backtrace != "" {
		fields["backtrace"] = *pi.Backtrace
	}
	return ledger.RunErrorDetails(fields)
}

// finalizeFailure atomically persists a failed job transition and its control
// evidence, and only emits telemetry/SSE after commit (#848).
func (m *Manager) finalizeFailure(
	ctx context.Context,
	jobID uuid.UUID,
	preloadedJob *Job,
	attemptID *uuid.UUID,
	ev *engine.ProgressEvent,
	source string,
	localResult *engine.RunResult,
	isValidationErr bool,
) (FinalizeOutcome, error) {
	jobIDStr := jobID.String()
	job := preloadedJob
	if job == nil && m.store != nil {
		var jobErr error
		job, jobErr = m.store.GetJob(ctx, jobID)
		if jobErr != nil {
			slog.Error("failed to load job for failure finalization", "job_id", jobID, "error", jobErr)
			return FinalizeStaleAttempt, jobErr
		}
	}
	if isCancelledJob(job) {
		m.ResultCache.Evict(jobIDStr)
		return FinalizeIgnoredCancelled, nil
	}

	var pi *engine.PanicInfo
	runsDir := m.runsOutputDir()
	peekedRemotePanic := false
	if localResult != nil {
		pi = localResult.PanicInfo
	} else if runsDir != "" {
		var piErr error
		pi, piErr = engine.PeekPanicFile(runsDir, jobIDStr)
		if piErr != nil {
			slog.Warn("remote panic file read failed", "job_id", jobID, "error", piErr)
		} else if pi != nil {
			peekedRemotePanic = true
		}
	}

	errMsg := ""
	runIDStr := ""
	manifestPath := ""
	var elapsedMs int64
	if ev != nil {
		errMsg = ev.Error
		runIDStr = ev.RunID
		manifestPath = ev.ManifestPath
		elapsedMs = ev.ElapsedMs
	}
	if localResult == nil {
		if panicSummary := engine.FormatPanicError(pi); panicSummary != "" {
			if errMsg == "" || strings.HasPrefix(errMsg, "engine exited with code ") {
				errMsg = panicSummary
			} else if !strings.Contains(errMsg, pi.Message) {
				errMsg = panicSummary + " (" + errMsg + ")"
			}
		}
	}

	var frozenVer *string
	if job != nil {
		frozenVer = job.ControlCatalogVersion
	}
	rq, ps, reason, att := m.resolveFailureAssurance(ctx, jobID, frozenVer, runIDStr, manifestPath)

	if m.store != nil {
		out, _, err := m.store.FinalizeJob(ctx, FinalizeJobRequest{
			JobID:             jobID,
			AttemptID:         attemptID,
			TargetStatus:      StatusFailed,
			RunID:             runIDStr,
			ElapsedMs:         elapsedMs,
			ErrorMessage:      errMsg,
			ResultQuality:     rq,
			PublicationStatus: ps,
			AssuranceReason:   reason,
			ControlAttempt:    att,
		})
		if err != nil {
			slog.Error("failed to finalize job failure; skipping SSE and error rows", "job_id", jobID, "error", err)
			return FinalizeStaleAttempt, err
		}
		m.popStartedRunID(jobID)
		if out != FinalizeApplied {
			if out == FinalizeIgnoredCancelled {
				m.ResultCache.Evict(jobIDStr)
				if peekedRemotePanic {
					_, _ = engine.ReadPanicFile(runsDir, jobIDStr)
				}
			} else if out == FinalizeDuplicate && peekedRemotePanic {
				_, _ = engine.ReadPanicFile(runsDir, jobIDStr)
			}
			return out, nil
		}
	} else {
		m.popStartedRunID(jobID)
	}

	if peekedRemotePanic {
		// Delete remote panic file only after the failure commit succeeded so a
		// transient DB error retry still captures the panic details.
		_, _ = engine.ReadPanicFile(runsDir, jobIDStr)
	}

	runID := parseRunIDOrZero(runIDStr)
	if localResult != nil {
		m.recordLocalFailureErrors(ctx, jobID, runID, localResult, errMsg, isValidationErr)
	} else {
		workerID := ""
		if job != nil && job.WorkerID != nil {
			workerID = job.WorkerID.String()
		}
		if runID == uuid.Nil && job != nil && job.RunID != nil {
			runID = *job.RunID
		}

		// REQ-009, REQ-012: write run_errors when the job showed progress, or
		// system_errors for pre-projection failures (matching local executeJob).
		if jobRecordShowedProgress(job) {
			rowRunID := runID
			if rowRunID == uuid.Nil {
				rowRunID = jobID
			}
			m.errWriter.WriteRunError(ctx, ledger.RunErrorRow{
				RunID:      rowRunID,
				JobID:      jobID,
				OccurredAt: time.Now().UTC(),
				Source:     source,
				Phase:      ledger.RunErrPhaseInProjection,
				Severity:   ledger.SeverityCritical,
				Message:    errMsg,
				Details:    "{}",
				WorkerID:   workerID,
			})
		} else {
			severity := ledger.SeverityError
			if pi != nil {
				severity = ledger.SeverityCritical
			}
			m.errWriter.WriteSystemError(ctx, ledger.SystemErrorRow{
				OccurredAt: time.Now().UTC(),
				Source:     ledger.SysErrSrcPreValidation,
				Severity:   severity,
				Message:    errMsg,
				Details:    "{}",
				Component:  ledger.CompJobs,
			})
		}

		if pi != nil {
			panicRunID := parseRunIDOrZero(pi.RunID)
			if panicRunID == uuid.Nil {
				panicRunID = runID
			}
			if panicRunID == uuid.Nil {
				panicRunID = jobID
			}
			m.errWriter.WriteRunError(ctx, ledger.RunErrorRow{
				RunID:      panicRunID,
				JobID:      jobID,
				OccurredAt: parsePanicTime(pi.OccurredAt),
				Source:     ledger.RunErrSrcEnginePanic,
				Phase:      ledger.RunErrPhasePostRun,
				Severity:   ledger.SeverityCritical,
				Message:    pi.Message,
				Details:    panicDetailsJSON(pi),
				WorkerID:   workerID,
			})
		}
	}

	m.ResultCache.Evict(jobIDStr)
	if m.broker != nil {
		if localResult == nil && ev != nil {
			evOut := *ev
			evOut.Error = errMsg
			m.broker.Publish(jobIDStr, sse.NewEvent("run_failed", &evOut))
		}
		m.broker.PublishComplete(jobIDStr, sse.NewEvent("failed", map[string]any{
			"status":             "failed",
			"error":              errMsg,
			"result_quality":     rq,
			"publication_status": ps,
		}))
	}
	return FinalizeApplied, nil
}

// deferAndFinalizeFailure holds a run_failed event for `deferralWindow()` so an
// in-flight run_completed for the same attempt can win the race, then executes
// finalizeFailure synchronously and returns its outcome/error to the caller so
// transient DB failures trigger HTTP 503 worker retries instead of being lost (#848).
func (m *Manager) deferAndFinalizeFailure(ctx context.Context, jobID uuid.UUID, attemptID *uuid.UUID, ev *engine.ProgressEvent, source string) error {
	evCopy := *ev // capture by value — caller's pointer may be reused
	var attCopy *uuid.UUID
	if attemptID != nil {
		v := *attemptID
		attCopy = &v
	}

	m.pendingFailuresMu.Lock()
	if existing, ok := m.pendingFailures[jobID]; ok {
		if existing.attemptID != nil && attCopy != nil && *existing.attemptID == *attCopy {
			m.pendingFailuresMu.Unlock()
			select {
			case <-existing.doneCh:
				return existing.finalErr
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		delete(m.pendingFailures, jobID)
		existing.cancelErr = ErrStaleAttempt
		close(existing.cancelCh)
	}

	entry := &pendingFailure{
		attemptID: attCopy,
		cancelCh:  make(chan struct{}),
		doneCh:    make(chan struct{}),
		source:    source,
	}
	m.pendingFailures[jobID] = entry
	m.pendingFailuresMu.Unlock()

	window := m.deferralWindow()
	slog.Info("deferring run_failed; awaiting potential run_completed",
		"job_id", jobID, "window_ms", window.Milliseconds(),
		"error", evCopy.Error)

	timer := time.NewTimer(window)
	defer timer.Stop()

	select {
	case <-entry.cancelCh:
		entry.finalErr = entry.cancelErr
		close(entry.doneCh)
		return entry.cancelErr
	case <-ctx.Done():
		m.pendingFailuresMu.Lock()
		cur, ok := m.pendingFailures[jobID]
		if ok && cur == entry {
			delete(m.pendingFailures, jobID)
		}
		m.pendingFailuresMu.Unlock()
		entry.finalErr = ctx.Err()
		close(entry.doneCh)
		return ctx.Err()
	case <-timer.C:
		m.pendingFailuresMu.Lock()
		cur, ok := m.pendingFailures[jobID]
		stillPending := ok && cur == entry
		claimed := stillPending && cur.claimedByCompletion
		if stillPending && !claimed {
			delete(m.pendingFailures, jobID)
		}
		m.pendingFailuresMu.Unlock()
		if !stillPending {
			<-entry.cancelCh
			entry.finalErr = entry.cancelErr
			close(entry.doneCh)
			return entry.cancelErr
		}
		if claimed {
			select {
			case <-entry.cancelCh:
				entry.finalErr = entry.cancelErr
				close(entry.doneCh)
				return entry.cancelErr
			case <-ctx.Done():
				m.pendingFailuresMu.Lock()
				cur2, ok2 := m.pendingFailures[jobID]
				if ok2 && cur2 == entry {
					delete(m.pendingFailures, jobID)
				}
				m.pendingFailuresMu.Unlock()
				entry.finalErr = ctx.Err()
				close(entry.doneCh)
				return ctx.Err()
			}
		}
		slog.Info("applying deferred run_failed (no run_completed arrived)",
			"job_id", jobID, "error", evCopy.Error)
		out, err := m.finalizeFailure(ctx, jobID, nil, attCopy, &evCopy, source, nil, false)
		resErr := err
		if resErr == nil {
			resErr = mapFinalizeErr(out)
		}
		entry.finalErr = resErr
		close(entry.doneCh)
		return resErr
	}
}

// claimDeferredFailure marks a pending failure wait as claimed by an in-flight
// run_completed for the same attempt so expiry waits for the commit outcome
// instead of racing ahead or acknowledging success before commit (#848).
func (m *Manager) claimDeferredFailure(jobID uuid.UUID, attemptID *uuid.UUID) {
	m.pendingFailuresMu.Lock()
	pending, ok := m.pendingFailures[jobID]
	if ok && (attemptID == nil || pending.attemptID == nil || *pending.attemptID == *attemptID) {
		pending.claimedByCompletion = true
	}
	m.pendingFailuresMu.Unlock()
}

// cancelDeferredFailure stops a pending failure wait when attemptID matches
// (or unconditionally when attemptID is nil or the pending failure carries no attemptID).
func (m *Manager) cancelDeferredFailure(jobID uuid.UUID, attemptID *uuid.UUID, cancelErr error) {
	m.pendingFailuresMu.Lock()
	pending, ok := m.pendingFailures[jobID]
	if ok && attemptID != nil && pending.attemptID != nil && *pending.attemptID != *attemptID {
		m.pendingFailuresMu.Unlock()
		return
	}
	if ok {
		delete(m.pendingFailures, jobID)
		pending.cancelErr = cancelErr
		close(pending.cancelCh)
	}
	m.pendingFailuresMu.Unlock()
	if ok {
		slog.Info("cancelled deferred run_failed", "job_id", jobID, "err", cancelErr)
	}
}

func isCancelledJob(job *Job) bool {
	return job != nil && (job.Status == StatusCancelled || job.CancelledAt != nil)
}

func jobRecordShowedProgress(job *Job) bool {
	if job == nil {
		return false
	}
	if job.BlocksTotal != nil && *job.BlocksTotal > 0 {
		return true
	}
	if job.PoliciesTotal != nil && *job.PoliciesTotal > 0 {
		return true
	}
	return false
}

// jobShowedProgress reports whether the engine had advanced past
// initialization for the given job. Uses the run_started totals
// (blocks_total / policies_total — populated by EventRunStarted
// before any actual block work runs) rather than blocks_completed.
// On fast runs the per-block progress events can arrive batched
// AFTER the terminal event, so blocks_completed stays at 0 even
// though the engine processed thousands of policies. Totals are the
// reliable "engine got past startup" signal.
func jobShowedProgress(ctx context.Context, store interface {
	GetJob(context.Context, uuid.UUID) (*Job, error)
}, jobID uuid.UUID) bool {
	if store == nil {
		return false
	}
	job, err := store.GetJob(ctx, jobID)
	if err != nil {
		return false
	}
	return jobRecordShowedProgress(job)
}

// executeJob is the WorkFunc called by local workers for an already-claimed
// job (status = 'running', worker_id = NULL). It runs the full engine
// lifecycle via the shared engine.JobExecution module without re-setting
// status = 'running'.
func (m *Manager) executeJob(ctx context.Context, job *Job) {
	if job == nil {
		return
	}
	jobID := job.ID
	jobIDStr := jobID.String()
	defer m.ResultCache.Evict(jobIDStr)
	logger := slog.With("job_id", jobID)

	if job.CancelledAt != nil || job.Status == StatusCancelled {
		logger.Info("skipping already-cancelled job")
		return
	}

	// Derive a child runner context so Manager.Cancel / CancelRunSet can kill
	// only the subprocess while keeping executeJob's ctx alive for post-exit
	// database writes. Register before checking IsJobCancelled so no cancel can
	// race into the gap between ClaimLocalJob and subprocess start.
	runCtx, cancelRun := context.WithCancel(ctx)
	m.registerActiveCancel(jobID, cancelRun)
	defer func() {
		m.clearActiveCancel(jobID)
		cancelRun()
	}()

	sink := &localJobSink{
		mgr:    m,
		job:    job,
		logger: logger,
	}
	je := &engine.JobExecution{
		JobID:     jobIDStr,
		RawConfig: job.RunConfig,
		Runner:    m.runner,
		IsCancelled: func(checkCtx context.Context) bool {
			cancelled, err := m.store.IsJobCancelled(checkCtx, jobID)
			if err != nil {
				logger.Error("failed to check job cancellation status", "error", err)
				return false
			}
			return cancelled
		},
		Logger: logger,
	}
	je.Execute(ctx, runCtx, sink)
}

// localJobSink adapts engine.ProgressSink to local coordinator execution
// (*jobs.Store persistence, SSE broker updates, aggregation, and error writer).
type localJobSink struct {
	mgr    *Manager
	job    *Job
	logger *slog.Logger
}

func (s *localJobSink) OnStart(ctx context.Context, pid int) {
	if pidErr := s.mgr.store.SetJobPID(ctx, s.job.ID, pid); pidErr != nil {
		s.logger.Warn("failed to set job pid", "pid", pid, "error", pidErr)
	}
}

func (s *localJobSink) OnEvent(ctx context.Context, ev *engine.ProgressEvent) {
	s.mgr.handleEvent(ctx, s.job.ID, ev)
}

func (s *localJobSink) BeforeFinalize(_ context.Context, _ *engine.ExecutionOutcome) error {
	return nil
}

func (s *localJobSink) OnComplete(ctx context.Context, outcome *engine.ExecutionOutcome) {
	var ev *engine.ProgressEvent
	if outcome.FinalEvent != nil && outcome.FinalEvent.Type == engine.EventRunCompleted {
		ev = outcome.FinalEvent
	}
	if _, err := s.mgr.finalizeCompletion(ctx, s.job.ID, s.job, s.job.ActiveAttemptID, outcome.StartedRunID, ev); err != nil {
		s.logger.Error("failed to finalize local job completion", "error", err)
	}
	s.logger.Info("job execution complete", "exit_status", outcome.ExitStatus)
}

func (s *localJobSink) OnCancel(ctx context.Context, outcome *engine.ExecutionOutcome) {
	jobID := s.job.ID
	jobIDStr := jobID.String()
	if outcome.PreStartCancelled {
		s.logger.Info("job cancelled before runner start")
		s.mgr.ResultCache.Evict(jobIDStr)
		return
	}
	if _, cancelErr := s.mgr.store.CancelJob(ctx, jobID); cancelErr != nil {
		s.logger.Error("failed to persist cancelled job status", "error", cancelErr)
	}
	s.mgr.ResultCache.Evict(jobIDStr)
	if s.mgr.broker != nil {
		s.mgr.broker.PublishComplete(jobIDStr, sse.NewEvent("cancelled", map[string]any{
			"status": "cancelled",
		}))
	}
	s.logger.Info("job execution cancelled")
}

func (s *localJobSink) OnFail(ctx context.Context, outcome *engine.ExecutionOutcome) {
	if outcome.RunErr != nil {
		s.logger.Error("engine runner error", "error", outcome.RunErr)
	}
	failRunID := outcome.StartedRunID
	manifestPath := ""
	if outcome.FinalEvent != nil {
		if failRunID == "" {
			failRunID = outcome.FinalEvent.RunID
		}
		manifestPath = outcome.FinalEvent.ManifestPath
	}
	failEv := &engine.ProgressEvent{
		Type:         engine.EventRunFailed,
		RunID:        failRunID,
		ManifestPath: manifestPath,
		Error:        outcome.ErrorMessage,
		ElapsedMs:    outcome.ElapsedMs,
	}
	if _, err := s.mgr.finalizeFailure(ctx, s.job.ID, s.job, s.job.ActiveAttemptID, failEv, ledger.RunErrSrcEngineRunFailed, outcome.Result, outcome.IsValidationError); err != nil {
		s.logger.Error("failed to finalize local job failure", "error", err)
	}
	s.logger.Info("job execution complete", "exit_status", outcome.ExitStatus)
}

// recordLocalFailureErrors persists run_errors / system_errors (and always an
// engine_panic row whenever result.PanicInfo != nil) for a local failure,
// matching remote applyFailure's telemetry semantics.
func (m *Manager) recordLocalFailureErrors(
	ctx context.Context,
	jobID uuid.UUID,
	startedRunID uuid.UUID,
	result *engine.RunResult,
	errMsg string,
	isValidation bool,
) {
	runID := uuid.Nil
	if result != nil && result.FinalEvent != nil {
		runID = parseRunIDOrZero(result.FinalEvent.RunID)
	}
	if runID == uuid.Nil {
		runID = startedRunID
	}
	var job *Job
	if m.store != nil {
		job, _ = m.store.GetJob(ctx, jobID)
	}
	if runID == uuid.Nil && job != nil && job.RunID != nil {
		runID = *job.RunID
	}

	var pi *engine.PanicInfo
	if result != nil {
		pi = result.PanicInfo
	}

	// REQ-011, REQ-019, REQ-020: write error rows depending on whether the
	// engine showed any progress before failing.
	if jobRecordShowedProgress(job) {
		runErrSource := ledger.RunErrSrcEngineRunFailed
		severity := ledger.SeverityCritical
		if isValidation {
			runErrSource = ledger.RunErrSrcEngineValidation
			severity = ledger.SeverityError
		}
		rowRunID := runID
		if rowRunID == uuid.Nil {
			rowRunID = jobID
		}
		m.errWriter.WriteRunError(ctx, ledger.RunErrorRow{
			RunID:      rowRunID,
			JobID:      jobID,
			OccurredAt: time.Now().UTC(),
			Source:     runErrSource,
			Phase:      ledger.RunErrPhasePostRun,
			Severity:   severity,
			Message:    errMsg,
			Details:    "{}",
		})
	} else {
		severity := ledger.SeverityCritical
		if isValidation && pi == nil {
			severity = ledger.SeverityError
		}
		m.errWriter.WriteSystemError(ctx, ledger.SystemErrorRow{
			OccurredAt: time.Now().UTC(),
			Source:     ledger.SysErrSrcPreValidation,
			Severity:   severity,
			Message:    errMsg,
			Details:    "{}",
			Component:  ledger.CompJobs,
		})
	}

	// Always persist an engine_panic row when a structured panic file was
	// captured, even if the engine panicked before emitting progress
	// (matching remote applyFailure).
	if pi != nil {
		panicRunID := parseRunIDOrZero(pi.RunID)
		if panicRunID == uuid.Nil {
			panicRunID = runID
		}
		if panicRunID == uuid.Nil {
			panicRunID = jobID
		}
		m.errWriter.WriteRunError(ctx, ledger.RunErrorRow{
			RunID:      panicRunID,
			JobID:      jobID,
			OccurredAt: parsePanicTime(pi.OccurredAt),
			Source:     ledger.RunErrSrcEnginePanic,
			Phase:      ledger.RunErrPhasePostRun,
			Severity:   ledger.SeverityCritical,
			Message:    pi.Message,
			Details:    panicDetailsJSON(pi),
		})
	}
}

// handleEvent processes a single progress event from the engine,
// updating the DB and publishing to SSE subscribers.
func (m *Manager) handleEvent(ctx context.Context, jobID uuid.UUID, ev *engine.ProgressEvent) {
	jobIDStr := jobID.String()

	// Update database
	switch ev.Type {
	case engine.EventRunStarted:
		m.recordStartedRunID(jobID, ev.RunID)
		if m.store != nil {
			_ = m.store.SetJobTotals(ctx, jobID, ev.TotalBlocks, ev.TotalPolicies)
		}

	case engine.EventPhase:
		if m.store != nil {
			_ = m.store.UpdateJobProgress(ctx, jobID, ev.Phase, 0, 0)
		}

	case engine.EventBlockProgress:
		if m.store != nil {
			_ = m.store.UpdateJobProgress(ctx, jobID, "projection",
				ev.BlocksCompleted, ev.PoliciesCompleted,
			)
		}

	case engine.EventValidationError:
		slog.Warn("engine validation error", "job_id", jobID, "message", ev.Message)
		// REQ-010: write run_errors for in-projection validation errors (unless cancelled).
		if m.store != nil {
			if job, err := m.store.GetJob(ctx, jobID); err == nil && job != nil && !isCancelledJob(job) && jobRecordShowedProgress(job) {
				valRunID := parseRunIDOrZero(ev.RunID)
				if valRunID == uuid.Nil && job.RunID != nil {
					valRunID = *job.RunID
				}
				if valRunID == uuid.Nil {
					valRunID = jobID
				}
				workerID := ""
				if job.WorkerID != nil {
					workerID = job.WorkerID.String()
				}
				m.errWriter.WriteRunError(ctx, ledger.RunErrorRow{
					RunID:      valRunID,
					JobID:      jobID,
					OccurredAt: time.Now().UTC(),
					Source:     ledger.RunErrSrcEngineValidation,
					Phase:      ledger.RunErrPhaseInProjection,
					Severity:   ledger.SeverityError,
					Message:    ev.Message,
					Details:    "{}",
					WorkerID:   workerID,
				})
			}
		}

	case engine.EventPolicyError:
		slog.Warn("engine policy error", "job_id", jobID,
			"policy_id", ev.PolicyID, "block_id", ev.BlockID, "error", ev.Error,
		)

	case engine.EventBlockMonthResult:
		m.ResultCache.Store(jobIDStr, ev)

	case engine.EventDirectionChange:
		m.ResultCache.StoreDirectionChange(jobIDStr, ev)
		month := uint32(0)
		if ev.Month != nil {
			month = *ev.Month
		}
		pc := 0.0
		if ev.PercentageChange != nil {
			pc = *ev.PercentageChange
		}
		slog.Info("direction change",
			"job_id", jobID, "kind", ev.Kind, "block_id", ev.BlockID,
			"month", month, "percentage_change", pc, "detail", ev.Detail,
		)
	}

	// Suppress raw terminal events here so unverified quality/publication values
	// never reach SSE subscribers ahead of finalizeCompletion / applyFailure (#847).
	if m.broker != nil && ev.Type != engine.EventRunCompleted && ev.Type != engine.EventRunFailed {
		sseEventName := string(ev.Type)
		m.broker.Publish(jobIDStr, sse.NewEvent(sseEventName, ev))
	}
}

// maybeAutoPrune fires the background prune sweep if auto-prune is
// enabled. Best-effort: errors are logged and never affect the
// triggering job. Always runs in a fresh goroutine — it must not delay
// the completion-event response.
func (m *Manager) maybeAutoPrune(triggeringJobID uuid.UUID) {
	if m.pruner == nil || m.autoPruneKeep <= 0 {
		return
	}
	if !m.autoPruneRunning.CompareAndSwap(false, true) {
		return
	}
	go func() {
		defer m.autoPruneRunning.Store(false)
		m.runAutoPrune(triggeringJobID)
	}()
}

func (m *Manager) runAutoPrune(triggeringJobID uuid.UUID) {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	logger := slog.With("trigger_job_id", triggeringJobID, "keep", m.autoPruneKeep)

	plan, err := m.pruner.Plan(ctx, m.autoPruneKeep)
	if err != nil {
		logger.Warn("auto-prune: plan failed", "error", err)
		return
	}
	if len(plan.Delete) == 0 {
		return
	}
	deleted, err := m.pruner.Execute(ctx, plan)
	if err != nil {
		logger.Warn("auto-prune: execute failed",
			"deleted", deleted,
			"planned", len(plan.Delete),
			"error", err)
		// REQ-024: write system_errors for prune failure.
		m.errWriter.WriteSystemError(ctx, ledger.SystemErrorRow{
			OccurredAt: time.Now().UTC(),
			Source:     ledger.SysErrSrcPrune,
			Severity:   ledger.SeverityWarning,
			Message:    err.Error(),
			Details:    ledger.RunErrorDetails(map[string]any{"deleted": deleted, "planned": len(plan.Delete), "trigger": triggeringJobID}),
			Component:  ledger.CompPrune,
		})
		return
	}
	if deleted > 0 {
		m.notifyRunChanged()
	}
	logger.Info("auto-prune: executed",
		"kept", len(plan.Keep),
		"deleted", deleted)
}

// maybeAggregate starts async ClickHouse → PostgreSQL books-of-record ETL only
// when `job.PublicationStatus` is `eligible` or `eligible_with_disclosures` (#631 CTL-03).
func (m *Manager) maybeAggregate(ctx context.Context, jobID uuid.UUID, runIDStr string, job *Job) {
	if m.aggregator == nil || runIDStr == "" || job == nil {
		return
	}
	runUUID, err := uuid.Parse(runIDStr)
	if err != nil {
		slog.Warn("invalid run_id for aggregation", "job_id", jobID, "run_id", runIDStr)
		return
	}
	if job.Status != StatusCompleted || job.RunID == nil || *job.RunID != runUUID {
		slog.Warn("skipping aggregation for incomplete or mismatched job/run", "job_id", jobID, "status", job.Status, "run_id", runUUID)
		return
	}
	var pubStatus, resQual, runName, assuranceReason string
	if job.PublicationStatus != nil {
		pubStatus = strings.TrimSpace(*job.PublicationStatus)
	}
	if job.ResultQuality != nil {
		resQual = strings.TrimSpace(*job.ResultQuality)
	}
	if job.AssuranceReason != nil {
		assuranceReason = strings.TrimSpace(*job.AssuranceReason)
	}
	if job.RunName != nil {
		runName = *job.RunName
	}
	coherentQuality := resQual == engine.ResultQualityCompleted || resQual == engine.ResultQualityCompletedWithWarnings
	coherentPub := pubStatus == engine.PublicationEligible || pubStatus == engine.PublicationEligibleWithDisclosures
	if !coherentQuality || !coherentPub {
		aggSt := AggregationBlockedIncomplete
		if pubStatus == engine.PublicationResearchOnly {
			aggSt = AggregationBlockedResearch
		} else if pubStatus == "" {
			pubStatus = engine.PublicationBlocked
		}
		reason := fmt.Sprintf("publication_status is %s (result_quality=%s); barred from books-of-record ETL", pubStatus, resQual)
		if assuranceReason != "" {
			reason = assuranceReason + " (" + reason + ")"
		}
		slog.Info("blocking books-of-record aggregation", "job_id", jobID, "run_id", runUUID, "status", aggSt, "reason", reason)
		if m.store != nil {
			_ = m.store.UpdateAggregationStatus(ctx, jobID, aggSt, reason)
		}
		return
	}
	m.aggWG.Add(1)
	go func() {
		defer m.aggWG.Done()
		m.triggerAggregation(jobID, runUUID, job.ProjectionDate, runName, job.Owner)
	}()
}

// triggerAggregation runs the ClickHouse → PostgreSQL aggregation in the
// background. Failures are recorded on the job but never affect job status.
func (m *Manager) triggerAggregation(jobID, runID uuid.UUID, projDate, runName, owner string) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()

	logger := slog.With("job_id", jobID, "run_id", runID)
	logger.Info("starting ledger aggregation")

	_ = m.store.UpdateAggregationStatus(ctx, jobID, "running", "")

	outcome, err := m.aggregator.AggregateRun(ctx, runID, projDate, runName, owner)
	if err != nil {
		logger.Error("ledger aggregation failed", "error", err)
		_ = m.store.UpdateAggregationStatus(ctx, jobID, "failed", err.Error())
		// REQ-023: write system_errors for aggregation failure.
		m.errWriter.WriteSystemError(ctx, ledger.SystemErrorRow{
			OccurredAt: time.Now().UTC(),
			Source:     ledger.SysErrSrcAggregation,
			Severity:   ledger.SeverityError,
			Message:    err.Error(),
			Details:    ledger.RunErrorDetails(map[string]any{"job_id": jobID, "run_id": runID}),
			Component:  ledger.CompLedger,
		})
		return
	}
	if outcome == "" {
		outcome = ledger.AggregationCompleted
	}

	_ = m.store.UpdateAggregationStatus(ctx, jobID, outcome, "")
	logger.Info("ledger aggregation finished", "status", outcome)
}
