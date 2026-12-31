//! Streaming sender for ClickHouse tracestore inserts.
//!
//! Plan 2 Phase 2a (see `docs/planning/scaling.md`). Replaces the
//! end-of-run pattern of "accumulate all rows in worker RAM, then
//! call `client.insert_*` sequentially" with a per-table mpsc
//! channel + dedicated task. Two immediate effects:
//!
//! 1. **Concurrent inserts across tables.** Each tracestore table
//!    (`policy_monthly_period`, `policy_reserve_breakdown`,
//!    `block_asset_monthly`, `policy_calculation_trace`) gets its own
//!    drainer task. They run in parallel instead of sequentially.
//!
//! 2. **Decouples the engine from CH ack latency.** A `send_*` call
//!    enqueues a batch and returns immediately (subject to channel
//!    capacity). The drainer task awaits CH on its own.
//!
//! The next phase (2b — per-block emission) will use this same
//! abstraction to flush each block's rows as the block completes
//! rather than buffering the whole run. That's where the worker-
//! memory savings land.
//!
//! ## Lifecycle
//!
//! ```ignore
//! let runtime = tokio::runtime::Runtime::new()?;
//! let sender = StreamingSender::new(runtime.handle(), client.clone(), config);
//! sender.send_monthly_periods(rows1)?;
//! sender.send_monthly_periods(rows2)?;
//! // ... more sends ...
//! runtime.block_on(sender.finish())?;  // closes channels, waits for tasks
//! ```
//!
//! Drop without `finish()` will close the channels and let the tasks
//! drain on their own, but the caller won't see any insert errors —
//! always prefer explicit `finish()`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tracing::{info, warn};

use crate::InsuranceCoreError;
use crate::clickhouse_client::{
    ClickhouseBlockAsset, ClickhouseBlockLiability, ClickhouseBlockReserve, ClickhouseClient,
    ClickhouseMonthlyPeriod, ClickhouseReserveComponent, ClickhouseTraceValue,
};

/// Retry policy applied to each batch insert by the drainer tasks.
/// Plan 2 Phase 2c (see `docs/planning/scaling.md`).
///
/// On insert error, the drainer waits `initial_backoff`, retries, and
/// doubles (× `multiplier`) the backoff up to `max_backoff` for each
/// subsequent attempt. After `max_attempts` failures the drainer
/// records the error (surfaced via `finish()`) and continues with the
/// next batch.
///
/// Defaults are tuned for transient CH unavailability (network blip,
/// CH restart): three attempts with 100 ms / 200 ms / 400 ms back-offs
/// totals ~700 ms before giving up on a batch — short enough to not
/// stall the engine for long, long enough to ride out a typical
/// network glitch.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Max attempts including the initial. `1` disables retry.
    pub max_attempts: u32,
    /// Backoff before the first retry (= delay after attempt 1).
    pub initial_backoff: Duration,
    /// Cap on backoff per retry — the doubling stops growing here.
    pub max_backoff: Duration,
    /// Multiplier applied to the backoff each retry.
    pub multiplier: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(5),
            multiplier: 2.0,
        }
    }
}

impl RetryPolicy {
    /// Disable retry entirely — useful in tests where the failure
    /// path should fire immediately.
    pub const fn no_retry() -> Self {
        Self {
            max_attempts: 1,
            initial_backoff: Duration::from_millis(0),
            max_backoff: Duration::from_millis(0),
            multiplier: 1.0,
        }
    }

    /// Apply the multiplier and cap to a single backoff duration.
    fn step(&self, current: Duration) -> Duration {
        let next_ms = (current.as_millis() as f64 * self.multiplier) as u64;
        Duration::from_millis(next_ms.min(self.max_backoff.as_millis() as u64))
    }
}

/// Default per-table row count at which a drainer flushes a coalesced
/// `INSERT` batch to ClickHouse prior to channel EOF (`finish()`).
pub const DEFAULT_FLUSH_ROW_THRESHOLD: usize = 50_000;

/// Configuration for [`StreamingSender`].
#[derive(Debug, Clone, Copy)]
pub struct StreamingConfig {
    /// Bounded mpsc capacity per table channel. Higher values let the
    /// engine outrun the CH server briefly without blocking; lower
    /// values bound peak memory tighter.
    pub channel_capacity: usize,
    /// Which tables to stream. Tables not listed here will return an
    /// error from the corresponding `send_*` call. Lets the caller
    /// avoid spawning a drainer task for a table they don't write.
    pub tables: TableSet,
    /// Per-batch retry policy applied inside each drainer task.
    /// Default: 3 attempts with 100 ms initial backoff, doubling.
    pub retry: RetryPolicy,
    /// Coalescing threshold in rows per table drainer. Incoming monthly
    /// batches are accumulated in memory until `buf.len() >= flush_row_threshold`
    /// (or channel EOF at `finish()`), preventing hundreds of tiny MergeTree
    /// parts per `run_id` partition while bounding worker memory.
    pub flush_row_threshold: usize,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            channel_capacity: 16,
            tables: TableSet::ALL,
            retry: RetryPolicy::default(),
            flush_row_threshold: DEFAULT_FLUSH_ROW_THRESHOLD,
        }
    }
}

