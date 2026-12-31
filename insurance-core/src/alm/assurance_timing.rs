//! Per-component assurance timing, thread CPU-clock, and retained-evidence
//! counters for ALM verification families (`#763`).
//!
//! # Calling-thread CPU invariant
//!
//! [`ComponentTimer`] records wall time via [`Instant`] and CPU time via
//! `cpu_time::ThreadTime` (no `unsafe`). Thread CPU time is valid strictly
//! because every instrumented single-threaded span (orchestrator drains, serial
//! reconcilers, accounting input construction and reconciliation, post-march
//! pass, and serial teardown drops) executes on the calling thread.
//!
//! [`drop_evidence_in_parallel`] is the one explicitly parallelized span: it
//! drops large owned evidence vectors via Rayon and records calling-thread wall
//! time plus the sum of per-worker `ThreadTime` readings (so summed CPU time
//! may exceed elapsed wall time, while any failed worker clock read propagates
//! `CpuTimeSample::Unavailable`). If a reconciler is later parallelized, switch
//! that span to a separately verified CPU attribution method rather than
//! trusting calling-thread CPU time.
//!
//! # Semantics
//!
//! - `CpuTimeSample::NotExecuted`: default / skipped span (serializes as `null`,
//!   acts as the merge identity so an empty accumulator accepts its first valid
//!   sample).
//! - `CpuTimeSample::Measured(d)`: valid thread CPU sample (`Duration::ZERO`
//!   serializes as `Some(0)`, never `null`).
//! - `CpuTimeSample::Unavailable`: clock read failed on an executed span;
//!   poisons any merged aggregate (serializes as `null`).

use std::time::{Duration, Instant};

use cpu_time::ThreadTime;
use rayon::prelude::*;

/// Minimum Rayon split length when dropping large owned evidence vectors in parallel.
pub const PARALLEL_DROP_MIN_LEN: usize = 16_384;

/// Drop a large owned evidence vector on Rayon while measuring caller wall time
/// and summing per-worker `cpu_time::ThreadTime` deltas (`#760`).
///
/// Empty inputs return [`ComponentTiming::skipped()`]. Because worker CPU times
/// are summed across Rayon partitions, `cpu` may exceed `wall`. A clock read
/// failure on any executed partition poisons the aggregate as
/// [`CpuTimeSample::Unavailable`].
pub fn drop_evidence_in_parallel<T: Send>(v: Vec<T>) -> ComponentTiming {
    drop_evidence_in_parallel_with_clock(
        v,
        || ThreadTime::try_now().ok(),
        |start| start.try_elapsed().ok(),
    )
}

