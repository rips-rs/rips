//! Direct allocation test verifying `ReserveCoverageChunkPartial::evaluate_policy`
//! performs zero heap allocations per policy on the clean streaming path (`#797a`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use actuarial_math::common::{
    ExpectedReserveKind, ExpectedReserveRef, ProducedReserveKind, ProducedReserveRef,
    ReserveCoverageBasisTable, ReserveCoverageChunkPartial, ReserveCoveragePolicyScratch,
};
use chrono::NaiveDate;

struct ThreadCountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: ThreadCountingAlloc = ThreadCountingAlloc;

// SAFETY: Delegates all allocations directly to `std::alloc::System`.
unsafe impl GlobalAlloc for ThreadCountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.get() {
            ALLOCS.set(ALLOCS.get() + 1);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.get() {
            ALLOCS.set(ALLOCS.get() + 1);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[test]
fn streaming_evaluate_policy_performs_zero_heap_allocations_per_policy() {
    let bases = vec!["statutory", "best_estimate", "guaranteed_gpv"];
    let table = ReserveCoverageBasisTable::new(bases);
    let d0 = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let expected: Vec<(usize, ExpectedReserveRef<'_>)> = (0..3)
        .map(|slot| {
            (
                slot,
                ExpectedReserveRef {
                    expected_kind: ExpectedReserveKind::ValidCarry,
                    expected_source_month: Some(0),
                    expected_source_date: Some(d0),
                    expected_method: "",
                    expected_edition: "",
                    expected_execution_path: "",
                    exemption_reason: None,
                    allow_zero: true,
                    allow_negative: false,
                },
            )
        })
        .collect();
    let produced: Vec<(usize, ProducedReserveRef<'_>)> = (0..3)
        .map(|slot| {
            (
                slot,
                ProducedReserveRef {
                    produced_kind: ProducedReserveKind::Carried,
                    amount: 100.0 + slot as f64,
                    source_month: Some(0),
                    source_date: Some(d0),
                    method: "",
                    edition: "",
                    execution_path: "simplified_kernel",
                },
            )
        })
        .collect();

    let mut partial = ReserveCoverageChunkPartial::new(3);
    let mut scratch = ReserveCoveragePolicyScratch::with_slots(3);
    let mut row = [f64::NAN; 3];

    // Warm up once so any internal one-time capacity is allocated.
    partial
        .evaluate_policy(
            0,
            "BLK_0",
            5,
            "P000",
            Some(0),
            &table,
            &expected,
            &produced,
            Some(&mut row),
            &mut scratch,
        )
        .unwrap();

    ALLOCS.set(0);
    COUNTING.set(true);
    for pol_idx in 0..256usize {
        partial
            .evaluate_policy(
                0,
                "BLK_0",
                5,
                "P_STEADY",
                Some(pol_idx),
                &table,
                &expected,
                &produced,
                Some(&mut row),
                &mut scratch,
            )
            .unwrap();
    }
    COUNTING.set(false);

    assert_eq!(
        ALLOCS.get(),
        0,
        "expected zero heap allocations across 256 clean evaluate_policy calls (768 policy-basis evaluations)"
    );
}
