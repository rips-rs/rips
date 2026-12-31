//! Thread-safe accumulator for [`CalculationRecord`]s produced during
//! policy projection.
//!
//! Mirrors the `DiagnosticCollector` pattern from `insurance-core`:
//! `Arc<Mutex<HashMap<scope_key, Vec<Record>>>>` so clones share
//! storage — critical for Rayon parallelism where the flexible engine
//! clones itself into worker threads.
//!
//! **Scope keys**
//!
//! Records are bucketed by a *scope key* rather than bare policy id
//! so three record shapes can coexist in one collector:
//!
//! - Per-policy records → key `"<policy_id>"` (e.g. `"101"`)
//! - Per-block aggregates → key `"block:<block_id>"`
//! - Per-holding records → key `"holding:<holding_id>"`
//!
//! The filter set uses these same prefixed keys. Callers who want to
//! opt a block or holding into tracing insert `"block:..."` /
//! `"holding:..."` strings; policy-side callers keep using bare ids.
//!
//! When no scope is in the filter, `should_record` short-circuits
//! before any allocation, so runs with tracing off pay no overhead
//! beyond a single `Option::is_none` check.
//!
//! ## Formula Catalog Accumulation (Slice 4)
//!
//! When `catalog_enabled = true` (set at construction time when
//! `write_calculation_trace = true`), the collector also maintains a
//! parallel `HashMap<(field, basis, phase), FormulaCatalogEntry>` that
//! is updated on the **first emission** of each unique key.  The ~200
//! first-emission inserts per run are negligible; all subsequent
//! calls for the same key short-circuit via `HashMap::entry(...).or_insert_with`.
//!
//! When `catalog_enabled = false` (the default for non-tracestore runs),
//! the catalog accumulation path is entirely skipped, paying zero
//! overhead.
//!
//! **Inner-loop and block records:**
//!
//! Inner-loop `FlexibleProductEngine` instances share the *same*
//! `TraceCollector` Arc via `set_trace_collector` on the `AlmOrchestrator`.
//! Their records route through the same `record()` path and accumulate
//! in the same catalog HashMap.  Per-policy inner-loop records are keyed
//! on their `policy_id` (e.g. `ReserveCompute` phase with
//! `basis = "guaranteed"`) and are included in the ClickHouse insert.
//!
//! Block-scoped and holding-scoped records (scope key prefix `"block:"`
//! / `"holding:"`) are **excluded** at the `ClickhouseTraceValue`
//! row-builder layer (`insurance-core/src/clickhouse_client.rs`) — they
//! are already captured via `block_asset_monthly` (Slice 3) and are not
//! part of the per-policy `policy_calculation_trace` table.  The catalog
//! HashMap does accumulate their entries (the key is
//! `(field, basis, phase)`, not `(scope, field, ...)`) so the formula
//! template is still recorded; callers can decide whether to persist
//! them to the catalog file.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use super::catalog::{FormulaCatalogEntry, StructuralInputRef};
use super::record::CalculationRecord;
use crate::common::ProjectionBasis;
use crate::trace::catalog::Catalog;
use crate::trace::record::CyclePhase;

/// Shared catalog storage type. Outer key is `(basis, phase)` (both `Copy`),
/// inner key is `field` so hot-path lookups probe `&str` without allocating.
type CatalogMap =
    Arc<Mutex<HashMap<(ProjectionBasis, CyclePhase), HashMap<String, FormulaCatalogEntry>>>>;

