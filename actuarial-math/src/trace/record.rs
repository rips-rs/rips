//! Types describing a single calculation in the policy-projection DAG.
//!
//! One [`CalculationRecord`] is emitted per (policy, month, field) the
//! engine computes, carrying the formula that produced the value and
//! references to every input. Readers can walk the graph by resolving
//! each [`InputRef`] whose source is `Calc { policy_id, month, field }`
//! back to another record; leaves (`Assumption`, `Inforce`, `Scenario`,
//! `State`, `Literal`) stop the walk.
//!
//! See `docs/planning/calculation_trace_viewer.md` for the full design.

use serde::{Deserialize, Serialize};

use crate::common::ProjectionBasis;

// ============================================================================
// CyclePhase
// ============================================================================

/// Which projection phase produced a record. Mostly mirrors
/// `CycleStep`, with extra variants for non-cycle leaves (the engine
/// produces records for state, assumptions, and scenarios that are
/// sources rather than step outputs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CyclePhase {
    EnforceTaxLimits,
    ApplyPremium,
    EvaluateNlg,
    CalcDeathBenefit,
    CalcNaar,
    DeductCoi,
    DeductExpenses,
    DeductSurrenderCharges,
    CreditInterest,
    ApplyMortality,
    ApplyLapse,
    ApplyOtherDecrements,
    MaintainLoan,
    ProcessWithdrawal,
    CalcSurrenderValue,
    Evaluate7702,
    RecordEom,
    // -- Non-cycle leaves --
    /// A value copied from beginning-of-month PolicyState (no computation).
    State,
    /// An input drawn from inforce data (issue_age, face_amount, etc.).
    Inforce,
    /// A value looked up from an assumption table (mortality, lapse, COI).
    Assumption,
    /// A value drawn from a scenario path (credited rate, earned rate).
    Scenario,
    /// A value emitted by the ALM orchestrator about the block-level
    /// asset or liability aggregate, or about a specific holding.
    /// Used for Phase 1 asset-side trace
    /// (`docs/planning/calculation_trace_viewer.md` Phase 1).
    Asset,
    /// A block-level liability aggregate (total premium, total claims,
    /// inforce count, etc.) — the counterpart ribbon for the
    /// holding-side trace.
    BlockLiability,
    /// A reserve breakdown component (NSL, floor value, offset, scenario
    /// reserve, etc.) emitted by the recipe-driven dispatcher when an
    /// audit-flagged policy's basis is computed via
    /// `compute_reserve_breakdown`. Gated on the same audit set as
    /// every other phase.
    ReserveCompute,
}

impl CyclePhase {
    /// Static variant name matching `Debug` / ClickHouse `phase` column values
    /// without `format!("{:?}", phase)` heap allocation.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EnforceTaxLimits => "EnforceTaxLimits",
            Self::ApplyPremium => "ApplyPremium",
            Self::EvaluateNlg => "EvaluateNlg",
            Self::CalcDeathBenefit => "CalcDeathBenefit",
            Self::CalcNaar => "CalcNaar",
            Self::DeductCoi => "DeductCoi",
            Self::DeductExpenses => "DeductExpenses",
            Self::DeductSurrenderCharges => "DeductSurrenderCharges",
            Self::CreditInterest => "CreditInterest",
            Self::ApplyMortality => "ApplyMortality",
            Self::ApplyLapse => "ApplyLapse",
            Self::ApplyOtherDecrements => "ApplyOtherDecrements",
            Self::MaintainLoan => "MaintainLoan",
            Self::ProcessWithdrawal => "ProcessWithdrawal",
            Self::CalcSurrenderValue => "CalcSurrenderValue",
            Self::Evaluate7702 => "Evaluate7702",
            Self::RecordEom => "RecordEom",
            Self::State => "State",
            Self::Inforce => "Inforce",
            Self::Assumption => "Assumption",
            Self::Scenario => "Scenario",
            Self::Asset => "Asset",
            Self::BlockLiability => "BlockLiability",
            Self::ReserveCompute => "ReserveCompute",
        }
    }
}

// ============================================================================
// InputSource
// ============================================================================

/// Where a single input came from. `Calc` is a click-through reference
/// to another [`CalculationRecord`] in the same run; all other variants
/// are leaves that stop the drill-down.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputSource {
    /// Another record in the same run. Natural-key reference.
    Calc {
        policy_id: String,
        month: u32,
        field: String,
    },
    /// A leaf assumption — table lookup or scalar assumption.
    Assumption {
        /// Logical assumption group (e.g. "mortality", "lapse", "coi").
        group: String,
        /// Key within the group (e.g. "age_45_year_12", "current_basis").
        key: String,
    },
    /// A leaf inforce value (field on the inforce record).
    Inforce { field: String },
    /// A leaf scenario value (credited rate curve, earned rate).
    Scenario { scenario_id: String, field: String },
    /// A value read from beginning-of-month PolicyState. Used when a
    /// formula's input was carried over from the previous month but
    /// the engine doesn't yet emit a record for that state field.
    /// Readers should treat this as a leaf for now; future instrumentation
    /// may upgrade selected State references to Calc references.
    State { field: String },
    /// A bare numeric literal used in a formula (e.g. `1000.0` in
    /// `coi_charge = nar * coi_rate / 1000`).
    Literal,
}

