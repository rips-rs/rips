//! ALM event handlers that stream tracestore rows during the run
//! instead of accumulating them for an end-of-run flush. Plan 2
//! Phase 2b — see `docs/planning/scaling.md`.
//!
//! Two handlers, both registered on the orchestrator and both
//! flushing on `MonthCompleted`:
//!
//! 1. **`BlockAssetStreamingHandler`** converts each
//!    `BlockMonthCompleted` event to a row, buffers per month, and
//!    flushes the batch on `MonthCompleted` so each CH insert covers
//!    ~num_blocks rows instead of one row per event.
//! 2. **`AuditPeriodStreamingHandler`** drains audit policies' month-N
//!    entries from `audit_periods` and `audit_reserve_breakdowns` on
//!    `MonthCompleted`, builds the corresponding rows for both
//!    `policy_monthly_period` and `policy_reserve_breakdown` tables,
//!    and ships them through the streaming sender. Drains entries
//!    from the maps to keep memory bounded across long runs.
//!
//! ## Why per-month buffering, not per-event
//!
//! The ALM orchestrator's outer loop is **months**, not blocks
//! (`alm/mod.rs::run_with_diagnostics`). All blocks advance one
//! month at a time, with `BlockMonthCompleted` firing from Rayon
//! worker threads as each block's month finishes, then a single
//! `MonthCompleted` on the main thread once all blocks have
//! advanced. Buffering until `MonthCompleted` produces batches of
//! ~num_blocks rows — the right granularity to amortize CH protocol
//! overhead while still pipelining bandwidth over compute time
//! (each month's batch ships to CH while the engine is computing
//! the next month).
//!
//! ## State
//!
//! Two pieces of state, both behind the same `Mutex` since
//! `BlockMonthCompleted` events fire concurrently from Rayon
//! threads:
//!
//! - `prior_market_value: HashMap<block_id, f64>` — last seen
//!   `portfolio_market_value` per block, used to compute
//!   `mtm_delta` (matches the end-of-run path's consecutive-month
//!   walk).
//! - `pending: Vec<ClickhouseBlockAsset>` — rows buffered for the
//!   current month, drained at `MonthCompleted`.
//!
//! ## Errors
//!
//! Send failures (channel closed, table not enabled) are logged at
//! WARN and the handler continues — same non-fatal contract as the
//! existing tracestore writers (WRITE-4 in the tracestore design).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actuarial_math::trace::TraceCollector;
use flexible_engine::breakdown::ReserveBreakdown;
use flexible_engine::output::MonthlyPeriod;
use insurance_core::alm::events::AlmEventKind;
use insurance_core::alm::{AlmEvent, AlmEventHandler};
use insurance_core::clickhouse_client::{
    ClickhouseBlockAsset, ClickhouseBlockLiability, ClickhouseBlockReserve,
    ClickhouseMonthlyPeriod, ClickhouseReserveComponent,
};
use insurance_core::clickhouse_streaming::StreamingHandle;
use insurance_core::{
    build_block_asset_row, build_block_liability_row, build_block_reserve_rows,
    build_monthly_period_rows,
};
use uuid::Uuid;

/// Streams `block_asset_monthly` rows during the ALM run. Buffers
/// per-month and flushes as a single batch on `MonthCompleted`.
pub struct BlockAssetStreamingHandler {
    run_id: Uuid,
    sender: StreamingHandle,
    /// Combined state under one mutex so the per-block prior-market-
    /// value lookup and the per-month buffer push happen atomically
    /// from the same lock acquisition.
    state: Mutex<HandlerState>,
}

#[derive(Default)]
struct HandlerState {
    /// `portfolio_market_value` per block, for the next month's
    /// `mtm_delta`. Initialized empty — first observation per block
    /// uses 0.0 as the prior (matches the end-of-run path).
    prior_market_value: HashMap<String, f64>,
    /// Rows buffered for the current month, awaiting `MonthCompleted`
    /// flush.
    pending: Vec<ClickhouseBlockAsset>,
}

