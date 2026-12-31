//! Reserve-breakdown trace emission.
//!
//! When an audit-flagged policy's basis is computed via the recipe-driven
//! dispatcher, the engine walks the resulting [`ReserveBreakdown`] and
//! emits one [`CalculationRecord`] per numeric component. The emit is
//! gated on the same [`TraceCollector`] filter as every other phase —
//! production runs (no audit set configured) emit nothing.
//!
//! Field naming convention: `reserve.{basis_name}.{component}` so a
//! single-month/single-policy file can carry per-basis records without
//! collision (statutory, tax, best_estimate, etc.).
//!
//! Cross-references chain via `InputSource::Calc` so the trace viewer
//! can drill from `nsl` → `floored_reserve` → `subtotal` → `crvm_reserve`
//! → `prospective_reserve` and into each floor / offset / segment /
//! scenario component.

use crate::breakdown::{ReserveBreakdown, SrStatus};
use crate::engine::FlexibleProductEngine;
use crate::types::ProjectionBasis;
use actuarial_math::trace::{CalculationRecord, CyclePhase, InputRef};

const PHASE: CyclePhase = CyclePhase::ReserveCompute;
const BASIS: ProjectionBasis = ProjectionBasis::Current;

/// Walk a [`ReserveBreakdown`] and emit per-component trace records for
/// the given policy / month / basis. Caller has already gated on
/// `should_trace(policy_id)`.
pub fn emit_breakdown(
    engine: &FlexibleProductEngine,
    breakdown: &ReserveBreakdown,
    policy_id: &str,
    month: u32,
    basis_name: &str,
) {
    let prefix = format!("reserve.{}", basis_name);

    // 1. prospective_reserve (leaf — projection-driven raw PV)
    let f_prospective = format!("{}.prospective", prefix);
    engine.record_trace(CalculationRecord::leaf(
        policy_id,
        month,
        f_prospective.clone(),
        breakdown.prospective_reserve,
        PHASE,
        BASIS,
    ));

    // 2. adequacy_ratio (leaf)
    let f_adequacy = format!("{}.adequacy_ratio", prefix);
    engine.record_trace(CalculationRecord::leaf(
        policy_id,
        month,
        f_adequacy.clone(),
        breakdown.adequacy_ratio,
        PHASE,
        BASIS,
    ));

    // 3. crvm_reserve = prospective × adequacy_ratio
    let f_crvm = format!("{}.crvm", prefix);
    engine.record_trace(CalculationRecord::derived(
        policy_id,
        month,
        f_crvm.clone(),
        breakdown.crvm_reserve,
        PHASE,
        BASIS,
        "prospective × adequacy_ratio",
        vec![
            InputRef::calc(
                "prospective",
                breakdown.prospective_reserve,
                policy_id,
                month,
                f_prospective,
            ),
            InputRef::calc(
                "adequacy_ratio",
                breakdown.adequacy_ratio,
                policy_id,
                month,
                f_adequacy,
            ),
        ],
    ));

    // 4. deficiency_addition (leaf — populated from AltMinBasis overlay)
    let f_deficiency = format!("{}.deficiency", prefix);
    engine.record_trace(CalculationRecord::leaf(
        policy_id,
        month,
        f_deficiency.clone(),
        breakdown.deficiency_addition,
        PHASE,
        BASIS,
    ));

    // 5. subtotal = crvm + deficiency
    let f_subtotal = format!("{}.subtotal", prefix);
    engine.record_trace(CalculationRecord::derived(
        policy_id,
        month,
        f_subtotal.clone(),
        breakdown.subtotal,
        PHASE,
        BASIS,
        "crvm + deficiency",
        vec![
            InputRef::calc("crvm", breakdown.crvm_reserve, policy_id, month, f_crvm),
            InputRef::calc(
                "deficiency",
                breakdown.deficiency_addition,
                policy_id,
                month,
                f_deficiency,
            ),
        ],
    ));

    // 6. per-floor evaluated values (leaves — floor[i] in stack order)
    let mut floor_inputs = vec![InputRef::calc(
        "subtotal",
        breakdown.subtotal,
        policy_id,
        month,
        f_subtotal.clone(),
    )];
    for (i, &floor_value) in breakdown.floor_values.iter().enumerate() {
        let f_floor_i = format!("{}.floor[{}]", prefix, i);
        let mut rec = CalculationRecord::leaf(
            policy_id,
            month,
            f_floor_i.clone(),
            floor_value,
            PHASE,
            BASIS,
        );
        if Some(i) == breakdown.binding_floor_index {
            rec = rec.with_note("binding floor");
        }
        engine.record_trace(rec);
        floor_inputs.push(InputRef::calc(
            format!("floor[{}]", i),
            floor_value,
            policy_id,
            month,
            f_floor_i,
        ));
    }

    // 7. floored_reserve = max(subtotal, floors...)
    let mut floored_note: Option<String> = breakdown
        .binding_floor_index
        .map(|i| format!("floor[{}] is binding", i));
    if breakdown.binding_floor_index.is_none() {
        floored_note = Some("subtotal at or above every floor".to_string());
    }
    let f_floored = format!("{}.floored", prefix);
    let mut floored_rec = CalculationRecord::derived(
        policy_id,
        month,
        f_floored.clone(),
        breakdown.floored_reserve,
        PHASE,
        BASIS,
        "max(subtotal, floors...)",
        floor_inputs,
    );
    if let Some(note) = floored_note {
        floored_rec = floored_rec.with_note(note);
    }
    engine.record_trace(floored_rec);

    // 8. per-offset evaluated values (leaves — offset[i] in stack order)
    let mut offset_inputs: Vec<InputRef> = Vec::with_capacity(breakdown.offset_values.len());
    for (i, &offset_value) in breakdown.offset_values.iter().enumerate() {
        let f_off_i = format!("{}.offset[{}]", prefix, i);
        engine.record_trace(CalculationRecord::leaf(
            policy_id,
            month,
            f_off_i.clone(),
            offset_value,
            PHASE,
            BASIS,
        ));
        offset_inputs.push(InputRef::calc(
            format!("offset[{}]", i),
            offset_value,
            policy_id,
            month,
            f_off_i,
        ));
    }

    // 9. offset_total = Σ offset_values (only emit if there are offsets)
    let f_offset_total = format!("{}.offset_total", prefix);
    if !breakdown.offset_values.is_empty() {
        engine.record_trace(CalculationRecord::derived(
            policy_id,
            month,
            f_offset_total.clone(),
            breakdown.offset_total,
            PHASE,
            BASIS,
            "Σ offset_values",
            offset_inputs,
        ));
    } else {
        engine.record_trace(CalculationRecord::leaf(
            policy_id,
            month,
            f_offset_total.clone(),
            breakdown.offset_total,
            PHASE,
            BASIS,
        ));
    }

    // 10. nsl = floored_reserve + offset_total (the regulatory blank value
    // before any Phase 14 reported_reserve_rule applies).
    let f_nsl = format!("{}.nsl", prefix);
    let nsl_inputs = vec![
        InputRef::calc(
            "floored",
            breakdown.floored_reserve,
            policy_id,
            month,
            f_floored,
        ),
        InputRef::calc(
            "offset_total",
            breakdown.offset_total,
            policy_id,
            month,
            f_offset_total,
        ),
    ];

    // sr_status is metadata about the SR gate decision; attach as a note
    // on nsl since it's a top-level audit fact (not a numeric input).
    let mut nsl_note: Option<String> = match &breakdown.sr_status {
        Some(SrStatus::Computed) => Some("sr: computed (full fan-out)".to_string()),
        Some(SrStatus::SkippedAlways {
            method,
            attestation_ref,
        }) => Some(format!(
            "sr: skipped ({:?}, attestation: {})",
            method, attestation_ref
        )),
        Some(SrStatus::SkippedTestPassed {
            threshold,
            ratio,
            worst_scenario_reserve,
            dr,
        }) => Some(format!(
            "sr: skipped (ratio test passed: {:.4} < {:.4}, worst {:.2} vs DR {:.2})",
            ratio, threshold, worst_scenario_reserve, dr
        )),
        None => None,
    };
    // selector_choice (Phase 8 AG38 §7) goes on nsl too
    if let Some(choice) = &breakdown.selector_choice {
        let s = format!("selector: {:?}", choice);
        nsl_note = match nsl_note {
            Some(existing) => Some(format!("{}; {}", existing, s)),
            None => Some(s),
        };
    }

    // 11. Phase 14 reported_reserve_components (if MaxOf rule is in play)
    if let Some(comps) = &breakdown.reported_reserve_components {
        for (component, &value) in comps {
            let f_comp = format!("{}.reported_components.{:?}", prefix, component);
            engine.record_trace(CalculationRecord::leaf(
                policy_id, month, f_comp, value, PHASE, BASIS,
            ));
        }
    }

    // 12. Phase 14 reported_reserve (the posted value when MaxOf populates)
    if let Some(reported) = breakdown.reported_reserve {
        let f_reported = format!("{}.reported", prefix);
        engine.record_trace(CalculationRecord::derived(
            policy_id,
            month,
            f_reported,
            reported,
            PHASE,
            BASIS,
            "max(reported_components)",
            Vec::new(),
        ));
    }

    let mut nsl_rec = CalculationRecord::derived(
        policy_id,
        month,
        f_nsl,
        breakdown.nsl,
        PHASE,
        BASIS,
        "floored + offset_total",
        nsl_inputs,
    );
    if let Some(note) = nsl_note {
        nsl_rec = nsl_rec.with_note(note);
    }
    engine.record_trace(nsl_rec);

    // 13. Phase 8 — per-segment Alpha/Beta solves (audit detail for
    // AG38 §7 segmented or any Segmented valuation premium recipe).
    if let Some(segments) = &breakdown.segments {
        for (i, seg) in segments.iter().enumerate() {
            let f_alpha = format!("{}.segment[{}].alpha", prefix, i);
            let f_beta = format!("{}.segment[{}].beta", prefix, i);
            let f_e = format!("{}.segment[{}].expense_allowance", prefix, i);
            engine.record_trace(
                CalculationRecord::leaf(policy_id, month, f_alpha, seg.alpha, PHASE, BASIS)
                    .with_note(format!(
                        "segment [{}, {})",
                        seg.start_policy_month, seg.end_policy_month
                    )),
            );
            engine.record_trace(CalculationRecord::leaf(
                policy_id, month, f_beta, seg.beta, PHASE, BASIS,
            ));
            engine.record_trace(CalculationRecord::leaf(
                policy_id,
                month,
                f_e,
                seg.expense_allowance,
                PHASE,
                BASIS,
            ));
        }
    }

    // 13b. xxx-axxx (REQ-443) — per-segment deficiency detail. Mirrors
    // the per-segment Alpha/Beta block above: one beta + pv_shortfall
    // leaf per segment, with the gate/deficient facts on the note.
    if let Some(segs) = &breakdown.segment_deficiency {
        for (i, d) in segs.iter().enumerate() {
            let f_beta = format!("{}.segment_deficiency[{}].beta", prefix, i);
            let f_pv = format!("{}.segment_deficiency[{}].pv_shortfall", prefix, i);
            engine.record_trace(
                CalculationRecord::leaf(policy_id, month, f_beta, d.deficiency_beta, PHASE, BASIS)
                    .with_note(format!(
                        "segment [{}, {}); gate {}/mo; deficient {}",
                        d.start_policy_month,
                        d.end_policy_month,
                        d.gate_premium_monthly,
                        d.deficient
                    )),
            );
            engine.record_trace(CalculationRecord::leaf(
                policy_id,
                month,
                f_pv,
                d.pv_shortfall,
                PHASE,
                BASIS,
            ));
        }
    }

    // 14. Phase 9 — per-scenario aggregation. Only emit the per-scenario
    // NSL leaves (full nested breakdowns would explode trace size on a
    // 1000-scenario CTE run; the auditor can replay if needed).
    if let Some(scenarios) = &breakdown.scenario_breakdowns {
        for (i, scen) in scenarios.iter().enumerate() {
            let f_scen = format!("{}.scenario[{}].nsl", prefix, i);
            engine.record_trace(CalculationRecord::leaf(
                policy_id, month, f_scen, scen.nsl, PHASE, BASIS,
            ));
        }
    }
    if let Some(meta) = &breakdown.aggregation_metadata {
        let f_meta = format!("{}.aggregation.scenario_count", prefix);
        engine.record_trace(
            CalculationRecord::leaf(
                policy_id,
                month,
                f_meta,
                meta.scenario_count as f64,
                PHASE,
                BASIS,
            )
            .with_note(format!("aggregation: {:?}", meta.kind)),
        );
        if let Some(level) = meta.cte_level {
            let f_cte = format!("{}.aggregation.cte_level", prefix);
            engine.record_trace(CalculationRecord::leaf(
                policy_id, month, f_cte, level, PHASE, BASIS,
            ));
        }
    }
}