/// Bitfield of which CH tables the [`StreamingSender`] writes.
#[derive(Debug, Clone, Copy)]
pub struct TableSet {
    pub monthly_periods: bool,
    pub reserve_components: bool,
    pub block_asset_monthly: bool,
    /// Drives BOTH `block_liability_monthly` and `block_reserve_monthly` — one
    /// logical concept (block liability scalars + dynamic-arity reserves) split
    /// across two physical tables.
    pub block_liability_monthly: bool,
    pub trace_values: bool,
}

impl TableSet {
    pub const ALL: Self = Self {
        monthly_periods: true,
        reserve_components: true,
        block_asset_monthly: true,
        block_liability_monthly: true,
        trace_values: true,
    };
    pub const NONE: Self = Self {
        monthly_periods: false,
        reserve_components: false,
        block_asset_monthly: false,
        block_liability_monthly: false,
        trace_values: false,
    };
}

/// Cloneable subset of [`StreamingSender`] holding only the channel
/// `Sender`s. Pass to ALM event handlers (or anywhere else that needs
/// to enqueue batches) without giving up ownership of the JoinHandles
/// — those stay on the `StreamingSender` so `finish()` can wait for
/// them.
///
/// Channels close when the LAST `Sender` is dropped — so callers must
/// drop all `StreamingHandle` clones (e.g., by dropping the
/// orchestrator that owns the event handlers) BEFORE calling
/// `StreamingSender::finish()`. Otherwise `finish()` will block
/// waiting for drainers that can't see EOF.
#[derive(Clone, Default)]
pub struct StreamingHandle {
    monthly_periods_tx: Option<mpsc::Sender<Vec<ClickhouseMonthlyPeriod>>>,
    reserve_components_tx: Option<mpsc::Sender<Vec<ClickhouseReserveComponent>>>,
    block_asset_monthly_tx: Option<mpsc::Sender<Vec<ClickhouseBlockAsset>>>,
    block_liability_monthly_tx: Option<mpsc::Sender<Vec<ClickhouseBlockLiability>>>,
    block_reserve_monthly_tx: Option<mpsc::Sender<Vec<ClickhouseBlockReserve>>>,
    trace_values_tx: Option<mpsc::Sender<Vec<ClickhouseTraceValue>>>,
}

impl StreamingHandle {
    /// Enqueue a batch for `policy_monthly_period`. Blocks if the
    /// channel is full (back-pressure). Drops empty batches as a
    /// no-op.
    pub fn send_monthly_periods(
        &self,
        rows: Vec<ClickhouseMonthlyPeriod>,
    ) -> Result<(), InsuranceCoreError> {
        debug_assert!(
            Handle::try_current().is_err(),
            "StreamingHandle::send_monthly_periods must not be called inside a Tokio runtime"
        );
        if rows.is_empty() {
            return Ok(());
        }
        match &self.monthly_periods_tx {
            Some(tx) => tx.blocking_send(rows).map_err(send_err),
            None => Err(InsuranceCoreError::Configuration {
                reason: "monthly_periods table not enabled in StreamingSender".into(),
            }),
        }
    }

    pub fn send_reserve_components(
        &self,
        rows: Vec<ClickhouseReserveComponent>,
    ) -> Result<(), InsuranceCoreError> {
        debug_assert!(
            Handle::try_current().is_err(),
            "StreamingHandle::send_reserve_components must not be called inside a Tokio runtime"
        );
        if rows.is_empty() {
            return Ok(());
        }
        match &self.reserve_components_tx {
            Some(tx) => tx.blocking_send(rows).map_err(send_err),
            None => Err(InsuranceCoreError::Configuration {
                reason: "reserve_components table not enabled in StreamingSender".into(),
            }),
        }
    }

    pub fn send_block_asset_monthly(
        &self,
        rows: Vec<ClickhouseBlockAsset>,
    ) -> Result<(), InsuranceCoreError> {
        debug_assert!(
            Handle::try_current().is_err(),
            "StreamingHandle::send_block_asset_monthly must not be called inside a Tokio runtime"
        );
        if rows.is_empty() {
            return Ok(());
        }
        match &self.block_asset_monthly_tx {
            Some(tx) => tx.blocking_send(rows).map_err(send_err),
            None => Err(InsuranceCoreError::Configuration {
                reason: "block_asset_monthly table not enabled in StreamingSender".into(),
            }),
        }
    }

    pub fn send_block_liability_monthly(
        &self,
        rows: Vec<ClickhouseBlockLiability>,
    ) -> Result<(), InsuranceCoreError> {
        debug_assert!(
            Handle::try_current().is_err(),
            "StreamingHandle::send_block_liability_monthly must not be called inside a Tokio runtime"
        );
        if rows.is_empty() {
            return Ok(());
        }
        match &self.block_liability_monthly_tx {
            Some(tx) => tx.blocking_send(rows).map_err(send_err),
            None => Err(InsuranceCoreError::Configuration {
                reason: "block_liability_monthly table not enabled in StreamingSender".into(),
            }),
        }
    }