impl BlockAssetStreamingHandler {
    pub fn new(run_id: Uuid, sender: StreamingHandle) -> Self {
        Self {
            run_id,
            sender,
            state: Mutex::new(HandlerState::default()),
        }
    }

    fn flush(&self, month: u32) {
        let drained = {
            let mut state = self.state.lock().unwrap();
            std::mem::take(&mut state.pending)
        };
        if drained.is_empty() {
            return;
        }
        let row_count = drained.len();
        if let Err(e) = self.sender.send_block_asset_monthly(drained) {
            tracing::warn!(
                target: "tracestore",
                writer = "block_asset_monthly",
                month = month,
                rows = row_count,
                error = %e,
                "streaming enqueue failed"
            );
        }
    }
}

impl AlmEventHandler for BlockAssetStreamingHandler {
    fn wants(&self, kind: AlmEventKind) -> bool {
        matches!(
            kind,
            AlmEventKind::BlockMonthCompleted
                | AlmEventKind::MonthCompleted
                | AlmEventKind::RunCompleted
        )
    }

    fn on_event(&self, event: &AlmEvent) {
        match event {
            AlmEvent::BlockMonthCompleted { block_id, result } => {
                let mut state = self.state.lock().unwrap();
                let prior = state
                    .prior_market_value
                    .get(block_id)
                    .copied()
                    .unwrap_or(0.0);
                state
                    .prior_market_value
                    .insert(block_id.clone(), result.ending_asset_portfolio.market_value);
                let row = build_block_asset_row(self.run_id, block_id, result, prior);
                state.pending.push(row);
            }
            AlmEvent::MonthCompleted { month } => {
                self.flush(*month);
            }
            AlmEvent::RunCompleted { .. } => {
                // Defensive: under normal conditions every BlockMonthCompleted
                // is followed by a MonthCompleted, but if the run ends without
                // a final MonthCompleted (e.g., zero-month run), drain anyway.
                self.flush(0);
            }
            _ => {}
        }
    }
}

/// Streams `block_liability_monthly` (scalars) and `block_reserve_monthly`
/// (per-basis) rows during the ALM run. Like the asset handler it buffers per
/// month and flushes both batches on `MonthCompleted`. Unlike the per-policy
/// writers it is **ungated by audit**: every block-month emits a liability row,
/// and one reserve row per basis present in `total_reserves` (absent basis ⇒
/// no row, not a zero).
pub struct BlockLiabilityStreamingHandler {
    run_id: Uuid,
    sender: StreamingHandle,
    state: Mutex<LiabilityHandlerState>,
}

#[derive(Default)]
struct LiabilityHandlerState {
    pending_liability: Vec<ClickhouseBlockLiability>,
    pending_reserve: Vec<ClickhouseBlockReserve>,
}

impl BlockLiabilityStreamingHandler {
    pub fn new(run_id: Uuid, sender: StreamingHandle) -> Self {
        Self {
            run_id,
            sender,
            state: Mutex::new(LiabilityHandlerState::default()),
        }
    }

    fn flush(&self, month: u32) {
        let (liability, reserves) = {
            let mut state = self.state.lock().unwrap();
            (
                std::mem::take(&mut state.pending_liability),
                std::mem::take(&mut state.pending_reserve),
            )
        };
        if !liability.is_empty() {
            let rows = liability.len();
            if let Err(e) = self.sender.send_block_liability_monthly(liability) {
                tracing::warn!(
                    target: "tracestore",
                    writer = "block_liability_monthly",
                    month = month,
                    rows = rows,
                    error = %e,
                    "streaming enqueue failed"
                );
            }
        }
        if !reserves.is_empty() {
            let rows = reserves.len();
            if let Err(e) = self.sender.send_block_reserve_monthly(reserves) {
                tracing::warn!(
                    target: "tracestore",
                    writer = "block_reserve_monthly",
                    month = month,
                    rows = rows,
                    error = %e,
                    "streaming enqueue failed"
                );
            }
        }
    }
}

