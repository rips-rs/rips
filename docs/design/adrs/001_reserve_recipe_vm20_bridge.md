# ADR-001: Reserve Recipe Framework — VM-20 Deterministic Bridge

**Status:** Accepted (forward-looking design; no code changes in this ADR)
**Phase:** 7 of the Reserve Recipe Framework rollout (Phases 0–6 implementation; Phase 7 documentation)
**Date:** 2026-04-25

## Context

Phases 0–6 of the Reserve Recipe Framework shipped a seven-slot composition
schema for pre-VM-20 statutory reserving, plus the `ul_crvm_basic` reference
recipe that demonstrates UL-CRVM end-to-end as a config-driven pipeline. The
question this ADR answers: **how does the same framework extend to VM-20's
deterministic reserve (DR), and what's the gap?**

VM-20 (Valuation Manual section 20, the post-2017 NAIC principle-based
reserve standard for life insurance) replaces the deterministic-formula
approach of UL-CRVM with a *projection-based* approach. The reserve is
the largest of:

- **Net Premium Reserve (NPR)** — formulaic, similar in spirit to UL-CRVM
  but with prescribed mortality and interest. Out of scope for this ADR;
  fits naturally as another Phase 6+ recipe variant.
- **Deterministic Reserve (DR)** — projects cash flows under a single
  prescribed set of prudent-estimate assumptions (the "deterministic
  scenario" — usually based on the actuary's best estimate of equity and
  interest paths). Reserve = PV of negative net cash flows discounted at
  net asset earned rates.
- **Stochastic Reserve (SR)** — projects cash flows under N stochastic
  scenarios (the "scenario set"), aggregates via CTE(70). Out of scope
  for this ADR; the framework's projection-list shape and the existing
  CTE infrastructure in `inner_loop.rs` already cover most of the lift.

This ADR focuses on **DR** because it's the simplest VM-20 reserve to map
onto the recipe framework and because its design choices propagate to NPR
and SR.

## Decision

The seven-slot framework generalizes to VM-20 DR with **one new slot
variant per slot** (most extensions are additive, not breaking) plus a
**new aggregation slot** that didn't exist in pre-VM-20 methods. Specifically:

### Slot-by-slot mapping

| # | Slot | Pre-VM-20 (current) | VM-20 DR addition |
|---|------|---------------------|-------------------|
| 1 | `projections` | `Reprojected` / `Named { paths: [at_issue, reprojected, …] }` | `Named { paths }` with anchor `Scenario { scenario_id }` (new variant on `ProjectionAnchor`) |
| 2 | `valuation_premium` | `TwoTierAlphaBeta` (for UL-CRVM) | New variant `CashFlowMethod` — DR doesn't use Alpha/Beta; the "premium" used for PV(Premiums) is the actual modeled gross premium under the deterministic scenario |
| 3 | `expense_allowance` | `UlCrvm1980` | `None` for DR (no expense-allowance-driven net premium structure) |
| 4 | `adequacy_ratio` | `Unity`, `RRatioFlexUl` | Reuse `Unity` for DR (no adequacy scaling; the prudent assumptions handle conservatism) |
| 5 | `deficiency` | `Disabled`, `AltMinBasis` | `Disabled` for DR (deficiency is a UL-CRVM concept; VM-20 handles conservatism via prudent-estimate assumptions) |
| 6 | `floors` | `Zero`, `CashSurrenderValue`, `TabularCost` | Reuse + new `NetPremiumReserve` variant — DR is floored at NPR per VM-20 |
| 7 | `offsets` | `DeferredPremiumAsset` | None new; DPA semantics unchanged |
| **8** | **`aggregation`** *(new slot)* | n/a | `Single` (DR — one scenario, no aggregation) / `Cte { level }` (SR — CTE(70) across N scenarios) / `WeightedAvg { weights }` (rare; some company-specific approaches) |

### Why a new slot for aggregation

The seven-slot taxonomy was designed for *single-evaluation* reserves —
each slot transforms a single reserve value through the pipeline. VM-20
SR (and later VM-21 for VAs) introduces a fundamentally different shape:
**N parallel evaluations aggregated to one number.**

Three options were considered:

1. **Make slot 4 (`adequacy_ratio`) carry aggregation.** Rejected:
   `adequacy_ratio` is a scalar applied to a single prospective reserve.
   CTE aggregation operates on a *vector* of reserves (one per scenario)
   and returns a scalar via the "average of worst N%" formula. Different
   arity — different slot.

2. **Make slot 1 (`projections`) carry aggregation.** Rejected: the
   projections slot's job is to declare *which paths to build*. Mixing
   aggregation into it ties path declaration to result aggregation —
   they're independently evolving concerns (the same N-path projection
   set could be aggregated differently for DR vs SR vs sensitivity
   analysis).