    pub fn send_block_reserve_monthly(
        &self,
        rows: Vec<ClickhouseBlockReserve>,
    ) -> Result<(), InsuranceCoreError> {
        debug_assert!(
            Handle::try_current().is_err(),
            "StreamingHandle::send_block_reserve_monthly must not be called inside a Tokio runtime"
        );
        if rows.is_empty() {
            return Ok(());
        }
        match &self.block_reserve_monthly_tx {
            Some(tx) => tx.blocking_send(rows).map_err(send_err),
            None => Err(InsuranceCoreError::Configuration {
                reason: "block_reserve_monthly table not enabled in StreamingSender".into(),
            }),
        }
    }

    pub fn send_trace_values(
        &self,
        rows: Vec<ClickhouseTraceValue>,
    ) -> Result<(), InsuranceCoreError> {
        debug_assert!(
            Handle::try_current().is_err(),
            "StreamingHandle::send_trace_values must not be called inside a Tokio runtime"
        );
        if rows.is_empty() {
            return Ok(());
        }
        match &self.trace_values_tx {
            Some(tx) => tx.blocking_send(rows).map_err(send_err),
            None => Err(InsuranceCoreError::Configuration {
                reason: "trace_values table not enabled in StreamingSender".into(),
            }),
        }
    }
}

/// Streaming sender that owns one mpsc channel + one tokio task per
/// configured CH table. See module docs.
pub struct StreamingSender {
    handle: StreamingHandle,
    join_handles: Vec<JoinHandle<Result<(), InsuranceCoreError>>>,
    failed_rows: Arc<AtomicUsize>,
}

impl StreamingSender {
    /// Construct a new sender. Spawns one tokio task per enabled
    /// table. Tasks run on the runtime referred to by `handle`.
    pub fn new<C>(handle: &Handle, client: Arc<C>, cfg: StreamingConfig) -> Self
    where
        C: ClickhouseClient + Send + Sync + 'static,
    {
        let cap = cfg.channel_capacity.max(1);
        let mut join_handles = Vec::new();
        let failed_rows = Arc::new(AtomicUsize::new(0));

        let retry = cfg.retry;
        let threshold = cfg.flush_row_threshold.max(1);

        let monthly_periods_tx = if cfg.tables.monthly_periods {
            let (tx, rx) = mpsc::channel::<Vec<ClickhouseMonthlyPeriod>>(cap);
            let c = client.clone();
            let fr = failed_rows.clone();
            join_handles.push(handle.spawn(drain_monthly_periods(c, rx, retry, threshold, fr)));
            Some(tx)
        } else {
            None
        };

        let reserve_components_tx = if cfg.tables.reserve_components {
            let (tx, rx) = mpsc::channel::<Vec<ClickhouseReserveComponent>>(cap);
            let c = client.clone();
            let fr = failed_rows.clone();
            join_handles.push(handle.spawn(drain_reserve_components(c, rx, retry, threshold, fr)));
            Some(tx)
        } else {
            None
        };

        let block_asset_monthly_tx = if cfg.tables.block_asset_monthly {
            let (tx, rx) = mpsc::channel::<Vec<ClickhouseBlockAsset>>(cap);
            let c = client.clone();
            let fr = failed_rows.clone();
            join_handles.push(handle.spawn(drain_block_asset_monthly(c, rx, retry, threshold, fr)));
            Some(tx)
        } else {
            None
        };

        // One flag (block_liability_monthly) drives both physical tables.
        let (block_liability_monthly_tx, block_reserve_monthly_tx) =
            if cfg.tables.block_liability_monthly {
                let (ltx, lrx) = mpsc::channel::<Vec<ClickhouseBlockLiability>>(cap);
                let cl = client.clone();
                let lfr = failed_rows.clone();
                join_handles.push(handle.spawn(drain_block_liability_monthly(
                    cl, lrx, retry, threshold, lfr,
                )));
                let (rtx, rrx) = mpsc::channel::<Vec<ClickhouseBlockReserve>>(cap);
                let cr = client.clone();
                let rfr = failed_rows.clone();
                join_handles.push(
                    handle.spawn(drain_block_reserve_monthly(cr, rrx, retry, threshold, rfr)),
                );
                (Some(ltx), Some(rtx))
            } else {
                (None, None)
            };

        let trace_values_tx = if cfg.tables.trace_values {
            let (tx, rx) = mpsc::channel::<Vec<ClickhouseTraceValue>>(cap);
            let c = client.clone();
            let fr = failed_rows.clone();
            join_handles.push(handle.spawn(drain_trace_values(c, rx, retry, threshold, fr)));
            Some(tx)
        } else {
            None
        };

        Self {
            handle: StreamingHandle {
                monthly_periods_tx,
                reserve_components_tx,
                block_asset_monthly_tx,
                block_liability_monthly_tx,
                block_reserve_monthly_tx,
                trace_values_tx,
            },
            join_handles,
            failed_rows,
        }
    }

    /// Returns a Cloneable handle that can be passed to event
    /// handlers, threads, or anywhere else that needs to enqueue
    /// batches. Each clone holds independent `Sender`s; channels
    /// close when ALL handles are dropped (plus the sender's own).
    pub fn handle(&self) -> StreamingHandle {
        self.handle.clone()
    }