impl AlmEventHandler for BlockLiabilityStreamingHandler {
    fn wants(&self, kind: AlmEventKind) -> bool {
        matches!(
            kind,
            AlmEventKind::BlockMonthCompleted
                | AlmEventKind::MonthCompleted
                | AlmEventKind::RunCompleted
        )
    }

    fn on_event(&self, event: &AlmEvent) {
        match event {
            AlmEvent::BlockMonthCompleted { block_id, result } => {
                let liability_row = build_block_liability_row(self.run_id, block_id, result);
                let reserve_rows = build_block_reserve_rows(
                    self.run_id,
                    block_id,
                    result.month,
                    &result.total_reserves,
                    &result.reserve_movements,
                );
                let mut state = self.state.lock().unwrap();
                state.pending_liability.push(liability_row);
                state.pending_reserve.extend(reserve_rows);
            }
            AlmEvent::MonthCompleted { month } => self.flush(*month),
            AlmEvent::RunCompleted { .. } => self.flush(0),
            _ => {}
        }
    }
}

// ── AuditPeriodStreamingHandler ─────────────────────────────────────
//
// Streams `policy_monthly_period` and `policy_reserve_breakdown` rows
// per-month by draining `audit_periods` and `audit_reserve_breakdowns`
// at each `MonthCompleted` boundary. Drains entries (rather than just
// reading) so memory usage stays bounded across long runs.
//
// `audit_periods` and `audit_reserve_breakdowns` are passed in as
// `Arc<Mutex<...>>` clones from the orchestrator. The handler shares
// the data with the orchestrator's projection writes (which push to
// these maps during `LiabilitiesStepped` and inner-loop reserve
// captures); the lock is held briefly at each MonthCompleted to extract
// the just-finished month's entries.
//
// `policy_to_block` is passed in once (built before the run from the
// known block list). It's read-only after construction so a plain Arc
// suffices.
//
// Trade vs deprecated `write_trace_csvs`: that writer reads
// `audit_periods` at end-of-run; with this handler active the map is
// drained as we go, so `write_trace_csvs` sees empty data. The writer
// is deprecated since 0.1.0 with removal in 0.3.0; the trace CSV
// content is captured by the `policy_calculation_trace` ClickHouse
// table instead.

/// Shared map of audit-policy monthly periods, accumulated by the
/// projection threads and drained per-month by the streaming handler.
pub type SharedAuditPeriods = Arc<Mutex<HashMap<String, Vec<MonthlyPeriod>>>>;

/// Shared map of audit-policy recipe-path reserve breakdowns, keyed by
/// `(policy_id, alm_month, basis_name)`.
pub type SharedAuditReserveBreakdowns =
    Arc<Mutex<HashMap<(String, u32, String), ReserveBreakdown>>>;

/// Shared map of audit-policy reserve provenance (`spec/reserve-carry-path`
/// FR-4 per policy), keyed like the breakdowns.
pub type SharedAuditReserveProvenance =
    Arc<Mutex<HashMap<(String, u32, String), insurance_core::alm::PolicyReserveProvenance>>>;

pub struct AuditPeriodStreamingHandler {
    run_id: Uuid,
    sender: StreamingHandle,
    enable_monthly_periods: bool,
    enable_reserve_breakdowns: bool,
    audit_periods: SharedAuditPeriods,
    audit_reserve_breakdowns: SharedAuditReserveBreakdowns,
    audit_reserve_provenance: SharedAuditReserveProvenance,
    policy_to_block: Arc<HashMap<String, String>>,
    valuation_audit: Option<(
        Arc<crate::valuation_cohorts::ValuationVerificationSeed>,
        Arc<Mutex<crate::valuation_cohorts::BreakdownAuditAccumulator>>,
    )>,
}

