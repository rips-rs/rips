//! Calculation trace — per-policy DAG of every value the engine computes.
//!
//! Stage 2 of the calculation trace viewer
//! (`docs/planning/calculation_trace_viewer.md`): each record carries
//! a formula and input references so an actuary can walk from any
//! displayed value to the assumptions and state that produced it.
//!
//! Stage 1 (the flat CSV rollforward) lives in
//! `common/manifest.rs::write_trace_csvs`. Stage 3 (the interactive
//! drill-down viewer on rips-server's audit portal) is planned.
//!
//! ## Formula Catalog (Slice 4)
//!
//! The `catalog` sub-module stores the formula-template / structural-input
//! side of the trace separately from the per-row values.  Values live in
//! ClickHouse (`policy_calculation_trace`); catalog entries live in
//! `data/calculation_formulas/{engine_version}/catalog.toml`.

pub mod catalog;
pub mod collector;
pub mod record;

pub use catalog::{Catalog, FormulaCatalogEntry, StructuralInputRef};
pub use collector::TraceCollector;
pub use record::{CalculationRecord, CyclePhase, InputRef, InputSource, TableLookup};