    /// Enqueue a batch for `policy_monthly_period`. Convenience
    /// passthrough to the internal `StreamingHandle`.
    pub fn send_monthly_periods(
        &self,
        rows: Vec<ClickhouseMonthlyPeriod>,
    ) -> Result<(), InsuranceCoreError> {
        self.handle.send_monthly_periods(rows)
    }

    pub fn send_reserve_components(
        &self,
        rows: Vec<ClickhouseReserveComponent>,
    ) -> Result<(), InsuranceCoreError> {
        self.handle.send_reserve_components(rows)
    }

    pub fn send_block_asset_monthly(
        &self,
        rows: Vec<ClickhouseBlockAsset>,
    ) -> Result<(), InsuranceCoreError> {
        self.handle.send_block_asset_monthly(rows)
    }

    pub fn send_block_liability_monthly(
        &self,
        rows: Vec<ClickhouseBlockLiability>,
    ) -> Result<(), InsuranceCoreError> {
        self.handle.send_block_liability_monthly(rows)
    }

    pub fn send_block_reserve_monthly(
        &self,
        rows: Vec<ClickhouseBlockReserve>,
    ) -> Result<(), InsuranceCoreError> {
        self.handle.send_block_reserve_monthly(rows)
    }

    pub fn send_trace_values(
        &self,
        rows: Vec<ClickhouseTraceValue>,
    ) -> Result<(), InsuranceCoreError> {
        self.handle.send_trace_values(rows)
    }

    /// Close all channels and wait for the drainer tasks to finish,
    /// returning `(failed_rows, first_err)` when any drainer failed.
    ///
    /// Consumes `self` so callers can't accidentally send after finishing.
    pub async fn finish_counted(self) -> Result<(), (usize, InsuranceCoreError)> {
        // Drop the internal handle's senders so the drain tasks see
        // end-of-stream — IF no other StreamingHandle clones are
        // outstanding. Caller's responsibility to ensure they're
        // dropped (e.g., by dropping the orchestrator).
        drop(self.handle);

        let mut first_err: Option<InsuranceCoreError> = None;
        for h in self.join_handles {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    } else {
                        warn!(target: "tracestore", error = %e, "additional drain error");
                    }
                }
                Err(join_err) => {
                    let msg = format!("drainer task panicked or was cancelled: {}", join_err);
                    if first_err.is_none() {
                        first_err = Some(InsuranceCoreError::Configuration { reason: msg });
                    } else {
                        warn!(target: "tracestore", "additional drainer panic: {}", join_err);
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err((self.failed_rows.load(Ordering::Relaxed), e)),
            None => Ok(()),
        }
    }

    /// Close all channels and wait for the drainer tasks to finish.
    /// Returns the first error from any task; surfaces remaining
    /// errors as warnings to the tracing log.
    ///
    /// Consumes `self` so callers can't accidentally send after
    /// finishing.
    pub async fn finish(self) -> Result<(), InsuranceCoreError> {
        self.finish_counted().await.map_err(|(_, e)| e)
    }
}

fn send_err<T>(e: mpsc::error::SendError<T>) -> InsuranceCoreError {
    InsuranceCoreError::Configuration {
        reason: format!("streaming sender channel closed: {}", e),
    }
}

// ── Drainer tasks ──────────────────────────────────────────────────
//
// Each takes ownership of the receiver, coalesces incoming batches up to
// `flush_threshold` rows (plus a final flush on channel EOF), and inserts
// each coalesced slice via the typed client method with zero cloning.

/// Retry wrapper for a single slice insert. The zero-arg closure borrows
/// the caller's coalesced `Vec<T>` as `&[T]` (`|| client.insert_x(&buf)`),
/// avoiding `async_trait` HRTB lifetime issues with zero clones on attempt 1
/// or on retries.
async fn insert_with_retry<F, Fut>(
    writer_name: &'static str,
    row_count: usize,
    retry: RetryPolicy,
    mut insert: F,
) -> Result<(), InsuranceCoreError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), InsuranceCoreError>>,
{
    let mut backoff = retry.initial_backoff;
    let started = Instant::now();
    for attempt in 1..=retry.max_attempts {
        match insert().await {
            Ok(()) => {
                info!(
                    target: "tracestore",
                    writer = writer_name,
                    rows = row_count,
                    duration_ms = started.elapsed().as_millis() as u64,
                    attempts = attempt,
                    "tracestore batch written"
                );
                return Ok(());
            }
            Err(e) => {
                if attempt >= retry.max_attempts {
                    warn!(
                        target: "tracestore",
                        writer = writer_name,
                        rows_attempted = row_count,
                        attempts = attempt,
                        error = %e,
                        "tracestore batch failed (retries exhausted)"
                    );
                    return Err(e);
                }
                warn!(
                    target: "tracestore",
                    writer = writer_name,
                    rows_attempted = row_count,
                    attempt = attempt,
                    backoff_ms = backoff.as_millis() as u64,
                    error = %e,
                    "tracestore batch failed; retrying"
                );
                sleep(backoff).await;
                backoff = retry.step(backoff);
            }
        }
    }
    unreachable!("retry loop must return inside the for body")
}