3. **Add `aggregation` as a new slot 8.** Accepted. The slot is
   `Single` (degenerate) for everything pre-VM-20 — no schema break for
   existing recipes. VM-20 DR sets it to `Single`; SR sets it to
   `Cte { level: 0.70 }`. AG43 (VA stochastic reserve) reuses the same
   `Cte { level }` variant. PBR's "scenario reserve" (intermediate)
   uses `WeightedAvg { weights }` for aggregating across the AIRG's
   16 prescribed scenarios.

The aggregation slot operates *outside* the slot-1-through-7 dispatcher
loop: the dispatcher runs the inner pipeline once per scenario in the
projection map, collects the resulting `ReserveBreakdown` vector, then
applies the aggregation rule to produce a single `ReserveBreakdown` for
the aggregated reserve.

### Anchor extension

`ProjectionAnchor` currently has `AtIssue` and `AtValuation`. VM-20 DR
adds **one** new anchor:

```rust
ProjectionAnchor::Scenario { scenario_id: String }
```

The dispatcher consults the `scenario_id` to select which pre-generated
scenario (from the `GeneratedScenario` cache) to project against. The
anchor is typically `AtValuation` *plus* a scenario binding — the path
starts at the current `PolicyState` but uses the scenario's interest /
equity / inflation paths. So actually it's cleaner as a *modifier*:

```rust
pub struct ProjectionPathSpec {
    pub name: String,
    pub anchor: ProjectionAnchor,           // existing: AtIssue / AtValuation
    pub assumption_set: Option<String>,
    pub scenario_id: Option<String>,        // NEW — None = deterministic basis
}
```

This shape avoids exploding the anchor enum's combinatorics (every existing
anchor × scenario binding) and reuses the existing per-path `assumption_set`
field's "modifier" pattern.

### What stays the same

The existing infrastructure that already supports VM-20 SR:

- **CIR scenario generator** (`actuarial-math/src/scenario/cir.rs`) —
  NAIC GOES 3-factor model. Generates the `GeneratedScenario` set used
  by VM-20 SR.
- **AIRG scenario reader** (`actuarial-math/src/scenario/airg.rs`) —
  parses Academy Interest Rate Generator CSV output. The 16 prescribed
  AIRG scenarios drive VM-20 SR's required scenario set.