fn drop_evidence_in_parallel_with_clock<T: Send, C, S, E>(
    v: Vec<T>,
    start_clock: S,
    elapsed_clock: E,
) -> ComponentTiming
where
    S: Fn() -> Option<C> + Sync,
    E: Fn(C) -> Option<Duration> + Sync,
{
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct WorkerDropTimer<'a, C, E: Fn(C) -> Option<Duration>> {
        start: Option<C>,
        saw_any: bool,
        elapsed_clock: &'a E,
        any_executed: &'a AtomicBool,
        unavailable: &'a AtomicBool,
        total_ns: &'a AtomicU64,
    }

    impl<C, E: Fn(C) -> Option<Duration>> Drop for WorkerDropTimer<'_, C, E> {
        fn drop(&mut self) {
            if !self.saw_any {
                return;
            }
            self.any_executed.store(true, Ordering::Relaxed);
            match self.start.take().and_then(|s| (self.elapsed_clock)(s)) {
                Some(d) => match u64::try_from(d.as_nanos()) {
                    Ok(ns) => {
                        if self
                            .total_ns
                            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                                cur.checked_add(ns)
                            })
                            .is_err()
                        {
                            self.unavailable.store(true, Ordering::Relaxed);
                        }
                    }
                    Err(_) => self.unavailable.store(true, Ordering::Relaxed),
                },
                None => self.unavailable.store(true, Ordering::Relaxed),
            }
        }
    }

    if v.is_empty() {
        drop(v);
        return ComponentTiming::skipped();
    }
    let any_executed = AtomicBool::new(false);
    let unavailable = AtomicBool::new(false);
    let total_ns = AtomicU64::new(0);
    let wall_start = Instant::now();
    // `for_each_init` keeps the timer value strictly local to its executing Rayon
    // worker (no `Send` bound, so `!Send` `cpu_time::ThreadTime` stays on-thread).
    v.into_par_iter()
        .with_min_len(PARALLEL_DROP_MIN_LEN)
        .for_each_init(
            || WorkerDropTimer {
                start: start_clock(),
                saw_any: false,
                elapsed_clock: &elapsed_clock,
                any_executed: &any_executed,
                unavailable: &unavailable,
                total_ns: &total_ns,
            },
            |timer, item| {
                timer.saw_any = true;
                drop(item);
            },
        );
    let wall = wall_start.elapsed();
    let cpu = if unavailable.load(Ordering::Relaxed) {
        CpuTimeSample::Unavailable
    } else if !any_executed.load(Ordering::Relaxed) {
        CpuTimeSample::NotExecuted
    } else {
        CpuTimeSample::Measured(Duration::from_nanos(total_ns.load(Ordering::Relaxed)))
    };
    ComponentTiming { wall, cpu }
}

/// Three-state thread CPU-time sample distinguishing skipped spans from
/// unavailable clock readings and valid zero-duration measurements (`#763`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CpuTimeSample {
    #[default]
    NotExecuted,
    Measured(Duration),
    Unavailable,
}

impl CpuTimeSample {
    /// Convert to optional milliseconds (`Measured(ZERO)` -> `Some(0)`).
    pub fn as_millis_opt(self) -> Option<u64> {
        match self {
            Self::Measured(d) => Some(d.as_millis() as u64),
            Self::NotExecuted | Self::Unavailable => None,
        }
    }

    /// Merge another sample into `self` at full `Duration` precision.
    pub fn merge(&mut self, other: Self) {
        *self = match (*self, other) {
            (Self::NotExecuted, x) | (x, Self::NotExecuted) => x,
            (Self::Unavailable, _) | (_, Self::Unavailable) => Self::Unavailable,
            (Self::Measured(a), Self::Measured(b)) => Self::Measured(a + b),
        };
    }
}

/// Wall + calling-thread CPU time for a single instrumented span (`#763`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComponentTiming {
    pub wall: Duration,
    pub cpu: CpuTimeSample,
}

impl ComponentTiming {
    /// Timing for a span that was intentionally skipped (zero wall, no CPU sample).
    pub const fn skipped() -> Self {
        Self {
            wall: Duration::ZERO,
            cpu: CpuTimeSample::NotExecuted,
        }
    }

    pub fn wall_ms(&self) -> u64 {
        self.wall.as_millis() as u64
    }

    pub fn cpu_ms(&self) -> Option<u64> {
        self.cpu.as_millis_opt()
    }

    pub fn merge(&mut self, other: &Self) {
        self.wall += other.wall;
        self.cpu.merge(other.cpu);
    }
}

/// Single-threaded wall + `cpu_time::ThreadTime` stopwatch (`#763`).
///
/// See module-level docs for the calling-thread invariant.
pub struct ComponentTimer {
    wall_start: Instant,
    cpu_start: Option<ThreadTime>,
}

impl ComponentTimer {
    pub fn start() -> Self {
        Self {
            wall_start: Instant::now(),
            cpu_start: ThreadTime::try_now().ok(),
        }
    }

    pub fn finish(self) -> ComponentTiming {
        let wall = self.wall_start.elapsed();
        let cpu = match self.cpu_start.and_then(|s| s.try_elapsed().ok()) {
            Some(d) => CpuTimeSample::Measured(d),
            None => CpuTimeSample::Unavailable,
        };
        ComponentTiming { wall, cpu }
    }
}