// ============================================================================
// InputRef
// ============================================================================

/// One substitution in a formula template. `name` is the placeholder
/// key inside the template (e.g. `{nar}`); `value` is the numeric value
/// substituted at evaluation time; `source` says where the value came
/// from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InputRef {
    pub name: String,
    pub value: f64,
    pub source: InputSource,
}

impl InputRef {
    pub fn calc(
        name: impl Into<String>,
        value: f64,
        policy_id: impl Into<String>,
        month: u32,
        field: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            value,
            source: InputSource::Calc {
                policy_id: policy_id.into(),
                month,
                field: field.into(),
            },
        }
    }

    pub fn state(name: impl Into<String>, value: f64, field: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value,
            source: InputSource::State {
                field: field.into(),
            },
        }
    }

    pub fn assumption(
        name: impl Into<String>,
        value: f64,
        group: impl Into<String>,
        key: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            value,
            source: InputSource::Assumption {
                group: group.into(),
                key: key.into(),
            },
        }
    }

    pub fn inforce(name: impl Into<String>, value: f64, field: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value,
            source: InputSource::Inforce {
                field: field.into(),
            },
        }
    }

    pub fn literal(name: impl Into<String>, value: f64) -> Self {
        Self {
            name: name.into(),
            value,
            source: InputSource::Literal,
        }
    }
}

// ============================================================================
// TableLookup
// ============================================================================

/// Provenance record for values that came from a rate-table row
/// (COI, mortality, lapse, surrender charge, etc.). Stage 2 populates
/// `table_name` and `dims` when the source is a `RateTable`; adjustment
/// chain and lineage fingerprint are deferred to a later pass.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TableLookup {
    pub table_name: String,
    pub dims: Vec<(String, String)>,
    pub raw_value: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adjustments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage_fingerprint: Option<String>,
}

// ============================================================================
// CalculationRecord
// ============================================================================

