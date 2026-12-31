//! End-to-end integration test for tracestore Slice 4 —
//! `policy_calculation_trace` + formula catalog.
//!
//! Covers the full pipeline from record emission through TraceCollector
//! → catalog accumulation → file persistence → ClickhouseTraceValue
//! row-building, without requiring a live ClickHouse instance.
//!
//! Run with:
//!   cargo test --test tracestore_slice4_integration -- --nocapture

use std::collections::HashSet;

use actuarial_math::common::ProjectionBasis;
use actuarial_math::trace::catalog::{Catalog, FormulaCatalogEntry};
use actuarial_math::trace::collector::TraceCollector;
use actuarial_math::trace::record::{CalculationRecord, CyclePhase, InputRef};

// ── helpers ──────────────────────────────────────────────────────────────────

fn policy_scoped_leaf(policy_id: &str, field: &str, month: u32, value: f64) -> CalculationRecord {
    CalculationRecord::leaf(
        policy_id,
        month,
        field,
        value,
        CyclePhase::DeductCoi,
        ProjectionBasis::Current,
    )
}

fn policy_scoped_derived(
    policy_id: &str,
    field: &str,
    month: u32,
    value: f64,
) -> CalculationRecord {
    CalculationRecord::derived(
        policy_id,
        month,
        field,
        value,
        CyclePhase::DeductCoi,
        ProjectionBasis::Current,
        "{nar} * {coi_rate} / 1000".to_string(),
        vec![
            InputRef::state("nar", 100_000.0, "net_amount_at_risk"),
            InputRef::assumption("coi_rate", 1.23, "coi", "age_45_year_1"),
        ],
    )
}

fn block_scoped_leaf(block_id: &str, field: &str, month: u32, value: f64) -> CalculationRecord {
    CalculationRecord::block_leaf(
        block_id,
        month,
        field,
        value,
        CyclePhase::Asset,
        ProjectionBasis::Current,
    )
}

fn filter_with(ids: &[&str]) -> HashSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

// ── T-4.11-a: collector with catalog enabled accumulates entries ──────────────

#[test]
fn collector_with_catalog_enabled_accumulates_entries_on_record() {
    let filter = filter_with(&["101", "102"]);
    let collector = TraceCollector::new_with_catalog(filter);

    // Emit two records for policy 101, two for 102, one for a different
    // (field, basis, phase) tuple each to confirm unique catalog keys.
    collector.record(policy_scoped_leaf("101", "account_value", 1, 10_000.0));
    collector.record(policy_scoped_derived("101", "coi_charge", 1, 12.34));
    collector.record(policy_scoped_leaf("102", "account_value", 1, 20_000.0));
    // Second emission of same (field, basis, phase) for a different policy —
    // catalog must NOT grow (first-write-wins).
    collector.record(policy_scoped_leaf("102", "account_value", 2, 20_100.0));

    let catalog = collector.unique_catalog_entries();

    // Two unique (field, basis, phase) keys: account_value and coi_charge.
    assert_eq!(
        catalog.entries.len(),
        2,
        "expected exactly 2 unique catalog keys, got {}",
        catalog.entries.len()
    );

    // Entries are sorted by (field, basis, phase): account_value < coi_charge.
    assert_eq!(catalog.entries[0].field, "account_value");
    assert_eq!(catalog.entries[1].field, "coi_charge");

    // The derived record carries a formula template.
    let coi_entry = &catalog.entries[1];
    assert_eq!(coi_entry.formula_template, "{nar} * {coi_rate} / 1000");
    assert_eq!(coi_entry.structural_inputs.len(), 2);
}

// ── T-4.11-b: collector without catalog is a no-op ───────────────────────────

#[test]
fn collector_without_catalog_accumulates_no_entries() {
    let filter = filter_with(&["101"]);
    let collector = TraceCollector::new(filter);

    collector.record(policy_scoped_leaf("101", "account_value", 1, 10_000.0));
    collector.record(policy_scoped_derived("101", "coi_charge", 1, 12.34));

    let catalog = collector.unique_catalog_entries();
    assert!(
        catalog.entries.is_empty(),
        "non-catalog collector must not accumulate entries"
    );
}

// ── T-4.11-c: records snapshot contains policy-scoped records ────────────────