/// Maximum rows sent in a single `insert_with_retry` call from a drainer task.
/// Bounds per-POST payload size and retry blast radius even when a single
/// monthly batch contains millions of rows (e.g. 100K policies × 34 trace fields).
const MAX_DRAINER_CHUNK_ROWS: usize = 200_000;

macro_rules! define_drainer {
    ($fn_name:ident, $row_ty:ty, $writer_label:literal, $insert_method:ident) => {
        async fn $fn_name<C>(
            client: Arc<C>,
            mut rx: mpsc::Receiver<Vec<$row_ty>>,
            retry: RetryPolicy,
            flush_threshold: usize,
            failed_rows: Arc<AtomicUsize>,
        ) -> Result<(), InsuranceCoreError>
        where
            C: ClickhouseClient + Send + Sync,
        {
            let threshold = flush_threshold.max(1);
            let chunk_cap = threshold.max(MAX_DRAINER_CHUNK_ROWS);
            let mut buf: Vec<$row_ty> = Vec::new();
            let mut last_err: Option<InsuranceCoreError> = None;

            while let Some(mut batch) = rx.recv().await {
                if batch.is_empty() {
                    continue;
                }
                if buf.is_empty() && batch.len() >= threshold {
                    for chunk in batch.chunks(chunk_cap) {
                        let n = chunk.len();
                        if let Err(e) = insert_with_retry($writer_label, n, retry, || {
                            client.$insert_method(chunk)
                        })
                        .await
                        {
                            failed_rows.fetch_add(n, Ordering::Relaxed);
                            last_err = Some(e);
                        }
                    }
                    continue;
                }
                buf.append(&mut batch);
                if buf.len() >= threshold {
                    for chunk in buf.chunks(chunk_cap) {
                        let n = chunk.len();
                        if let Err(e) = insert_with_retry($writer_label, n, retry, || {
                            client.$insert_method(chunk)
                        })
                        .await
                        {
                            failed_rows.fetch_add(n, Ordering::Relaxed);
                            last_err = Some(e);
                        }
                    }
                    buf.clear();
                    if buf.capacity() > threshold.saturating_mul(4) {
                        buf.shrink_to(threshold);
                    }
                }
            }

            if !buf.is_empty() {
                for chunk in buf.chunks(chunk_cap) {
                    let n = chunk.len();
                    if let Err(e) =
                        insert_with_retry($writer_label, n, retry, || client.$insert_method(chunk))
                            .await
                    {
                        failed_rows.fetch_add(n, Ordering::Relaxed);
                        last_err = Some(e);
                    }
                }
            }

            match last_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    };
}

define_drainer!(
    drain_monthly_periods,
    ClickhouseMonthlyPeriod,
    "monthly_periods",
    insert_monthly_periods
);
define_drainer!(
    drain_reserve_components,
    ClickhouseReserveComponent,
    "reserve_breakdowns",
    insert_reserve_components
);
define_drainer!(
    drain_block_asset_monthly,
    ClickhouseBlockAsset,
    "block_asset_monthly",
    insert_block_asset_monthly
);
define_drainer!(
    drain_block_liability_monthly,
    ClickhouseBlockLiability,
    "block_liability_monthly",
    insert_block_liability_monthly
);
define_drainer!(
    drain_block_reserve_monthly,
    ClickhouseBlockReserve,
    "block_reserve_monthly",
    insert_block_reserve_monthly
);
define_drainer!(
    drain_trace_values,
    ClickhouseTraceValue,
    "calculation_trace",
    insert_trace_values
);

/// In-memory capturing [`ClickhouseClient`] used by streaming and engine
/// persistence unit tests without requiring a live ClickHouse server.
#[doc(hidden)]
#[derive(Default)]
pub struct CaptureClient {
    pub monthly_periods: std::sync::Mutex<Vec<Vec<ClickhouseMonthlyPeriod>>>,
    pub reserve_components: std::sync::Mutex<Vec<Vec<ClickhouseReserveComponent>>>,
    pub block_asset_monthly: std::sync::Mutex<Vec<Vec<ClickhouseBlockAsset>>>,
    pub block_liability_monthly: std::sync::Mutex<Vec<Vec<ClickhouseBlockLiability>>>,
    pub block_reserve_monthly: std::sync::Mutex<Vec<Vec<ClickhouseBlockReserve>>>,
    pub trace_values: std::sync::Mutex<Vec<Vec<ClickhouseTraceValue>>>,
    pending_errors: std::sync::Mutex<std::collections::VecDeque<String>>,
    attempts: AtomicUsize,
}

impl CaptureClient {
    pub fn fail_next_n(&self, n: usize, reason: &str) {
        let mut q = self.pending_errors.lock().unwrap();
        for _ in 0..n {
            q.push_back(reason.to_string());
        }
    }

    pub fn attempt_count(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }

    fn record_attempt(&self) -> Result<(), InsuranceCoreError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if let Some(reason) = self.pending_errors.lock().unwrap().pop_front() {
            return Err(InsuranceCoreError::Configuration { reason });
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ClickhouseClient for CaptureClient {
    async fn insert_projection_run(
        &self,
        _: &crate::ProjectionRun,
    ) -> Result<(), InsuranceCoreError> {
        unimplemented!("not exercised in streaming tests")
    }
    async fn insert_projection_transactions(
        &self,
        _: &[crate::clickhouse_client::ClickhouseTransaction],
    ) -> Result<(), InsuranceCoreError> {
        unimplemented!("not exercised in streaming tests")
    }
    async fn insert_snapshots(
        &self,
        _: &[crate::clickhouse_client::ClickhouseSnapshot],
    ) -> Result<(), InsuranceCoreError> {
        unimplemented!("not exercised in streaming tests")
    }
    async fn insert_direction_changes(
        &self,
        _: &[crate::clickhouse_client::ClickhouseDirectionChange],
    ) -> Result<(), InsuranceCoreError> {
        unimplemented!("not exercised in streaming tests")
    }
    async fn insert_block_diagnostics(
        &self,
        _: &[crate::clickhouse_client::ClickhouseBlockDiagnosticCount],
    ) -> Result<(), InsuranceCoreError> {
        unimplemented!("not exercised in streaming tests")
    }

    async fn insert_monthly_periods(
        &self,
        rows: &[ClickhouseMonthlyPeriod],
    ) -> Result<(), InsuranceCoreError> {
        self.record_attempt()?;
        self.monthly_periods.lock().unwrap().push(rows.to_vec());
        Ok(())
    }
    async fn insert_reserve_components(
        &self,
        rows: &[ClickhouseReserveComponent],
    ) -> Result<(), InsuranceCoreError> {
        self.record_attempt()?;
        self.reserve_components.lock().unwrap().push(rows.to_vec());
        Ok(())
    }
    async fn insert_block_asset_monthly(
        &self,
        rows: &[ClickhouseBlockAsset],
    ) -> Result<(), InsuranceCoreError> {
        self.record_attempt()?;
        self.block_asset_monthly.lock().unwrap().push(rows.to_vec());
        Ok(())
    }
    async fn insert_block_liability_monthly(
        &self,
        rows: &[ClickhouseBlockLiability],
    ) -> Result<(), InsuranceCoreError> {
        self.record_attempt()?;
        self.block_liability_monthly
            .lock()
            .unwrap()
            .push(rows.to_vec());
        Ok(())
    }
    async fn insert_block_reserve_monthly(
        &self,
        rows: &[ClickhouseBlockReserve],
    ) -> Result<(), InsuranceCoreError> {
        self.record_attempt()?;
        self.block_reserve_monthly
            .lock()
            .unwrap()
            .push(rows.to_vec());
        Ok(())
    }
    async fn insert_block_scenario_reserve(
        &self,
        _: &[crate::clickhouse_client::ClickhouseBlockScenarioReserve],
    ) -> Result<(), InsuranceCoreError> {
        unimplemented!("not exercised in streaming tests")
    }
    async fn insert_trace_values(
        &self,
        rows: &[ClickhouseTraceValue],
    ) -> Result<(), InsuranceCoreError> {
        self.record_attempt()?;
        self.trace_values.lock().unwrap().push(rows.to_vec());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::runtime::Runtime;

    fn mp_row(policy: &str, month: u32) -> ClickhouseMonthlyPeriod {
        ClickhouseMonthlyPeriod {
            run_id: uuid::Uuid::nil(),
            policy_id: policy.into(),
            block_id: "BLK-T".into(),
            month,
            bom_account_value: 0.0,
            bom_inforce: 0.0,
            premium: 0.0,
            coi_charge: 0.0,
            coi_charge_shortfall: 0.0,
            expense_charges: 0.0,
            expense_charges_shortfall: 0.0,
            uncollectable_charges: 0.0,
            uncollectable_charges_collected: 0.0,
            gmdb_fee: 0.0,
            glwb_fee: 0.0,
            glwb_payment: 0.0,
            gmab_fee: 0.0,
            gmmb_fee: 0.0,
            gmib_fee: 0.0,
            gmab_topup: 0.0,
            gmib_payment: 0.0,
            interest_credited: 0.0,
            death_benefit: 0.0,
            death_claims: 0.0,
            surrender_value: 0.0,
            surrender_benefits: 0.0,
            eom_account_value: 0.0,
            eom_inforce: 0.0,
            mortality_rate: 0.0,
            lapse_rate: 0.0,
            av_released_at_death: 0.0,
            av_released_at_lapse: 0.0,
            av_released_at_maturity: 0.0,
            present_value: 0.0,
            nlg_active: 0,
            loan_balance: 0.0,
            loan_interest: 0.0,
            overloan: 0,
            maturity_benefit: 0.0,
            withdrawal_amount: 0.0,
            withdrawal_surrender_charge: 0.0,
            withdrawal_fee: 0.0,
            tax_7702_qualifies: 0,
            tax_7702_limit: 0.0,
            tax_7702_actual: 0.0,
            tax_7702_excess: 0.0,
            premium_refund: 0.0,
            premium_from_fund: 0.0,
            guaranteed_cash_value: 0.0,
            premium_to_fund: 0.0,
            uncollected_fund_charges: 0.0,
            dividend_paid_cash: 0.0,
            dividend_to_deposit: 0.0,
            dividend_to_pua: 0.0,
            dividend_to_oyt: 0.0,
            deposit_paid: 0.0,
            par_wl_dividend_cash_at_anniversary: 0.0,
            par_wl_dividend_at_death: 0.0,
            par_wl_dividend_at_maturity: 0.0,
            par_wl_dividend_to_premium_reduction: 0.0,
            par_wl_dividend_to_accumulate: 0.0,
            par_wl_deposit_paid_at_death: 0.0,
            par_wl_deposit_paid_at_lapse: 0.0,
            par_wl_deposit_paid_at_maturity: 0.0,
            par_wl_pua_face_bought: 0.0,
            par_wl_oyt_bought: 0.0,
            par_wl_interest_component: 0.0,
            par_wl_mortality_component: 0.0,
            par_wl_expense_component: 0.0,
            par_wl_interest_component_floored: 0.0,
            par_wl_mortality_component_floored: 0.0,
            par_wl_expense_component_floored: 0.0,
            par_wl_expected_expense: 0.0,
            par_wl_scale_interest_rate: 0.0,
            par_wl_scale_expense_per_unit: 0.0,
            par_wl_pua_face_in_force: 0.0,
            par_wl_pua_cash_value: 0.0,
            par_wl_oyt_in_force: 0.0,
            par_wl_reserve_pua: 0.0,
            par_wl_reserve_oyt: 0.0,
            par_wl_dividend_liability: 0.0,
            cvat_db_increase: 0.0,
            lapse_prevention_top_up: 0.0,
            acquisition_expense: 0.0,
            maintenance_expense: 0.0,
            lapse_prevention_gap: 0.0,
            premium_suspended_share: 0.0,
            expenses_by_category: Default::default(),
            commissions_by_category: Default::default(),
            loan_accrued_interest: 0.0,
            loan_advanced: 0.0,
            loan_capitalised_interest: 0.0,
            loan_loss: 0.0,
            loan_overloan_surrender_benefit: 0.0,
            loan_principal: 0.0,
            loan_released_at_death: 0.0,
            loan_released_at_maturity: 0.0,
            loan_released_at_surrender: 0.0,
            loan_repaid: 0.0,
            loan_target: 0.0,
            loan_value: 0.0,
        }
    }

    #[test]
    fn empty_batches_are_no_ops() {
        let rt = Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        let sender = StreamingSender::new(rt.handle(), client.clone(), StreamingConfig::default());
        sender.send_monthly_periods(Vec::new()).unwrap();
        rt.block_on(sender.finish()).unwrap();
        assert!(client.monthly_periods.lock().unwrap().is_empty());
    }

    #[test]
    fn batches_coalesce_in_order_and_flush_at_threshold() {
        let rt = Runtime::new().unwrap();

        // Default threshold (50K): 3 small monthly sends coalesce into 1 insert at EOF.
        let client_default = Arc::new(CaptureClient::default());
        let sender = StreamingSender::new(
            rt.handle(),
            client_default.clone(),
            StreamingConfig::default(),
        );
        sender.send_monthly_periods(vec![mp_row("p1", 1)]).unwrap();
        sender.send_monthly_periods(vec![mp_row("p1", 2)]).unwrap();
        sender.send_monthly_periods(vec![mp_row("p1", 3)]).unwrap();
        rt.block_on(sender.finish()).unwrap();

        let coalesced = client_default.monthly_periods.lock().unwrap();
        assert_eq!(
            coalesced.len(),
            1,
            "3 small batches should coalesce into 1 insert"
        );
        let months: Vec<u32> = coalesced[0].iter().map(|r| r.month).collect();
        assert_eq!(months, vec![1, 2, 3]);
        drop(coalesced);

        // Explicit threshold = 2: flushes [1, 2] immediately, then [3] at EOF.
        let client_chunked = Arc::new(CaptureClient::default());
        let cfg = StreamingConfig {
            flush_row_threshold: 2,
            ..StreamingConfig::default()
        };
        let sender = StreamingSender::new(rt.handle(), client_chunked.clone(), cfg);
        sender.send_monthly_periods(vec![mp_row("p1", 1)]).unwrap();
        sender.send_monthly_periods(vec![mp_row("p1", 2)]).unwrap();
        sender.send_monthly_periods(vec![mp_row("p1", 3)]).unwrap();
        rt.block_on(sender.finish()).unwrap();

        let captured = client_chunked.monthly_periods.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(
            captured[0].iter().map(|r| r.month).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            captured[1].iter().map(|r| r.month).collect::<Vec<_>>(),
            vec![3]
        );
    }

    fn bl_row(month: u32) -> ClickhouseBlockLiability {
        ClickhouseBlockLiability {
            run_id: uuid::Uuid::nil(),
            block_id: "BLK".into(),
            month,
            total_premium: 1.0,
            total_death_claims: 0.0,
            total_surrender_benefits: 0.0,
            total_maturity_benefits: 0.0,
            total_expenses: 0.0,
            total_policy_charges: 0.0,
            acquisition_expense: 0.0,
            maintenance_expense: 0.0,
            net_cash_flow: 1.0,
            total_account_value: 100.0,
            total_policy_loans: 0.0,
            inforce: 1.0,
            policy_count: 1,
            credited_rate: 0.04,
            earned_rate: 0.045,
            net_spread: 0.005,
        }
    }

    #[test]
    fn block_liability_and_reserve_route_to_client() {
        let rt = Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        let sender = StreamingSender::new(rt.handle(), client.clone(), StreamingConfig::default());
        sender
            .send_block_liability_monthly(vec![bl_row(0)])
            .unwrap();
        sender
            .send_block_reserve_monthly(vec![ClickhouseBlockReserve {
                source: String::new(),
                release: 0.0,
                accrual: 0.0,
                true_up: 0.0,
                model_tier: "full_engine".into(),
                run_id: uuid::Uuid::nil(),
                block_id: "BLK".into(),
                month: 0,
                basis_name: "statutory".into(),
                reserve: 123.0,
            }])
            .unwrap();
        rt.block_on(sender.finish()).unwrap();
        assert_eq!(client.block_liability_monthly.lock().unwrap().len(), 1);
        assert_eq!(client.block_reserve_monthly.lock().unwrap().len(), 1);
    }

    #[test]
    fn block_liability_disabled_returns_error_on_send() {
        let rt = Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        let cfg = StreamingConfig {
            tables: TableSet {
                block_liability_monthly: false,
                ..TableSet::ALL
            },
            ..Default::default()
        };
        let sender = StreamingSender::new(rt.handle(), client, cfg);
        let err = sender
            .send_block_liability_monthly(vec![bl_row(0)])
            .unwrap_err();
        assert!(format!("{err}").contains("block_liability_monthly table not enabled"));
        rt.block_on(sender.finish()).unwrap();
    }

    #[test]
    fn finish_surfaces_drainer_error_after_retries_exhausted() {
        let rt = Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        // 3 attempts default × 1 batch — fail all three so retries
        // exhaust and the error surfaces.
        client.fail_next_n(3, "simulated CH outage");

        let sender = StreamingSender::new(rt.handle(), client.clone(), StreamingConfig::default());
        sender.send_monthly_periods(vec![mp_row("p1", 1)]).unwrap();
        let result = rt.block_on(sender.finish());
        assert!(result.is_err(), "expected error from finish, got Ok");
        let msg = format!("{}", result.err().unwrap());
        assert!(
            msg.contains("simulated CH outage"),
            "expected configured error, got: {msg}"
        );
        // Three insert attempts were made before giving up.
        assert_eq!(client.attempt_count(), 3);
    }

    #[test]
    fn retry_succeeds_after_transient_failure() {
        let rt = Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        // Fail twice then succeed on the third attempt.
        client.fail_next_n(2, "transient outage");

        let cfg = StreamingConfig {
            // Fast retries so the test doesn't take seconds.
            retry: RetryPolicy {
                max_attempts: 3,
                initial_backoff: std::time::Duration::from_millis(1),
                max_backoff: std::time::Duration::from_millis(2),
                multiplier: 2.0,
            },
            ..StreamingConfig::default()
        };
        let sender = StreamingSender::new(rt.handle(), client.clone(), cfg);
        sender.send_monthly_periods(vec![mp_row("p1", 1)]).unwrap();
        rt.block_on(sender.finish()).unwrap();

        // Three insert calls (two failures + one success), one batch
        // captured from the success.
        assert_eq!(client.attempt_count(), 3);
        assert_eq!(client.monthly_periods.lock().unwrap().len(), 1);
    }

    #[test]
    fn no_retry_policy_fails_on_first_error() {
        let rt = Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        client.fail_next_n(1, "permanent error");

        let cfg = StreamingConfig {
            retry: RetryPolicy::no_retry(),
            ..StreamingConfig::default()
        };
        let sender = StreamingSender::new(rt.handle(), client.clone(), cfg);
        sender.send_monthly_periods(vec![mp_row("p1", 1)]).unwrap();
        let result = rt.block_on(sender.finish());
        assert!(result.is_err(), "no_retry should surface the error");
        // Only one attempt — no retry.
        assert_eq!(client.attempt_count(), 1);
    }

    #[test]
    fn disabled_table_returns_error_on_send() {
        let rt = Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        let cfg = StreamingConfig {
            tables: TableSet {
                monthly_periods: false,
                ..TableSet::ALL
            },
            ..StreamingConfig::default()
        };
        let sender = StreamingSender::new(rt.handle(), client, cfg);
        let err = sender
            .send_monthly_periods(vec![mp_row("p1", 1)])
            .unwrap_err();
        assert!(format!("{err}").contains("monthly_periods table not enabled"));
        rt.block_on(sender.finish()).unwrap();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "must not be called inside a Tokio runtime")]
    fn send_inside_tokio_runtime_trips_debug_assert() {
        let rt = Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        let sender = StreamingSender::new(rt.handle(), client, StreamingConfig::default());
        rt.block_on(async {
            let _ = sender.send_monthly_periods(Vec::new());
        });
    }

    #[tokio::test]
    async fn empty_insert_trace_values_short_circuits_without_network_io() {
        use crate::clickhouse_client::ClickhouseClientImpl;
        // Closed port — would fail immediately if an HTTP INSERT stream were opened.
        let client = ClickhouseClientImpl::new("http://127.0.0.1:1", "rips", "x");
        client
            .insert_trace_values(&[])
            .await
            .expect("empty slice must return Ok(()) without opening an HTTP stream");
    }
}