/// Accumulates calculation records during projection, bucketed by
/// policy. Typically registered as an `Option<TraceCollector>` field on
/// the flexible engine; clone-cheap so Rayon workers share storage.
#[derive(Clone)]
pub struct TraceCollector {
    /// policy_id -> ordered list of records (insertion order == month
    /// then field-emit-order within the month).
    records: Arc<Mutex<HashMap<String, Vec<CalculationRecord>>>>,
    /// Policies whose records should actually be stored. When empty,
    /// `record` is a no-op — this is what makes tracing opt-in per
    /// policy without threading a filter check through every arm of
    /// `execute_step`.
    filter: Arc<HashSet<String>>,
    /// Pre-split block ids (from `"block:<id>"` entries in `filter`) for O(1)
    /// `should_record_block` checks.
    block_filter: Arc<HashSet<String>>,
    /// Pre-split holding ids (from `"holding:<id>"` entries in `filter`) for O(1)
    /// `should_record_holding` checks.
    holding_filter: Arc<HashSet<String>>,
    /// Formula catalog: first-emission-per-key wins. Only populated when
    /// `catalog_enabled = true` so non-tracestore runs pay zero overhead.
    catalog: CatalogMap,
    /// Whether to accumulate formula catalog entries.  Set to `true` when
    /// the run has `write_calculation_trace = true`.
    catalog_enabled: bool,
}

fn split_prefixed_filters(filter: &HashSet<String>) -> (HashSet<String>, HashSet<String>) {
    let mut blocks = HashSet::new();
    let mut holdings = HashSet::new();
    for entry in filter {
        if let Some(b) = entry.strip_prefix("block:") {
            blocks.insert(b.to_string());
        } else if let Some(h) = entry.strip_prefix("holding:") {
            holdings.insert(h.to_string());
        }
    }
    (blocks, holdings)
}

impl TraceCollector {
    /// Create a collector that records **only** for policies in
    /// `filter`. Passing an empty set disables recording globally —
    /// use that when you want a collector object around but no actual
    /// capture (tests, dry-runs).
    ///
    /// `catalog_enabled` should be `true` when the run config has
    /// `write_calculation_trace = true` (tracestore Slice 4).  When
    /// `false`, formula catalog accumulation is skipped entirely and
    /// `unique_catalog_entries()` returns an empty `Catalog`.
    pub fn new(filter: HashSet<String>) -> Self {
        let (block_filter, holding_filter) = split_prefixed_filters(&filter);
        Self {
            records: Arc::new(Mutex::new(HashMap::new())),
            filter: Arc::new(filter),
            block_filter: Arc::new(block_filter),
            holding_filter: Arc::new(holding_filter),
            catalog: Arc::new(Mutex::new(HashMap::new())),
            catalog_enabled: false,
        }
    }

    /// Create a collector with formula-catalog accumulation enabled.
    ///
    /// Use this when `write_calculation_trace = true`.  The catalog
    /// HashMap accumulates exactly one entry per unique
    /// `(field, basis, phase)` key during the run; `unique_catalog_entries()`
    /// returns the sorted result for persistence.
    pub fn new_with_catalog(filter: HashSet<String>) -> Self {
        let (block_filter, holding_filter) = split_prefixed_filters(&filter);
        Self {
            records: Arc::new(Mutex::new(HashMap::new())),
            filter: Arc::new(filter),
            block_filter: Arc::new(block_filter),
            holding_filter: Arc::new(holding_filter),
            catalog: Arc::new(Mutex::new(HashMap::new())),
            catalog_enabled: true,
        }
    }

    /// Fast check used on the hot path before constructing a
    /// `CalculationRecord`. Returns false when the scope isn't being
    /// traced, letting callers skip the record construction entirely.
    ///
    /// Accepts either a bare policy id (`"101"`) or a prefixed scope
    /// key (`"block:SUL_Term"`, `"holding:CUSIP123"`). Callers that
    /// know their scope can use the convenience probes below.
    #[inline]
    pub fn should_record(&self, scope_key: &str) -> bool {
        self.filter.contains(scope_key)
    }

    /// Probe for a block scope in O(1) without allocation.
    #[inline]
    pub fn should_record_block(&self, block_id: &str) -> bool {
        self.block_filter.contains(block_id)
    }

    /// Probe for a holding scope in O(1) without allocation.
    #[inline]
    pub fn should_record_holding(&self, holding_id: &str) -> bool {
        self.holding_filter.contains(holding_id)
    }