/// A single computed value the engine produced, plus the formula and
/// inputs that produced it. Natural key is `(policy_id, month, field)`.
///
/// JSONL-friendly: one record per line, no cross-record references
/// other than by natural key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CalculationRecord {
    /// Per-policy natural key. Empty for block- or holding-scoped
    /// records — see `block_id` / `holding_id`.
    #[serde(default)]
    pub policy_id: String,
    pub month: u32,
    pub field: String,
    pub value: f64,
    pub phase: CyclePhase,
    pub basis: ProjectionBasis,

    /// Present when the record is a block-level aggregate (asset or
    /// liability rollup). Mutually exclusive with `holding_id`; one or
    /// the other — or `policy_id` — identifies the record's scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,

    /// Present when the record describes a specific asset holding
    /// (bond CUSIP, MBS id, swap id). Lets the calculation-trace
    /// viewer render per-holding drill-downs analogous to per-policy
    /// drill-downs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holding_id: Option<String>,

    /// Formula template with `{name}` placeholders matching keys in
    /// `inputs`. `None` for leaves (values drawn from state/inforce/
    /// assumptions/scenarios without a computation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,

    /// Ordered inputs to the formula. Empty for pure leaves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<InputRef>,

    /// Table-lookup provenance for leaf values sourced from a rate
    /// table. Deferred population in Stage 2 — the field is present so
    /// later passes can fill it in without a schema change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookup: Option<TableLookup>,

    /// Free-form note (e.g. "NLG active — lapse rate overridden to 0").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl CalculationRecord {
    /// Convenience constructor for a leaf record (value read from state
    /// or assumption; no formula, no inputs).
    pub fn leaf(
        policy_id: impl Into<String>,
        month: u32,
        field: impl Into<String>,
        value: f64,
        phase: CyclePhase,
        basis: ProjectionBasis,
    ) -> Self {
        Self {
            policy_id: policy_id.into(),
            month,
            field: field.into(),
            value,
            phase,
            basis,
            block_id: None,
            holding_id: None,
            formula: None,
            inputs: Vec::new(),
            lookup: None,
            note: None,
        }
    }

    /// Convenience constructor for a derived record with a formula.
    #[expect(clippy::too_many_arguments)]
    pub fn derived(
        policy_id: impl Into<String>,
        month: u32,
        field: impl Into<String>,
        value: f64,
        phase: CyclePhase,
        basis: ProjectionBasis,
        formula: impl Into<String>,
        inputs: Vec<InputRef>,
    ) -> Self {
        Self {
            policy_id: policy_id.into(),
            month,
            field: field.into(),
            value,
            phase,
            basis,
            block_id: None,
            holding_id: None,
            formula: Some(formula.into()),
            inputs,
            lookup: None,
            note: None,
        }
    }

    /// Convenience constructor for a block-scoped leaf. Used for
    /// asset-side and block-liability aggregates that roll up whole-
    /// block state rather than a single policy. `policy_id` is left
    /// empty — the natural key becomes `(block_id, month, field)`.
    pub fn block_leaf(
        block_id: impl Into<String>,
        month: u32,
        field: impl Into<String>,
        value: f64,
        phase: CyclePhase,
        basis: ProjectionBasis,
    ) -> Self {
        Self {
            policy_id: String::new(),
            month,
            field: field.into(),
            value,
            phase,
            basis,
            block_id: Some(block_id.into()),
            holding_id: None,
            formula: None,
            inputs: Vec::new(),
            lookup: None,
            note: None,
        }
    }

    /// Block-scoped derived record (formula + inputs).
    #[expect(clippy::too_many_arguments)]
    pub fn block_derived(
        block_id: impl Into<String>,
        month: u32,
        field: impl Into<String>,
        value: f64,
        phase: CyclePhase,
        basis: ProjectionBasis,
        formula: impl Into<String>,
        inputs: Vec<InputRef>,
    ) -> Self {
        Self {
            policy_id: String::new(),
            month,
            field: field.into(),
            value,
            phase,
            basis,
            block_id: Some(block_id.into()),
            holding_id: None,
            formula: Some(formula.into()),
            inputs,
            lookup: None,
            note: None,
        }
    }

    /// Holding-scoped leaf. Natural key is `(holding_id, month, field)`.
    /// `block_id` is also carried so the viewer can render the
    /// cross-side block-liability ribbon without a separate lookup.
    pub fn holding_leaf(
        holding_id: impl Into<String>,
        block_id: impl Into<String>,
        month: u32,
        field: impl Into<String>,
        value: f64,
        phase: CyclePhase,
        basis: ProjectionBasis,
    ) -> Self {
        Self {
            policy_id: String::new(),
            month,
            field: field.into(),
            value,
            phase,
            basis,
            block_id: Some(block_id.into()),
            holding_id: Some(holding_id.into()),
            formula: None,
            inputs: Vec::new(),
            lookup: None,
            note: None,
        }
    }

    /// Holding-scoped derived record.
    #[expect(clippy::too_many_arguments)]
    pub fn holding_derived(
        holding_id: impl Into<String>,
        block_id: impl Into<String>,
        month: u32,
        field: impl Into<String>,
        value: f64,
        phase: CyclePhase,
        basis: ProjectionBasis,
        formula: impl Into<String>,
        inputs: Vec<InputRef>,
    ) -> Self {
        Self {
            policy_id: String::new(),
            month,
            field: field.into(),
            value,
            phase,
            basis,
            block_id: Some(block_id.into()),
            holding_id: Some(holding_id.into()),
            formula: Some(formula.into()),
            inputs,
            lookup: None,
            note: None,
        }
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    pub fn with_lookup(mut self, lookup: TableLookup) -> Self {
        self.lookup = Some(lookup);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_round_trip_leaf() {
        let r = CalculationRecord::leaf(
            "1001",
            87,
            "coi_rate",
            0.00123,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
        );
        let json = serde_json::to_string(&r).unwrap();
        let back: CalculationRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn serde_round_trip_derived_with_inputs() {
        let r = CalculationRecord::derived(
            "1001",
            87,
            "coi_charge",
            248.08,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
            "coi_charge = {nar} * {coi_rate} / {scale}",
            vec![
                InputRef::calc("nar", 201687.56, "1001", 87, "net_amount_at_risk"),
                InputRef::assumption("coi_rate", 0.00123, "coi", "age_45_year_12"),
                InputRef::literal("scale", 1000.0),
            ],
        );
        let json = serde_json::to_string(&r).unwrap();
        let back: CalculationRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn input_source_tag_serialization() {
        let src = InputSource::Calc {
            policy_id: "1001".into(),
            month: 87,
            field: "coi_charge".into(),
        };
        let json = serde_json::to_string(&src).unwrap();
        assert!(json.contains(r#""kind":"calc""#));

        let src = InputSource::Literal;
        let json = serde_json::to_string(&src).unwrap();
        assert!(json.contains(r#""kind":"literal""#));

        let src = InputSource::State {
            field: "account_value".into(),
        };
        let json = serde_json::to_string(&src).unwrap();
        assert!(json.contains(r#""kind":"state""#));
    }

    #[test]
    fn leaf_serialization_omits_empty_fields() {
        let r = CalculationRecord::leaf(
            "1001",
            87,
            "coi_rate",
            0.00123,
            CyclePhase::DeductCoi,
            ProjectionBasis::Current,
        );
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("formula"));
        assert!(!json.contains("inputs"));
        assert!(!json.contains("lookup"));
        assert!(!json.contains("note"));
    }
}