impl AuditPeriodStreamingHandler {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        run_id: Uuid,
        sender: StreamingHandle,
        enable_monthly_periods: bool,
        enable_reserve_breakdowns: bool,
        audit_periods: SharedAuditPeriods,
        audit_reserve_breakdowns: SharedAuditReserveBreakdowns,
        audit_reserve_provenance: SharedAuditReserveProvenance,
        policy_to_block: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            run_id,
            sender,
            enable_monthly_periods,
            enable_reserve_breakdowns,
            audit_periods,
            audit_reserve_breakdowns,
            audit_reserve_provenance,
            policy_to_block,
            valuation_audit: None,
        }
    }

    pub(crate) fn with_valuation_audit(
        mut self,
        seed: Arc<crate::valuation_cohorts::ValuationVerificationSeed>,
        acc: Arc<Mutex<crate::valuation_cohorts::BreakdownAuditAccumulator>>,
    ) -> Self {
        self.valuation_audit = Some((seed, acc));
        self
    }

    /// Drain the just-finished month's per-policy reserve provenance into
    /// `reserve_rows` (`spec/reserve-carry-path` FR-4 per policy).
    fn collect_reserve_provenance(
        &self,
        alm_month: u32,
        reserve_rows: &mut Vec<ClickhouseReserveComponent>,
    ) {
        if !self.enable_reserve_breakdowns {
            return;
        }
        let drained: Vec<(String, String, insurance_core::alm::PolicyReserveProvenance)> = {
            let mut map = self.audit_reserve_provenance.lock().unwrap();
            map.extract_if(|(_, m, _), _| *m == alm_month)
                .map(|((pid, _, basis), v)| (pid, basis, v))
                .collect()
        };
        for (policy_id, basis_name, p) in &drained {
            insurance_core::provenance_to_components_into(
                self.run_id,
                policy_id,
                alm_month,
                basis_name,
                p,
                reserve_rows,
            );
        }
    }

    /// Drain entries for the just-finished ALM month from
    /// `audit_periods`, ship `policy_monthly_period` rows, and append
    /// `audit_periods`-derived `policy_reserve_breakdown` rows into
    /// `reserve_rows`.
    ///
    /// Note that the engine's `MonthlyPeriod.month` is 1-indexed
    /// (started counting at 1 — see flexible::output::MonthlyPeriod)
    /// alm-time-zero: with the t=0 inception (month 0 does not march), the
    /// marched `period.month` equals the orchestrator's `MonthCompleted` month,
    /// so we drain entries with `period.month == N` (the `+1` is gone).
    fn flush_audit_periods(
        &self,
        alm_month: u32,
        reserve_rows: &mut Vec<ClickhouseReserveComponent>,
    ) {
        let target_period_month = alm_month;

        // Drain month-N entries and prune emptied policy buckets in one pass so
        // terminated policies are not rescanned on every subsequent month.
        let drained: HashMap<String, Vec<MonthlyPeriod>> = {
            let mut map = self.audit_periods.lock().unwrap();
            let mut out: HashMap<String, Vec<MonthlyPeriod>> = HashMap::new();
            map.retain(|pid, periods| {
                if periods.is_empty() {
                    return false;
                }
                if periods.iter().all(|p| p.month == target_period_month) {
                    let taken = std::mem::take(periods);
                    out.insert(pid.clone(), taken);
                    return false;
                }
                let matching: Vec<MonthlyPeriod> = periods
                    .extract_if(.., |p| p.month == target_period_month)
                    .collect();
                if !matching.is_empty() {
                    out.insert(pid.clone(), matching);
                }
                !periods.is_empty()
            });
            out
        };

        if drained.is_empty() {
            return;
        }

        // Build monthly_period rows.
        if self.enable_monthly_periods {
            let rows: Vec<ClickhouseMonthlyPeriod> =
                build_monthly_period_rows(self.run_id, &drained, &self.policy_to_block);
            if let Err(e) = self.sender.send_monthly_periods(rows) {
                tracing::warn!(
                    target: "tracestore",
                    writer = "monthly_periods",
                    month = alm_month,
                    error = %e,
                    "streaming enqueue failed"
                );
            }
        }

        // Build reserve_component rows derived from the same audit_periods
        // entries (paths 1+2 in build_reserve_component_rows: per-basis
        // totals from period.reserves and CG detail from period.cg_detail).
        // Path 3 (recipe-path breakdowns) and provenance are merged into the
        // same `reserve_rows` Vec before shipping once per month.
        if self.enable_reserve_breakdowns {
            for (policy_id, periods) in &drained {
                for period in periods {
                    for (basis_name, &value) in &period.reserves {
                        reserve_rows.push(ClickhouseReserveComponent {
                            run_id: self.run_id,
                            policy_id: policy_id.clone(),
                            month: period.month,
                            basis_name: basis_name.clone(),
                            component: "total".to_string(),
                            value,
                        });
                    }
                    if let Some(cg) = &period.cg_detail {
                        insurance_core::cg_detail_to_components_into(
                            self.run_id,
                            policy_id,
                            period.month,
                            cg,
                            reserve_rows,
                        );
                    }
                }
            }
        }
    }

    /// Drain just-finished month entries from `audit_reserve_breakdowns`
    /// and append path-3 reserve_component rows (recipe-path breakdowns).
    fn collect_reserve_breakdowns(
        &self,
        alm_month: u32,
        reserve_rows: &mut Vec<ClickhouseReserveComponent>,
    ) {
        if !self.enable_reserve_breakdowns {
            return;
        }
        let drained: Vec<(String, String, ReserveBreakdown)> = {
            let mut map = self.audit_reserve_breakdowns.lock().unwrap();
            map.extract_if(|(_, m, _), _| *m == alm_month)
                .map(|((pid, _, basis), v)| (pid, basis, v))
                .collect()
        };
        for (policy_id, basis_name, bd) in &drained {
            if let Some((ref seed, ref acc)) = self.valuation_audit
                && let Ok(mut guard) = acc.lock()
            {
                seed.audit_breakdown(policy_id, alm_month, basis_name, bd, &mut guard);
            }
            insurance_core::breakdown_to_components_into(
                self.run_id,
                policy_id,
                alm_month,
                basis_name,
                bd,
                reserve_rows,
            );
        }
    }
}