/// Direct container-derived retained-evidence count with explicit unit (`#763`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedEvidence {
    pub unit: &'static str,
    pub count: u64,
}

impl RetainedEvidence {
    pub const fn new(unit: &'static str, count: u64) -> Self {
        Self { unit, count }
    }
}

/// Merge `src` counts into `dst` by exact unit name, preserving deterministic order.
pub fn merge_retained_evidence(dst: &mut Vec<RetainedEvidence>, src: &[RetainedEvidence]) {
    for item in src {
        if let Some(existing) = dst.iter_mut().find(|e| e.unit == item.unit) {
            existing.count += item.count;
        } else {
            dst.push(item.clone());
        }
    }
}

/// Drain, reconciliation, and retained-evidence record for one verification family.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FamilyAssuranceTiming {
    pub drain: ComponentTiming,
    pub reconcile: ComponentTiming,
    /// Counts actually evaluated by completed reconciliation (`0` when skipped,
    /// tainted, or failed, `#781`).
    pub evaluated: Vec<RetainedEvidence>,
    /// Direct container counts retained in memory at reconciliation time.
    pub retained: Vec<RetainedEvidence>,
    /// Effective reconciliation mode actually executed (`None` when not executed,
    /// disclosing `inline_unavailable` and `mode_conflict`, `#781`).
    pub mode: Option<actuarial_math::common::FamilyReconciliationMode>,
}

impl FamilyAssuranceTiming {
    pub fn total_wall(&self) -> Duration {
        self.drain.wall + self.reconcile.wall
    }

    pub fn merge(&mut self, other: &Self) {
        self.drain.merge(&other.drain);
        self.reconcile.merge(&other.reconcile);
        merge_retained_evidence(&mut self.evaluated, &other.evaluated);
        merge_retained_evidence(&mut self.retained, &other.retained);
        self.mode = match (self.mode, other.mode) {
            (None, x) | (x, None) => x,
            (Some(a), Some(b)) => Some(a.merge(b)),
        };
    }
}

/// Orchestrator-owned per-family assurance timings attached to `AlmRunResult`
/// and `ScenarioSummary` (`#763`).
///
/// Nesting invariant (wall time):
/// `population + contract_value + reinsurance + reserve_coverage + asset`
/// (each `drain.wall + reconcile.wall`) `<= reconciliation_elapsed <= reconcile_elapsed`.
///
/// `capture_worker_elapsed` is summed across parallel Rayon workers (overlapping
/// wall time, NOT CPU time and NOT bounded by `projection_ms`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AssuranceComponentTimings {
    pub capture_worker_elapsed: Duration,
    pub population: FamilyAssuranceTiming,
    pub contract_value: FamilyAssuranceTiming,
    pub reinsurance: FamilyAssuranceTiming,
    pub reserve_coverage: FamilyAssuranceTiming,
    pub asset: FamilyAssuranceTiming,
}

impl AssuranceComponentTimings {
    /// Sum of `(drain.wall + reconcile.wall)` across the five serial families.
    pub fn serial_families_wall(&self) -> Duration {
        self.population.total_wall()
            + self.contract_value.total_wall()
            + self.reinsurance.total_wall()
            + self.reserve_coverage.total_wall()
            + self.asset.total_wall()
    }