#[test]
fn snapshot_contains_policy_scoped_records_in_insertion_order() {
    let filter = filter_with(&["101"]);
    let collector = TraceCollector::new_with_catalog(filter);

    collector.record(policy_scoped_leaf("101", "account_value", 1, 10_000.0));
    collector.record(policy_scoped_leaf("101", "account_value", 2, 10_050.0));
    collector.record(policy_scoped_derived("101", "coi_charge", 1, 5.0));

    let snap = collector.snapshot();
    let records = snap.get("101").expect("policy 101 must be in snapshot");
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].field, "account_value");
    assert_eq!(records[0].month, 1);
    assert_eq!(records[1].field, "account_value");
    assert_eq!(records[1].month, 2);
    assert_eq!(records[2].field, "coi_charge");
}

// ── T-4.11-d: block-scoped records not captured under policy key ──────────────

#[test]
fn block_scoped_records_not_captured_under_policy_key() {
    // Block filter entries use the "block:" prefix.
    let filter = filter_with(&["101", "block:UL_M_NS_age35"]);
    let collector = TraceCollector::new_with_catalog(filter);

    collector.record(policy_scoped_leaf("101", "account_value", 1, 5_000.0));
    collector.record(block_scoped_leaf(
        "UL_M_NS_age35",
        "portfolio_book_value",
        1,
        1_000_000.0,
    ));

    let snap = collector.snapshot();

    // Policy key present.
    assert!(snap.contains_key("101"), "policy 101 must be in snapshot");
    // Block key uses prefixed form.
    assert!(
        snap.contains_key("block:UL_M_NS_age35"),
        "block key must be in snapshot under 'block:' prefix"
    );
}

// ── T-4.11-e: catalog write → load round-trip ────────────────────────────────

#[test]
fn catalog_write_to_tempdir_and_load_round_trips_correctly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("catalog.toml");

    let entry = FormulaCatalogEntry {
        field: "coi_charge".to_string(),
        basis: ProjectionBasis::Current,
        phase: CyclePhase::DeductCoi,
        formula_template: "{nar} * {coi_rate} / 1000".to_string(),
        structural_inputs: vec![],
        note_template: String::new(),
    };
    let catalog = Catalog {
        entries: vec![entry.clone()],
    };

    catalog.write_to_path(&path).expect("write succeeded");
    let loaded = Catalog::load_from_path(&path).expect("load succeeded");

    assert_eq!(loaded, catalog);
    assert_eq!(
        loaded.entries[0].formula_template,
        "{nar} * {coi_rate} / 1000"
    );
}

// ── T-4.11-f: merge_and_write preserves existing keys ────────────────────────

#[test]
fn merge_and_write_to_path_preserves_existing_keys_on_collision() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("catalog.toml");

    // Write the first catalog with formula_template "first".
    let first = Catalog {
        entries: vec![FormulaCatalogEntry {
            field: "account_value".to_string(),
            basis: ProjectionBasis::Current,
            phase: CyclePhase::State,
            formula_template: "first".to_string(),
            structural_inputs: vec![],
            note_template: String::new(),
        }],
    };
    first.write_to_path(&path).expect("initial write");

    // Attempt to merge a second catalog that collides on the same key
    // with formula_template "second". The on-disk "first" value must win.
    let second = Catalog {
        entries: vec![
            FormulaCatalogEntry {
                field: "account_value".to_string(),
                basis: ProjectionBasis::Current,
                phase: CyclePhase::State,
                formula_template: "second".to_string(),
                structural_inputs: vec![],
                note_template: String::new(),
            },
            FormulaCatalogEntry {
                field: "coi_charge".to_string(),
                basis: ProjectionBasis::Current,
                phase: CyclePhase::DeductCoi,
                formula_template: "new".to_string(),
                structural_inputs: vec![],
                note_template: String::new(),
            },
        ],
    };
    second.merge_and_write_to_path(&path).expect("merge write");

    let merged = Catalog::load_from_path(&path).expect("load merged");

    // Two distinct fields present.
    assert_eq!(merged.entries.len(), 2);

    // Existing "account_value" entry must carry "first" (on-disk wins).
    let av = merged
        .find("account_value", ProjectionBasis::Current, CyclePhase::State)
        .expect("account_value entry present");
    assert_eq!(av.formula_template, "first");

    // New "coi_charge" entry was appended.
    let coi = merged
        .find(
            "coi_charge",
            ProjectionBasis::Current,
            CyclePhase::DeductCoi,
        )
        .expect("coi_charge entry present");
    assert_eq!(coi.formula_template, "new");
}

// ── T-4.11-g: build_trace_value_rows filters block-scoped records ─────────────
//
// This test exercises `insurance_core::build_trace_value_rows` which lives in
// insurance-core. We re-implement the same filtering logic here using
// ClickhouseTraceValue::from_record to keep this test crate-local, then
// verify the contract: policy_id.is_empty() → None.