    /// Append one record. Dispatches to the right bucket by inspecting
    /// `block_id` / `holding_id` / `policy_id` in that priority order.
    /// Checks the filter again defensively so callers who skip
    /// `should_record` (e.g. when writing explicit leaf records in
    /// bulk) stay safe.
    ///
    /// When `catalog_enabled = true`, also accumulates a catalog entry
    /// on the first emission of each `(field, basis, phase)` key.
    /// Subsequent records for the same key update neither the catalog
    /// entry (first-write-wins) nor incur extra allocations.
    pub fn record(&self, record: CalculationRecord) {
        let owned_key: Option<String> = if let Some(ref hid) = record.holding_id {
            if !self.holding_filter.contains(hid.as_str()) {
                return;
            }
            Some(format!("holding:{hid}"))
        } else if let Some(ref bid) = record.block_id {
            if !self.block_filter.contains(bid.as_str()) {
                return;
            }
            Some(format!("block:{bid}"))
        } else {
            if record.policy_id.is_empty() || !self.filter.contains(record.policy_id.as_str()) {
                return;
            }
            None
        };

        // Accumulate catalog entry on first emission per (field, basis, phase).
        // Gated on catalog_enabled to avoid mutex overhead on non-tracestore runs.
        // Probes by borrowed `&str` so hits allocate zero Strings.
        if self.catalog_enabled {
            let mut guard = self.catalog.lock().expect("catalog lock poisoned");
            let inner = guard.entry((record.basis, record.phase)).or_default();
            if !inner.contains_key(record.field.as_str()) {
                let entry = FormulaCatalogEntry {
                    field: record.field.clone(),
                    basis: record.basis,
                    phase: record.phase,
                    formula_template: record.formula.clone().unwrap_or_default(),
                    structural_inputs: record
                        .inputs
                        .iter()
                        .map(StructuralInputRef::from_input_ref)
                        .collect(),
                    note_template: record.note.clone().unwrap_or_default(),
                };
                inner.insert(record.field.clone(), entry);
            }
        }

        let mut map = self.records.lock().expect("trace lock poisoned");
        match owned_key {
            Some(key) => map.entry(key).or_default().push(record),
            None => {
                if let Some(bucket) = map.get_mut(record.policy_id.as_str()) {
                    bucket.push(record);
                } else {
                    let key = record.policy_id.clone();
                    map.insert(key, vec![record]);
                }
            }
        }
    }

    /// Number of policies with at least one recorded row.
    pub fn policy_count(&self) -> usize {
        self.records.lock().expect("trace lock poisoned").len()
    }

    /// Total number of records across all policies.
    pub fn total_records(&self) -> usize {
        self.records
            .lock()
            .expect("trace lock poisoned")
            .values()
            .map(|v| v.len())
            .sum()
    }

    /// Returns a clone of the full records map. Useful for tests and
    /// for the JSONL writer (which takes a `&HashMap`).
    pub fn snapshot(&self) -> HashMap<String, Vec<CalculationRecord>> {
        self.records.lock().expect("trace lock poisoned").clone()
    }

    /// Consume the collector and return the accumulated records.
    /// Panics if other clones still hold references.
    pub fn into_records(self) -> HashMap<String, Vec<CalculationRecord>> {
        Arc::try_unwrap(self.records)
            .expect("TraceCollector has outstanding Arc references")
            .into_inner()
            .expect("trace lock poisoned")
    }

    /// Remove all records with `record.month == target_month` from the
    /// internal map and return them, keyed by scope. Records for other
    /// months are left in place. Used by the per-month tracestore
    /// streamer (Plan 2 Phase 2b — see `docs/planning/scaling.md`):
    /// drains the just-completed month's records on `MonthCompleted`
    /// so memory stays bounded across long runs.
    ///
    /// Returns an empty map when the collector has no records for the
    /// target month (typical for non-projection events like
    /// `RunStarted` or `RunCompleted`).
    ///
    /// Drains matching records in place via `Vec::extract_if` so non-matching
    /// records remain in their existing allocation without per-month reallocation.
    pub fn drain_for_month(&self, target_month: u32) -> HashMap<String, Vec<CalculationRecord>> {
        let mut map = self.records.lock().expect("trace lock poisoned");
        let mut out: HashMap<String, Vec<CalculationRecord>> = HashMap::new();
        map.retain(|scope, records| {
            if records.is_empty() {
                return false;
            }
            if records.iter().all(|r| r.month == target_month) {
                let taken = std::mem::take(records);
                out.insert(scope.clone(), taken);
                return false;
            }
            let matching: Vec<CalculationRecord> = records
                .extract_if(.., |r| r.month == target_month)
                .collect();
            if !matching.is_empty() {
                out.insert(scope.clone(), matching);
            }
            !records.is_empty()
        });
        out
    }