impl AlmEventHandler for AuditPeriodStreamingHandler {
    fn wants(&self, kind: AlmEventKind) -> bool {
        matches!(kind, AlmEventKind::MonthCompleted)
    }

    fn on_event(&self, event: &AlmEvent) {
        if let AlmEvent::MonthCompleted { month } = event {
            let mut reserve_rows: Vec<ClickhouseReserveComponent> = Vec::new();
            self.flush_audit_periods(*month, &mut reserve_rows);
            self.collect_reserve_breakdowns(*month, &mut reserve_rows);
            self.collect_reserve_provenance(*month, &mut reserve_rows);
            if !reserve_rows.is_empty()
                && let Err(e) = self.sender.send_reserve_components(reserve_rows)
            {
                tracing::warn!(
                    target: "tracestore",
                    writer = "reserve_breakdowns",
                    month = *month,
                    error = %e,
                    "streaming enqueue failed"
                );
            }
        }
    }
}

// ── TraceValueStreamingHandler ──────────────────────────────────────
//
// Streams `policy_calculation_trace` rows per-month by draining the
// shared `TraceCollector` at each `MonthCompleted` boundary. Most
// expensive of the three streaming handlers per row count: at full
// trace (all policies, all months) the table reaches ~34 records per
// policy-month, so a 100K × 360 run produces ~1.2B trace rows. Per-
// month streaming keeps the in-memory record buffer at one month's
// worth (~3.4M rows in that scale) instead of accumulating everything
// to end-of-run.
//
// The formula catalog is NOT streamed — it's accumulated globally
// across the run and written once as a sync file write at end-of-run
// (see projection.rs). The catalog write must precede the value
// inserts (design.md §4.1, §5.4); per-month streaming would invert
// that. Catalog data is small (a few hundred entries) and accrues
// slowly, so end-of-run is fine.
//
// Engine version: computed once at handler construction (from the
// baked-in build provenance) and embedded in every row. The catalog
// path uses the same key independently.

