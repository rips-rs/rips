//! Lightweight worker metrics for Prometheus scraping.
//!
//! Uses atomics — no external crate needed. The `/metrics` endpoint returns
//! Prometheus text exposition format suitable for GCP Batch autoscaling
//! and operational monitoring.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// RAII guard that decrements `WorkerMetrics::active_batches` on drop, ensuring
/// the gauge never leaks across panics, early error returns, or client cancels.
pub(crate) struct ActiveBatchGuard {
    metrics: Arc<WorkerMetrics>,
}

impl Drop for ActiveBatchGuard {
    fn drop(&mut self) {
        self.metrics.active_batches.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Worker-level metrics tracked via atomics.
pub(crate) struct WorkerMetrics {
    batches_processed: AtomicU64,
    batches_failed: AtomicU64,
    policies_processed: AtomicU64,
    gpu_batches: AtomicU64,
    active_batches: AtomicU64,
    batch_duration_sum_us: AtomicU64,
    batch_duration_count: AtomicU64,
    table_sets_uploaded: AtomicU64,
    table_set_cache_hits: AtomicU64,
    table_set_cache_misses: AtomicU64,
}

impl WorkerMetrics {
    pub fn new() -> Self {
        Self {
            batches_processed: AtomicU64::new(0),
            batches_failed: AtomicU64::new(0),
            policies_processed: AtomicU64::new(0),
            gpu_batches: AtomicU64::new(0),
            active_batches: AtomicU64::new(0),
            batch_duration_sum_us: AtomicU64::new(0),
            batch_duration_count: AtomicU64::new(0),
            table_sets_uploaded: AtomicU64::new(0),
            table_set_cache_hits: AtomicU64::new(0),
            table_set_cache_misses: AtomicU64::new(0),
        }
    }

    /// Record a newly cached `TableSet` upload via `PUT /table-sets/{hash}`.
    pub fn table_set_uploaded(&self) {
        self.table_sets_uploaded.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a `TableSet` cache hit on `POST /reserve-batch`.
    pub fn table_set_cache_hit(&self) {
        self.table_set_cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a `TableSet` cache miss (`404`) on `POST /reserve-batch`.
    pub fn table_set_cache_miss(&self) {
        self.table_set_cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment the active batch gauge and return an RAII guard that decrements
    /// it automatically when the request completes, fails, panics, or cancels.
    pub fn start_batch(self: &Arc<Self>) -> ActiveBatchGuard {
        self.active_batches.fetch_add(1, Ordering::Relaxed);
        ActiveBatchGuard {
            metrics: Arc::clone(self),
        }
    }

    /// Record completed batch stats (active batch gauge is managed by [`ActiveBatchGuard`]).
    pub fn record_batch_completed(&self, policies: u64, duration: Duration, used_gpu: bool) {
        self.batches_processed.fetch_add(1, Ordering::Relaxed);
        self.policies_processed
            .fetch_add(policies, Ordering::Relaxed);
        self.batch_duration_sum_us
            .fetch_add(duration.as_micros() as u64, Ordering::Relaxed);
        self.batch_duration_count.fetch_add(1, Ordering::Relaxed);
        if used_gpu {
            self.gpu_batches.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record a failed reserve batch (panic, empty dispatch result, or serialization error).
    pub fn record_batch_failed(&self) {
        self.batches_failed.fetch_add(1, Ordering::Relaxed);
    }

    /// Render metrics in Prometheus text exposition format.
    pub fn to_prometheus(&self) -> String {
        let batches = self.batches_processed.load(Ordering::Relaxed);
        let failed = self.batches_failed.load(Ordering::Relaxed);
        let policies = self.policies_processed.load(Ordering::Relaxed);
        let gpu = self.gpu_batches.load(Ordering::Relaxed);
        let active = self.active_batches.load(Ordering::Relaxed);
        let dur_sum_us = self.batch_duration_sum_us.load(Ordering::Relaxed);
        let dur_count = self.batch_duration_count.load(Ordering::Relaxed);
        let dur_sum_secs = dur_sum_us as f64 / 1_000_000.0;
        let ts_uploaded = self.table_sets_uploaded.load(Ordering::Relaxed);
        let ts_hits = self.table_set_cache_hits.load(Ordering::Relaxed);
        let ts_misses = self.table_set_cache_misses.load(Ordering::Relaxed);

        format!(
            "\
# HELP rips_worker_batches_processed_total Total reserve batches processed
# TYPE rips_worker_batches_processed_total counter
rips_worker_batches_processed_total {batches}

# HELP rips_worker_batches_failed_total Total reserve batches failed
# TYPE rips_worker_batches_failed_total counter
rips_worker_batches_failed_total {failed}

# HELP rips_worker_policies_processed_total Total policies processed across all batches
# TYPE rips_worker_policies_processed_total counter
rips_worker_policies_processed_total {policies}

# HELP rips_worker_gpu_batches_total Batches processed using GPU
# TYPE rips_worker_gpu_batches_total counter
rips_worker_gpu_batches_total {gpu}

# HELP rips_worker_active_batches Currently in-flight batches
# TYPE rips_worker_active_batches gauge
rips_worker_active_batches {active}

# HELP rips_worker_batch_duration_seconds Time to process reserve batches
# TYPE rips_worker_batch_duration_seconds summary
rips_worker_batch_duration_seconds_sum {dur_sum_secs}
rips_worker_batch_duration_seconds_count {dur_count}

# HELP rips_worker_table_sets_uploaded_total Unique TableSet bundles uploaded
# TYPE rips_worker_table_sets_uploaded_total counter
rips_worker_table_sets_uploaded_total {ts_uploaded}

# HELP rips_worker_table_set_cache_hits_total TableSet cache hits on reserve batches
# TYPE rips_worker_table_set_cache_hits_total counter
rips_worker_table_set_cache_hits_total {ts_hits}

# HELP rips_worker_table_set_cache_misses_total TableSet cache misses on reserve batches
# TYPE rips_worker_table_set_cache_misses_total counter
rips_worker_table_set_cache_misses_total {ts_misses}
"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_counters() {
        let m = Arc::new(WorkerMetrics::new());

        {
            let _guard = m.start_batch();
            assert_eq!(m.active_batches.load(Ordering::Relaxed), 1);
            m.record_batch_completed(100, Duration::from_millis(50), true);
        }
        assert_eq!(m.batches_processed.load(Ordering::Relaxed), 1);
        assert_eq!(m.batches_failed.load(Ordering::Relaxed), 0);
        assert_eq!(m.policies_processed.load(Ordering::Relaxed), 100);
        assert_eq!(m.gpu_batches.load(Ordering::Relaxed), 1);
        assert_eq!(m.active_batches.load(Ordering::Relaxed), 0);
        assert_eq!(m.batch_duration_count.load(Ordering::Relaxed), 1);
        assert!(m.batch_duration_sum_us.load(Ordering::Relaxed) >= 50_000);
    }

    #[test]
    fn metrics_no_gpu() {
        let m = Arc::new(WorkerMetrics::new());
        {
            let _guard = m.start_batch();
            m.record_batch_completed(50, Duration::from_millis(10), false);
        }
        assert_eq!(m.gpu_batches.load(Ordering::Relaxed), 0);
        assert_eq!(m.active_batches.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn active_guard_decrements_on_failure_and_tracks_failed_batches() {
        let m = Arc::new(WorkerMetrics::new());
        {
            let _guard = m.start_batch();
            assert_eq!(m.active_batches.load(Ordering::Relaxed), 1);
            m.record_batch_failed();
        }
        assert_eq!(m.active_batches.load(Ordering::Relaxed), 0);
        assert_eq!(m.batches_processed.load(Ordering::Relaxed), 0);
        assert_eq!(m.batches_failed.load(Ordering::Relaxed), 1);

        let output = m.to_prometheus();
        assert!(output.contains("rips_worker_batches_failed_total 1"));
        assert!(output.contains("rips_worker_active_batches 0"));
    }

    #[test]
    fn prometheus_format() {
        let m = Arc::new(WorkerMetrics::new());
        {
            let _guard = m.start_batch();
            m.record_batch_completed(200, Duration::from_secs(1), true);
        }

        let output = m.to_prometheus();
        assert!(output.contains("rips_worker_batches_processed_total 1"));
        assert!(output.contains("rips_worker_batches_failed_total 0"));
        assert!(output.contains("rips_worker_policies_processed_total 200"));
        assert!(output.contains("rips_worker_gpu_batches_total 1"));
        assert!(output.contains("rips_worker_active_batches 0"));
        assert!(output.contains("rips_worker_batch_duration_seconds_count 1"));
    }
}