    /// Remove all records with `record.month == target_month` and return them
    /// in a single flat `Vec<CalculationRecord>` without cloning scope keys or
    /// building an intermediate `HashMap`. Emptied buckets are pruned in place
    /// so terminated policies are never rescanned in subsequent months.
    pub fn drain_for_month_flat(&self, target_month: u32) -> Vec<CalculationRecord> {
        let mut map = self.records.lock().expect("trace lock poisoned");
        let mut out = Vec::new();
        map.retain(|_, records| {
            if records.is_empty() {
                return false;
            }
            if records.iter().all(|r| r.month == target_month) {
                if out.is_empty() {
                    out = std::mem::take(records);
                } else {
                    out.append(records);
                }
                return false;
            }
            out.extend(records.extract_if(.., |r| r.month == target_month));
            !records.is_empty()
        });
        out
    }

    /// Remove and return all remaining buffered records across every scope and
    /// month in a single flat `Vec<CalculationRecord>`. Intended for end-of-run
    /// defensive draining so records tagged with a sentinel or zero month are
    /// never silently dropped after the last `MonthCompleted`.
    pub fn drain_all_flat(&self) -> Vec<CalculationRecord> {
        let mut map = self.records.lock().expect("trace lock poisoned");
        let total: usize = map.values().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for (_, mut records) in map.drain() {
            out.append(&mut records);
        }
        out
    }

    /// Re-label the month of every record under `scope` (a `policy_id`)
    /// currently at `from_month` to `to_month`.
    ///
    /// The flexible engine stamps each cycle's records with the policy's
    /// duration month (`policy_month`). For an aged inforce policy in the
    /// ALM, that duration diverges from the calendar projection month
    /// (`alm_month`) the per-month streamer drains by, so the records would
    /// land on the wrong grid. The ALM calls this immediately after a
    /// policy's cycle to map that one cycle's records (`from_month =
    /// policy_month`) onto the calendar grid (`to_month = alm_month`). Each
    /// `policy_month` occurs exactly once per policy, so the match is precise.
    /// A no-op when `from_month == to_month` (new business) or the scope is
    /// absent.
    pub fn relabel_month(&self, scope: &str, from_month: u32, to_month: u32) {
        if from_month == to_month {
            return;
        }
        if let Ok(mut map) = self.records.lock()
            && let Some(records) = map.get_mut(scope)
        {
            for r in records.iter_mut() {
                if r.month == from_month {
                    r.month = to_month;
                }
            }
        }
    }

    /// Returns the filter set — useful for callers who want to check
    /// whether tracing is globally on before building a record.
    pub fn filter(&self) -> &HashSet<String> {
        &self.filter
    }

    /// Returns true when the filter set is empty. An "empty" collector
    /// records nothing; callers can skip instrumentation entirely.
    pub fn is_disabled(&self) -> bool {
        self.filter.is_empty()
    }

    /// Returns whether formula catalog accumulation is enabled on this
    /// collector. `true` when constructed with [`Self::new_with_catalog`].
    pub fn is_catalog_enabled(&self) -> bool {
        self.catalog_enabled
    }