    /// Accumulate another scenario's timings at full precision before ms conversion.
    pub fn merge(&mut self, other: &Self) {
        self.capture_worker_elapsed += other.capture_worker_elapsed;
        self.population.merge(&other.population);
        self.contract_value.merge(&other.contract_value);
        self.reinsurance.merge(&other.reinsurance);
        self.reserve_coverage.merge(&other.reserve_coverage);
        self.asset.merge(&other.asset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_sums_wall_cpu_and_retained_by_family_and_unit() {
        let mut acc = AssuranceComponentTimings::default();
        let s1 = AssuranceComponentTimings {
            capture_worker_elapsed: Duration::from_micros(600),
            population: FamilyAssuranceTiming {
                drain: ComponentTiming {
                    wall: Duration::from_micros(700),
                    cpu: CpuTimeSample::Measured(Duration::from_micros(500)),
                },
                reconcile: ComponentTiming {
                    wall: Duration::from_micros(600),
                    cpu: CpuTimeSample::Measured(Duration::ZERO),
                },
                evaluated: vec![RetainedEvidence::new("policy_month_observations", 10)],
                retained: vec![RetainedEvidence::new("policy_month_observations", 10)],
                mode: Some(
                    actuarial_math::common::FamilyReconciliationMode::batch_only(
                        actuarial_math::common::ReconciliationMode::FullAudit,
                    ),
                ),
            },
            ..Default::default()
        };
        let s2 = AssuranceComponentTimings {
            capture_worker_elapsed: Duration::from_micros(600),
            population: FamilyAssuranceTiming {
                drain: ComponentTiming {
                    wall: Duration::from_micros(700),
                    cpu: CpuTimeSample::Measured(Duration::from_micros(700)),
                },
                reconcile: ComponentTiming::skipped(),
                evaluated: vec![RetainedEvidence::new("policy_month_observations", 3)],
                retained: vec![RetainedEvidence::new("policy_month_observations", 5)],
                mode: Some(
                    actuarial_math::common::FamilyReconciliationMode::batch_only(
                        actuarial_math::common::ReconciliationMode::FullAudit,
                    ),
                ),
            },
            ..Default::default()
        };
        acc.merge(&s1);
        assert_eq!(acc.population.drain.cpu_ms(), Some(0));
        assert_eq!(acc.population.reconcile.cpu_ms(), Some(0));
        acc.merge(&s2);
        // Full-precision sum before ms conversion: 1200us = 1ms, not 0 + 0 = 0ms.
        assert_eq!(acc.capture_worker_elapsed, Duration::from_micros(1200));
        assert_eq!(acc.population.drain.wall_ms(), 1);
        assert_eq!(acc.population.drain.cpu_ms(), Some(1));
        assert_eq!(acc.population.reconcile.cpu_ms(), Some(0));
        assert_eq!(acc.population.evaluated[0].count, 13);
        assert_eq!(acc.population.retained[0].count, 15);
        assert_eq!(
            acc.population.mode,
            Some(
                actuarial_math::common::FamilyReconciliationMode::batch_only(
                    actuarial_math::common::ReconciliationMode::FullAudit,
                )
            )
        );
    }

    #[test]
    fn merge_flags_mode_mismatch() {
        use actuarial_math::common::{FamilyReconciliationMode, ReconciliationMode};
        let mut a = FamilyAssuranceTiming {
            mode: Some(FamilyReconciliationMode::batch_only(
                ReconciliationMode::InlineInvariants,
            )),
            ..Default::default()
        };
        let b = FamilyAssuranceTiming {
            mode: Some(FamilyReconciliationMode::batch_only(
                ReconciliationMode::FullAudit,
            )),
            ..Default::default()
        };
        a.merge(&b);
        let m = a.mode.unwrap();
        assert_eq!(m.effective, ReconciliationMode::FullAudit);
        assert!(m.inline_unavailable);
        assert!(m.mode_conflict);
    }

    #[test]
    fn merge_distinguishes_skipped_unavailable_and_measured_zero() {
        let mut s = CpuTimeSample::NotExecuted;
        s.merge(CpuTimeSample::Measured(Duration::ZERO));
        assert_eq!(s, CpuTimeSample::Measured(Duration::ZERO));
        assert_eq!(s.as_millis_opt(), Some(0));
        s.merge(CpuTimeSample::NotExecuted);
        assert_eq!(s, CpuTimeSample::Measured(Duration::ZERO));
        s.merge(CpuTimeSample::Unavailable);
        assert_eq!(s, CpuTimeSample::Unavailable);
        assert_eq!(s.as_millis_opt(), None);
        s.merge(CpuTimeSample::Measured(Duration::from_millis(5)));
        assert_eq!(s, CpuTimeSample::Unavailable);
    }

    #[test]
    fn component_timer_wall_is_monotonic_and_cpu_present_on_supported_platforms() {
        let t = ComponentTimer::start();
        let mut x = 0_u64;
        for i in 0..10_000 {
            x = x.wrapping_add(i);
        }
        std::hint::black_box(x);
        let c = t.finish();
        assert!(c.wall > Duration::ZERO || matches!(c.cpu, CpuTimeSample::Measured(_)));
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        assert!(matches!(c.cpu, CpuTimeSample::Measured(_)));
    }

    #[test]
    fn drop_evidence_in_parallel_empty_is_skipped() {
        let empty: Vec<String> = Vec::new();
        assert_eq!(drop_evidence_in_parallel(empty), ComponentTiming::skipped());
    }

    #[test]
    fn drop_evidence_in_parallel_releases_every_element() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DropCounter(Arc<AtomicUsize>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        for threads in [1usize, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("build rayon pool");
            for len in [0usize, 1, 16_383, 16_384, 16_385, 50_001] {
                let count = Arc::new(AtomicUsize::new(0));
                let items: Vec<DropCounter> =
                    (0..len).map(|_| DropCounter(Arc::clone(&count))).collect();
                let timing = pool.install(|| drop_evidence_in_parallel(items));
                assert_eq!(
                    count.load(Ordering::SeqCst),
                    len,
                    "threads={threads} len={len}"
                );
                if len == 0 {
                    assert_eq!(timing, ComponentTiming::skipped());
                } else {
                    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
                    assert!(
                        matches!(timing.cpu, CpuTimeSample::Measured(_)),
                        "threads={threads} len={len}: got {:?}",
                        timing.cpu
                    );
                }
            }
        }
    }

    #[test]
    fn drop_evidence_in_parallel_sums_worker_cpu_and_propagates_unavailable() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("build rayon pool");

        // (a) Deterministic sum across executed partitions.
        let starts = AtomicUsize::new(0);
        let items: Vec<u64> = (0..50_000).collect();
        let summed = pool.install(|| {
            drop_evidence_in_parallel_with_clock(
                items,
                || Some(starts.fetch_add(1, Ordering::SeqCst) as u64 + 1),
                |id| Some(Duration::from_millis(id)),
            )
        });
        let n_parts = starts.load(Ordering::SeqCst) as u64;
        assert!(n_parts >= 1);
        let expected_ms = n_parts * (n_parts + 1) / 2;
        assert_eq!(
            summed.cpu,
            CpuTimeSample::Measured(Duration::from_millis(expected_ms))
        );

        // (b) A failing clock read on one executed partition poisons the aggregate.
        let starts_fail = AtomicUsize::new(0);
        let items_fail: Vec<u64> = (0..50_000).collect();
        let poisoned = pool.install(|| {
            drop_evidence_in_parallel_with_clock(
                items_fail,
                || {
                    let id = starts_fail.fetch_add(1, Ordering::SeqCst);
                    (id != 0).then_some(id as u64)
                },
                |_| Some(Duration::from_millis(5)),
            )
        });
        assert_eq!(poisoned.cpu, CpuTimeSample::Unavailable);

        // (c) Real ThreadTime over CPU-burning drops reports Measured(> 0).
        struct SpinOnDrop(u64);
        impl Drop for SpinOnDrop {
            fn drop(&mut self) {
                let mut acc = self.0;
                for i in 0..500u64 {
                    acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i);
                }
                std::hint::black_box(acc);
            }
        }
        let burners: Vec<SpinOnDrop> = (0..20_000).map(SpinOnDrop).collect();
        let real = pool.install(|| drop_evidence_in_parallel(burners));
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        match real.cpu {
            CpuTimeSample::Measured(d) => assert!(d > Duration::ZERO, "expected >0, got {d:?}"),
            other => panic!("expected Measured, got {other:?}"),
        }
    }
}