- **GPU inner-loop dispatcher** (`insurance-core/src/alm/`) — already
  runs N scenarios in parallel, with hybrid CPU asset / GPU liability
  computation. This is the production path for VM-20 SR; the recipe
  framework's dispatcher will dispatch *into* this when `aggregation =
  Cte { ... }` is set, rather than reimplementing scenario projection
  in the recipe layer.
- **Outer-loop scenarios driver** (`run-scenarios` CLI subcommand) —
  multi-scenario ALM runs across AIRG inputs. This becomes the engine
  entry point for SR-style recipes.

### What's new

| Component | Scope |
|-----------|-------|
| `ProjectionAnchor::Scenario { scenario_id }` *or* `ProjectionPathSpec.scenario_id` | Slot 1 schema extension. ~30 LOC. |
| `ValuationPremiumSpec::CashFlowMethod` | Slot 2 schema extension; primarily a marker variant. The dispatcher reads it as "skip Alpha/Beta solving; use modeled gross premium for PV(Premiums)". ~50 LOC including dispatcher branch. |
| `FloorKind::NetPremiumReserve` | Slot 6 schema extension. NPR floor requires its own per-policy NPR calc — a substantial primitive (similar in size to `solve_two_tier_alpha_beta`). ~200-400 LOC including math + tests. |
| `AggregationSpec` *(new slot 8)* | Schema extension + dispatcher loop. Variants `Single`, `Cte { level }`, `WeightedAvg { weights }`. The CTE primitive is small (sort, take worst N%, mean) — most of the work is the dispatcher's N-projection loop, which can largely delegate to the existing GPU inner-loop dispatcher. ~150-300 LOC including math + tests. |
| `compute_reserve_breakdown` extension | Loop over aggregation, collect breakdowns, aggregate. ~50 LOC. |
| `ReserveBreakdown` extension | New optional fields `aggregation_kind`, `scenario_results: Vec<ReserveBreakdown>` (only populated when aggregation != Single, capturing per-scenario breakdowns for audit). ~30 LOC + serde. |

Total estimated scope for VM-20 DR + SR: **600–1000 LOC** of new
production code plus tests. Comparable to a Phase 2 (Alpha/Beta solver)
slice in size — non-trivial but well-bounded.

## Comparison: every method as a recipe

| Method | projections | valuation_premium | expense_allowance | adequacy_ratio | deficiency | floors | offsets | aggregation |
|--------|-------------|-------------------|-------------------|----------------|------------|--------|---------|-------------|
| **UL-CRVM** (Phase 6 — shipped) | `Named[at_issue, reprojected]` | `TwoTierAlphaBeta` | `UlCrvm1980` | `RRatioFlexUl` | `AltMinBasis` | `[Zero, CSV, Tabular(1/24)]` | `[DPA(LevelModal)]` | `Single` |
| **Traditional CRVM** (whole life) | `Named[at_issue, reprojected]` | `TwoTierAlphaBeta` | `Crvm1980FullPreliminaryTerm` *(new variant)* | `Unity` | `AltMinBasis` | `[Zero, CSV]` | `[DPA(LevelModal)]` | `Single` |
| **AG38 §7** (segmented) | `Named[at_issue + per-segment, reprojected]` | `Segmented` *(new variant)* | `UlCrvm1980` | `UnitarySegmentedSelector` *(new variant)* | `AltMinBasis` | `[Zero, CSV, Unitary` *(new variant)* `]` | `[DPA(LevelModal)]` | `Single` |
| **AG38 §8D** (shadow account) | `Named[at_issue, reprojected, shadow_fund]` | `TwoTierAlphaBeta` | `UlCrvm1980` | `RRatioFlexUl` | `AltMinBasis` | `[Zero, CSV, ShadowAccountFunded` *(new variant)* `]` | `[DPA(LevelModal)]` | `Single` |
| **XXX** (term reserves) | `Named[at_issue + segments, reprojected]` | `Segmented` | `Crvm1980FullPreliminaryTerm` | `UnitarySegmentedSelector` | `AltMinBasis` | `[Zero, Unitary, Segmented` *(new variant)* `]` | `[]` | `Single` |
| **VM-20 DR** | `Named[scenario_DR]` (single scenario) | `CashFlowMethod` *(new variant)* | `None` | `Unity` | `Disabled` | `[Zero, CSV, NetPremiumReserve` *(new variant)* `]` | `[DPA(LevelModal)]` | `Single` |
| **VM-20 SR** | `Named[scenario_1 .. scenario_16]` (AIRG) | `CashFlowMethod` | `None` | `Unity` | `Disabled` | `[Zero, CSV, NetPremiumReserve]` | `[DPA(LevelModal)]` | `Cte { level: 0.70 }` |
| **AG43** (VA stochastic) | `Named[scenario_1 .. scenario_N]` | `CashFlowMethod` | `None` | `Unity` | `Disabled` | `[Zero, CSV, ScenarioGreatestPresentValue]` *(new variant; AG43 floor)* | `[]` | `Cte { level: 0.70 }` |

**Bold takeaway:** every method in the table is the same seven-slot
(soon eight-slot) shape with different fillers. The framework doesn't
hard-code any method's logic; it just composes primitives.

## New variants this would require

For full VM-20 + AG38 + AG43 coverage, the framework would need to
implement these slot variants (each independent — can ship phased):

### Slot 1 (projections)
- `ProjectionPathSpec.scenario_id: Option<String>` (modifier on existing
  shape; ~30 LOC)
- `ProjectionAnchor::AtEvent { policy_month }` (for AG38 §8D shadow-fund
  and §7 segments; ~50 LOC)

### Slot 2 (valuation_premium)
- `Segmented { segment_rules }` (AG38 §7, XXX; ~300 LOC including
  per-segment commutation + premium solve)
- `CashFlowMethod` (VM-20 DR/SR, AG43; ~50 LOC marker variant)

### Slot 3 (expense_allowance)
- `Crvm1980FullPreliminaryTerm` (traditional whole life, XXX; ~80 LOC)

### Slot 4 (adequacy_ratio)
- `UnitarySegmentedSelector` (AG38 §7, XXX; ~150 LOC)

### Slot 6 (floors)
- `Unitary` (AG38 §7, XXX; ~80 LOC, mostly per-segment math)
- `Segmented` (XXX; ~80 LOC)
- `ShadowAccountFunded` (AG38 §8D; ~200 LOC including shadow-fund
  projection wiring)
- `NetPremiumReserve` (VM-20; ~200-400 LOC for the per-policy NPR)
- `ScenarioGreatestPresentValue` (AG43; ~100 LOC)

### Slot 8 (aggregation, NEW)
- `Single`, `Cte { level }`, `WeightedAvg { weights }` (~150-300 LOC)

### Other dispatcher work
- Per-scenario projection loop in `compute_reserve_breakdown`
- Aggregation post-processing
- `ReserveBreakdown.scenario_results` for per-scenario audit drill-down

**Estimated total new code for full coverage:** ~1500-2500 LOC across all
the unimplemented variants. The shape is well-understood (each variant
is a self-contained primitive); the lift is in the actuarial domain
work per variant, not the framework itself.

## Implications for the existing infrastructure

### Reuse — high alignment

- The **GPU inner-loop dispatcher** (`insurance-core/src/alm/`) already
  runs N scenarios in parallel with CTE aggregation hooks. Phase 7+
  recipe-driven SR dispatch hands off to it rather than reimplementing
  scenario projection in the recipe layer. The recipe says "what to
  compute"; the existing dispatcher says "how to compute it efficiently".
- The **scenario generators** (CIR + AIRG + DIRSA) feed into the
  projection map's `scenario_id` field directly — no new generator infrastructure
  needed for SR.
- The **inner-loop CTE primitive** (`StochasticInnerConfig.cte_level` in
  `flexible-engine/src/inner_loop.rs`) already implements CTE aggregation; the
  framework's `AggregationSpec::Cte { level }` reuses the same math.

### Refactor — boundary considerations

- `ReserveBreakdown` becomes optional-recursive: when `aggregation !=
  Single`, the per-scenario `ReserveBreakdown`s nest under
  `scenario_results`. Audit trace + Go server consumers need to handle
  the recursive shape.
- The Phase 5 invariant "dispatcher handles only at-issue valuation"
  becomes more constraining for SR — VM-20 SR is run at the valuation
  date, not at issue. The non-issue dispatcher work (already on the
  roadmap as a Phase 5 follow-up) becomes a prerequisite for SR.

### Audit trace

The recipe framework's audit story scales to VM-20: each scenario's
`ReserveBreakdown` carries the full Phase 1–6 line-item shape (CRVM,
deficiency, floors, offsets, NSL). For SR, the audit viewer needs to
render N parallel breakdowns plus the aggregation step. The existing
trace viewer's per-policy / per-month drill-down generalizes to per-policy
/ per-scenario / per-month with one extra dimension in the URL.

## Why no code in Phase 7

Phase 7 is forward-looking design. Implementing VM-20 DR/SR is its own
multi-phase project that competes with other priorities (the engine
reserve-dispatch wiring, the audit trace viewer's recipe integration,
AG38 §7/§8D recipes). This ADR settles the design question — *can the
framework reach VM-20?* — so future implementation work can plan against
a stable contract instead of revisiting whether the framework is the
right shape.

The answer: **yes, with one new slot (aggregation) plus per-method
slot variants. The framework's seven-slot taxonomy carries cleanly to
the principle-based reserving world.**

## Decision matrix summary

| Question | Answer |
|----------|--------|
| Does the seven-slot framework generalize to VM-20 DR? | Yes, with `CashFlowMethod` and `NetPremiumReserve` floor variants. |
| Does it generalize to VM-20 SR? | Yes, with the addition of an `aggregation` slot. |
| Does the existing GPU dispatcher fit? | Yes — recipe-driven SR dispatches into the existing scenario-parallel infrastructure rather than reimplementing it. |
| Does the existing scenario generator fit? | Yes — CIR + AIRG + DIRSA already produce `GeneratedScenario` sets that bind to the new `scenario_id` modifier. |
| Does AG43 (VA stochastic) fit? | Yes — same `aggregation: Cte { level }` shape as VM-20 SR with a different floor variant (`ScenarioGreatestPresentValue`). |
| Does VM-21 (VA principle-based) fit? | Yes — combines AG43's stochastic shape with VM-20's deterministic floor logic; both pieces already accommodated by the framework. |
| Are there method types that *don't* fit? | None identified in the pre-stochastic + PBR literature. The taxonomy was designed against the broadest pre-VM-20 + early-PBR survey; ML-based reserving (if it ever lands) would be a different design conversation. |

## Cross-references

- Phase 0–6 implementation: `flexible-engine/src/{reserve_recipe,projections,commutation,valuation_premium,adequacy,floors,deficiency,offsets,breakdown,dispatch}.rs`
- Reference recipe: `data/valuation-methods/library.toml` → `[[methods]] name = "ul_crvm_basic"`
- Existing scenario infrastructure: `actuarial-math/src/scenario/{cir,airg,dirsa}.rs`
- Existing GPU dispatcher: `insurance-core/src/alm/` (3-factor CIR + GPU stochastic reserves)
- Decisions index: `training-data/decisions/` entries `impl-049` through `impl-066`