pub struct TraceValueStreamingHandler {
    run_id: Uuid,
    engine_version: String,
    sender: StreamingHandle,
    /// `TraceCollector` is `Clone` and contains internal `Arc<Mutex<...>>`
    /// for the records map, so a cheap clone here gives us shared
    /// access without an extra `Arc` wrapper.
    collector: TraceCollector,
}

impl TraceValueStreamingHandler {
    pub fn new(
        run_id: Uuid,
        engine_version: String,
        sender: StreamingHandle,
        collector: TraceCollector,
    ) -> Self {
        Self {
            run_id,
            engine_version,
            sender,
            collector,
        }
    }

    fn flush(&self, alm_month: u32) {
        // alm-time-zero: with the t=0 inception, the marched CalculationRecord
        // month equals MonthCompleted's month (the `+1` is gone). Same change as
        // AuditPeriodStreamingHandler::flush_audit_periods.
        let target_period_month = alm_month;
        let drained = self.collector.drain_for_month_flat(target_period_month);
        if drained.is_empty() {
            return;
        }
        let rows = insurance_core::build_trace_value_rows_from_vec(
            self.run_id,
            &self.engine_version,
            drained,
        );
        if rows.is_empty() {
            return;
        }
        if let Err(e) = self.sender.send_trace_values(rows) {
            tracing::warn!(
                target: "tracestore",
                writer = "calculation_trace",
                month = alm_month,
                error = %e,
                "streaming enqueue failed"
            );
        }
    }

    fn flush_remaining(&self) {
        let drained = self.collector.drain_all_flat();
        if drained.is_empty() {
            return;
        }
        let rows = insurance_core::build_trace_value_rows_from_vec(
            self.run_id,
            &self.engine_version,
            drained,
        );
        if rows.is_empty() {
            return;
        }
        if let Err(e) = self.sender.send_trace_values(rows) {
            tracing::warn!(
                target: "tracestore",
                writer = "calculation_trace",
                phase = "run_completed_drain",
                error = %e,
                "streaming enqueue failed"
            );
        }
    }
}

impl AlmEventHandler for TraceValueStreamingHandler {
    fn wants(&self, kind: AlmEventKind) -> bool {
        matches!(
            kind,
            AlmEventKind::MonthCompleted | AlmEventKind::RunCompleted
        )
    }

    fn on_event(&self, event: &AlmEvent) {
        match event {
            AlmEvent::MonthCompleted { month } => self.flush(*month),
            AlmEvent::RunCompleted { .. } => self.flush_remaining(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::common::ProjectionBasis;
    use actuarial_math::trace::{CalculationRecord, CyclePhase};
    use insurance_core::clickhouse_streaming::{CaptureClient, StreamingConfig, StreamingSender};
    use std::sync::Arc;

    #[test]
    fn trace_value_handler_drains_remaining_records_on_run_completed() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = Arc::new(CaptureClient::default());
        let sender = StreamingSender::new(rt.handle(), client.clone(), StreamingConfig::default());
        let collector = TraceCollector::new(std::collections::HashSet::from(["P1".to_string()]));

        collector.record(CalculationRecord::leaf(
            "P1",
            0,
            "opening_av",
            10_000.0,
            CyclePhase::ApplyPremium,
            ProjectionBasis::Current,
        ));
        collector.record(CalculationRecord::leaf(
            "P1",
            1,
            "coi_charge",
            25.0,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
        ));

        let handler = TraceValueStreamingHandler::new(
            Uuid::new_v4(),
            "test-sha".to_string(),
            sender.handle(),
            collector.clone(),
        );

        handler.on_event(&AlmEvent::MonthCompleted { month: 1 });
        handler.on_event(&AlmEvent::RunCompleted {
            projection_months: 1,
            elapsed: std::time::Duration::ZERO,
        });
        drop(handler);

        rt.block_on(sender.finish()).unwrap();
        assert!(
            collector.snapshot().is_empty(),
            "all buffered records must be drained"
        );

        let batches = client.trace_values.lock().unwrap();
        let total_rows: usize = batches.iter().map(Vec::len).sum();
        assert_eq!(
            total_rows, 2,
            "both month-1 and month-0 records must reach ClickHouse"
        );
    }
}