    /// Build the sorted [`Catalog`] from all accumulated entries.
    ///
    /// Returns an empty `Catalog` when `catalog_enabled = false` (i.e.
    /// catalog accumulation was not requested at construction).
    ///
    /// Entries are sorted by `(field, basis, phase)` for deterministic
    /// TOML output. This is a snapshot — subsequent `record()` calls
    /// may add new entries; call this once at end-of-run.
    pub fn unique_catalog_entries(&self) -> Catalog {
        let guard = self.catalog.lock().expect("catalog lock poisoned");
        let mut entries: Vec<FormulaCatalogEntry> = guard
            .values()
            .flat_map(|inner| inner.values())
            .cloned()
            .collect();
        entries.sort_by(|a, b| {
            a.field
                .cmp(&b.field)
                .then_with(|| a.basis.as_str().cmp(b.basis.as_str()))
                .then_with(|| a.phase.as_str().cmp(b.phase.as_str()))
        });
        Catalog { entries }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ProjectionBasis;
    use crate::trace::record::{CalculationRecord, CyclePhase, InputRef};

    fn leaf(policy_id: &str, month: u32, field: &str, value: f64) -> CalculationRecord {
        CalculationRecord::leaf(
            policy_id,
            month,
            field,
            value,
            CyclePhase::State,
            ProjectionBasis::Current,
        )
    }

    #[test]
    fn records_only_for_filtered_policies() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        let collector = TraceCollector::new(filter);

        assert!(collector.should_record("1001"));
        assert!(!collector.should_record("9999"));

        collector.record(leaf("1001", 1, "av", 1000.0));
        collector.record(leaf("9999", 1, "av", 2000.0)); // defensive drop

        assert_eq!(collector.policy_count(), 1);
        assert_eq!(collector.total_records(), 1);
    }

    #[test]
    fn relabel_month_moves_one_policys_records_onto_the_calendar_grid() {
        // An aged inforce policy emits cycle records at policy_month 17 while
        // the calendar projection month is 1; relabel maps that policy's 17 → 1
        // without touching another policy that legitimately sits at month 17.
        let mut filter = HashSet::new();
        filter.insert("aged".to_string());
        filter.insert("other".to_string());
        let collector = TraceCollector::new(filter);

        collector.record(leaf("aged", 17, "av", 1000.0));
        collector.record(leaf("aged", 18, "av", 1100.0)); // a later cycle, untouched
        collector.record(leaf("other", 17, "av", 2000.0)); // different policy, untouched

        collector.relabel_month("aged", 17, 1);

        // The aged policy's month-17 record now drains at calendar month 1.
        let at1 = collector.drain_for_month(1);
        assert_eq!(at1.get("aged").map(|v| v.len()), Some(1));
        assert!(!at1.contains_key("other"));

        // Month 17 now holds only the other policy (the aged 17 was moved; the
        // aged 18 is a different month).
        let at17 = collector.drain_for_month(17);
        assert_eq!(at17.get("other").map(|v| v.len()), Some(1));
        assert!(!at17.contains_key("aged"));
    }

    #[test]
    fn relabel_month_is_a_noop_when_from_equals_to() {
        let mut filter = HashSet::new();
        filter.insert("nb".to_string());
        let collector = TraceCollector::new(filter);
        collector.record(leaf("nb", 5, "av", 1.0));
        collector.relabel_month("nb", 5, 5); // new business: policy_month == alm_month
        assert_eq!(
            collector.drain_for_month(5).get("nb").map(|v| v.len()),
            Some(1)
        );
    }

    #[test]
    fn empty_filter_disables_recording() {
        let collector = TraceCollector::new(HashSet::new());
        assert!(collector.is_disabled());
        assert!(!collector.should_record("1001"));

        collector.record(leaf("1001", 1, "av", 1000.0));
        assert_eq!(collector.total_records(), 0);
    }

    #[test]
    fn clone_shares_storage() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        let c1 = TraceCollector::new(filter);
        let c2 = c1.clone();

        c1.record(leaf("1001", 1, "av", 1000.0));
        c2.record(leaf("1001", 2, "av", 1100.0));