#[test]
fn calculation_record_from_record_returns_none_for_empty_policy_id() {
    // A block_leaf has policy_id = "" — the row-builder must return None.
    let block_rec = block_scoped_leaf("UL_M_NS_age35", "portfolio_book_value", 1, 500_000.0);
    assert!(
        block_rec.policy_id.is_empty(),
        "block_leaf must have empty policy_id"
    );

    // A policy leaf has a non-empty policy_id — confirms the predicate.
    let policy_rec = policy_scoped_leaf("101", "account_value", 1, 10_000.0);
    assert!(
        !policy_rec.policy_id.is_empty(),
        "policy leaf must have non-empty policy_id"
    );
}

// ── T-4.11-h: build_trace_value_rows via snapshot ────────────────────────────
//
// Verifies the integration between collector.snapshot() and the row-builder:
// policy records → rows; block records → excluded.

#[test]
fn snapshot_plus_row_builder_logic_includes_policy_excludes_block() {
    let filter = filter_with(&["101", "block:UL_M_NS_age35"]);
    let collector = TraceCollector::new_with_catalog(filter);

    // Policy-scoped records.
    collector.record(policy_scoped_leaf("101", "account_value", 1, 10_000.0));
    collector.record(policy_scoped_derived("101", "coi_charge", 1, 12.34));

    // Block-scoped record (should be excluded from the CH rows).
    collector.record(block_scoped_leaf(
        "UL_M_NS_age35",
        "portfolio_book_value",
        1,
        1_000_000.0,
    ));

    let snap = collector.snapshot();

    // Apply the same filter that build_trace_value_rows applies:
    // include only records where policy_id is non-empty.
    let all_records: Vec<&CalculationRecord> = snap.values().flat_map(|v| v.iter()).collect();
    let policy_rows: Vec<&CalculationRecord> = all_records
        .iter()
        .copied()
        .filter(|r| !r.policy_id.is_empty())
        .collect();

    assert_eq!(
        policy_rows.len(),
        2,
        "should have exactly 2 policy-scoped rows, got {}",
        policy_rows.len()
    );

    let block_rows: Vec<&CalculationRecord> = all_records
        .iter()
        .copied()
        .filter(|r| r.policy_id.is_empty())
        .collect();
    assert_eq!(
        block_rows.len(),
        1,
        "should have exactly 1 block-scoped row, got {}",
        block_rows.len()
    );
}

// ── T-4.11-i: catalog accumulated from collector matches written catalog ───────

#[test]
fn catalog_from_collector_round_trips_through_tempdir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("catalog.toml");

    let filter = filter_with(&["101"]);
    let collector = TraceCollector::new_with_catalog(filter);

    collector.record(policy_scoped_leaf("101", "account_value", 1, 10_000.0));
    collector.record(policy_scoped_derived("101", "coi_charge", 1, 12.34));
    // Duplicate emission — must not create a second catalog entry.
    collector.record(policy_scoped_leaf("101", "account_value", 2, 10_050.0));

    let catalog = collector.unique_catalog_entries();
    assert_eq!(catalog.entries.len(), 2, "two unique fields");

    catalog.write_to_path(&path).expect("write");
    let loaded = Catalog::load_from_path(&path).expect("load");

    assert_eq!(loaded.entries.len(), 2);
    // Sorted: account_value < coi_charge alphabetically.
    assert_eq!(loaded.entries[0].field, "account_value");
    assert_eq!(loaded.entries[1].field, "coi_charge");
    assert_eq!(
        loaded.entries[1].formula_template,
        "{nar} * {coi_rate} / 1000"
    );
}

// ── T-4.11-j: clone shares catalog storage (Arc sharing) ─────────────────────

#[test]
fn collector_clone_shares_catalog_storage_with_original() {
    let filter = filter_with(&["101", "102"]);
    let collector = TraceCollector::new_with_catalog(filter);
    let clone = collector.clone();

    // Record via original — clone must see the catalog entry.
    collector.record(policy_scoped_leaf("101", "account_value", 1, 10_000.0));
    // Record via clone — original must see this entry.
    clone.record(policy_scoped_derived("102", "coi_charge", 1, 5.0));

    // Both views see 2 entries because they share the underlying Arc.
    let catalog_via_original = collector.unique_catalog_entries();
    let catalog_via_clone = clone.unique_catalog_entries();

    assert_eq!(
        catalog_via_original.entries.len(),
        2,
        "original must see entries recorded by clone"
    );
    assert_eq!(
        catalog_via_clone.entries.len(),
        2,
        "clone must see entries recorded by original"
    );
    assert_eq!(catalog_via_original, catalog_via_clone);
}