        assert_eq!(c1.total_records(), 2);
        assert_eq!(c2.total_records(), 2);
    }

    #[test]
    fn rayon_parallel_appends_are_safe() {
        use rayon::prelude::*;

        let mut filter = HashSet::new();
        for i in 0..10 {
            filter.insert(format!("P{i}"));
        }
        let collector = TraceCollector::new(filter);

        (0..10).into_par_iter().for_each(|i| {
            let pid = format!("P{i}");
            for month in 1..=360 {
                collector.record(leaf(&pid, month, "av", 1000.0 + month as f64));
            }
        });

        assert_eq!(collector.policy_count(), 10);
        assert_eq!(collector.total_records(), 10 * 360);
    }

    #[test]
    fn routes_block_scoped_records_to_block_bucket() {
        let mut filter = HashSet::new();
        filter.insert("block:SUL_Term".to_string());
        let collector = TraceCollector::new(filter);

        assert!(collector.should_record_block("SUL_Term"));
        assert!(!collector.should_record_block("GUL"));

        collector.record(CalculationRecord::block_leaf(
            "SUL_Term",
            12,
            "earned_rate",
            0.045,
            CyclePhase::Asset,
            ProjectionBasis::Current,
        ));
        // A policy record for a non-flagged policy must be dropped —
        // the collector's filter only has the block scope key.
        collector.record(CalculationRecord::leaf(
            "101",
            12,
            "premium",
            100.0,
            CyclePhase::ApplyPremium,
            ProjectionBasis::Current,
        ));

        let snap = collector.snapshot();
        assert_eq!(snap.len(), 1);
        assert!(snap.contains_key("block:SUL_Term"));
        assert!(!snap.contains_key("101"));
    }

    #[test]
    fn routes_holding_scoped_records_to_holding_bucket() {
        let mut filter = HashSet::new();
        filter.insert("holding:CUSIP123".to_string());
        let collector = TraceCollector::new(filter);

        collector.record(CalculationRecord::holding_leaf(
            "CUSIP123",
            "SUL_Term",
            6,
            "par_value",
            1_000_000.0,
            CyclePhase::Asset,
            ProjectionBasis::Current,
        ));

        let snap = collector.snapshot();
        assert_eq!(snap.len(), 1);
        assert!(snap.contains_key("holding:CUSIP123"));
        assert_eq!(snap["holding:CUSIP123"].len(), 1);
    }

    #[test]
    fn snapshot_is_non_consuming() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        let collector = TraceCollector::new(filter);

        collector.record(leaf("1001", 1, "av", 1000.0));
        let snap = collector.snapshot();
        assert_eq!(snap.get("1001").unwrap().len(), 1);

        // collector still usable
        collector.record(leaf("1001", 2, "av", 1100.0));
        assert_eq!(collector.total_records(), 2);
    }

    #[test]
    fn drain_for_month_extracts_only_target_month() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        filter.insert("1002".to_string());
        let collector = TraceCollector::new(filter);

        // Two policies × three months each
        for &policy in &["1001", "1002"] {
            for month in 1..=3 {
                collector.record(leaf(policy, month, "av", 1000.0 * month as f64));
            }
        }
        assert_eq!(collector.total_records(), 6);

        // Drain month 2 — should pull one record per policy
        let drained = collector.drain_for_month(2);
        assert_eq!(drained.len(), 2);
        for records in drained.values() {
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].month, 2);
        }
        // Remaining records are months 1 and 3
        assert_eq!(collector.total_records(), 4);
        let snap = collector.snapshot();
        for records in snap.values() {
            assert!(records.iter().all(|r| r.month != 2));
            assert_eq!(records.len(), 2);
        }
    }

    #[test]
    fn drain_for_month_returns_empty_when_no_match() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        let collector = TraceCollector::new(filter);

        collector.record(leaf("1001", 1, "av", 1000.0));
        collector.record(leaf("1001", 2, "av", 2000.0));

        let drained = collector.drain_for_month(99);
        assert!(drained.is_empty());
        // Original records untouched
        assert_eq!(collector.total_records(), 2);
    }

    // ── T-4.6: catalog accumulation tests ─────────────────────────────────

    #[test]
    fn trace_collector_records_unique_catalog_entries() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        let tc = TraceCollector::new_with_catalog(filter);

        // Two records with the same (field, basis, phase) — only one catalog entry
        let r1 = CalculationRecord::leaf(
            "1001",
            1,
            "coi_charge",
            100.0,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
        );
        let r2 = CalculationRecord::leaf(
            "1001",
            2,
            "coi_charge",
            200.0,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
        );
        // Different basis → separate entry
        let r3 = CalculationRecord::leaf(
            "1001",
            1,
            "coi_charge",
            300.0,
            CyclePhase::DeductCoi,
            ProjectionBasis::Guaranteed,
        );

        tc.record(r1);
        tc.record(r2);
        tc.record(r3);

        let cat = tc.unique_catalog_entries();
        assert_eq!(
            cat.entries.len(),
            2,
            "current + guaranteed for same field/phase"
        );
        assert_eq!(tc.total_records(), 3);
    }

    #[test]
    fn catalog_not_accumulated_when_disabled() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        let tc = TraceCollector::new(filter); // catalog_enabled = false

        tc.record(leaf("1001", 1, "coi_charge", 100.0));
        tc.record(leaf("1001", 2, "coi_charge", 200.0));

        let cat = tc.unique_catalog_entries();
        assert!(
            cat.entries.is_empty(),
            "catalog should be empty when disabled"
        );
    }

    #[test]
    fn catalog_captures_formula_from_first_derived_record() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        let tc = TraceCollector::new_with_catalog(filter);

        // First record: has formula
        let r1 = CalculationRecord::derived(
            "1001",
            1,
            "coi_charge",
            100.0,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
            "coi_charge = {nar} * {rate}",
            vec![
                InputRef::calc("nar", 50000.0, "1001", 1, "naar"),
                InputRef::assumption("rate", 0.001, "coi", "age_40_year_1"),
            ],
        );
        // Second record for same key: formula would be different, but first wins
        let r2 = CalculationRecord::derived(
            "1001",
            2,
            "coi_charge",
            200.0,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
            "SHOULD_NOT_WIN",
            vec![],
        );

        tc.record(r1);
        tc.record(r2);

        let cat = tc.unique_catalog_entries();
        assert_eq!(cat.entries.len(), 1);
        assert_eq!(
            cat.entries[0].formula_template,
            "coi_charge = {nar} * {rate}"
        );
        assert_eq!(cat.entries[0].structural_inputs.len(), 2);
    }

    #[test]
    fn catalog_clone_shares_catalog_storage() {
        let mut filter = HashSet::new();
        filter.insert("1001".to_string());
        filter.insert("1002".to_string());

        let c1 = TraceCollector::new_with_catalog(filter);
        let c2 = c1.clone();

        // c1 records coi_charge
        c1.record(leaf("1001", 1, "coi_charge", 100.0));
        // c2 records premium — should be visible in c1's catalog
        c2.record(CalculationRecord::leaf(
            "1002",
            1,
            "premium",
            500.0,
            CyclePhase::ApplyPremium,
            ProjectionBasis::Current,
        ));

        // Both collectors share the same catalog Arc
        let cat = c1.unique_catalog_entries();
        assert_eq!(
            cat.entries.len(),
            2,
            "catalog shared between c1 and c2 clones"
        );
    }

    #[test]
    fn drain_all_flat_empties_remaining_months_and_scopes() {
        let collector =
            TraceCollector::new(HashSet::from(["1001".to_string(), "1002".to_string()]));
        collector.record(leaf("1001", 0, "opening_av", 10_000.0));
        collector.record(leaf("1001", 1, "coi_charge", 50.0));
        collector.record(leaf("1002", 99, "sentinel_adj", 12.5));

        let m1 = collector.drain_for_month_flat(1);
        assert_eq!(m1.len(), 1);

        let rest = collector.drain_all_flat();
        assert_eq!(rest.len(), 2);
        assert!(collector.drain_all_flat().is_empty());
        assert!(collector.snapshot().is_empty());
    }
}
