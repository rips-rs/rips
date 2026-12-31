# Assumption Attribution Decomposition

## Date: 2026-02-01
## Status: Completed

## Overview
Implemented an assumption attribution module in `actuarial-math` that decomposes mortality and lapse adjustment layers into their individual cash flow impact. The module runs a population projection multiple times with progressively applied adjustments, producing two independent waterfalls (mortality and lapse) that quantify how each adjustment layer moves benefit and premium streams.

## Motivation
When mortality and lapse assumptions are built by layering adjustments (experience studies, margins, flat extras, shock loadings) onto base tables, it is difficult to determine which adjustments actually drive results. The attribution module answers this by isolating each layer's contribution to the final cash flows.

## Implementation Details

### 1. Module Structure

```
actuarial-math/src/attribution/
├── mod.rs              # Public API, re-exports, module documentation
├── types.rs            # All type definitions (config, results, enums)
├── lapse_prebake.rs    # Prebake lapse adjustments into base rates
├── variant.rs          # Mortality and lapse variant generators
└── runner.rs           # Orchestration: run waterfalls, aggregate results
```

### 2. Waterfall Design

Two independent waterfalls decompose mortality and lapse orthogonally:

**Mortality waterfall** (lapse held at final):
```
Variant 0: Base mortality              + Full lapse
Variant 1: Base + Experience           + Full lapse
Variant 2: Base + Experience + Margin  + Full lapse    <-- production
```

**Lapse waterfall** (mortality held at final):
```
Variant 0: Base lapse                      + Full mortality
Variant 1: Base + Company Experience       + Full mortality
Variant 2: Base + Company Exp + Shock Load + Full mortality  <-- production
```

The delta between consecutive variants directly attributes cash flow changes to that specific adjustment layer. The last variant in each waterfall represents identical full-production assumptions, serving as a built-in consistency check.

### 3. Decomposition Strategies

- **Cumulative** (default): Adjustments added in their application order. Produces a build-up from base to production. Deltas are clean and additive when adjustments are independent.
- **Marginal**: Each adjustment applied solo against the base. Shows each layer's isolated impact. Useful when adjustments interact and the sum of marginal impacts differs from the cumulative total.

### 4. Lapse Prebake Pattern

The projection engine (`FixedProductEngine`) calls `LapseTable::base_rate()` during the projection loop, which returns raw base rates without applying the adjustments stored in `LapseTable.adjustments`. This differs from mortality, where adjustments are pre-computed into `PrecomputedMortalityTable` at construction time.

To work within the existing engine without modifying it, the attribution module provides `prebake_lapse_adjustments()`:

```rust
pub fn prebake_lapse_adjustments(
    original: &LapseTable,
    adjustments_to_apply: &[LapseAdjustment],
) -> DecrementResult<LapseTable>
```

This function:
- Takes the original table and a subset of its adjustments
- Applies the adjustments sequentially to every base rate
- Returns a new `LapseTable` with adjusted rates as the base and an empty adjustments vec
- Handles both `Simple` and `MultiDimensional` storage types
- Clamps all results to [0.0, 1.0]

This mirrors the `PrecomputedMortalityTable` pattern, keeping the projection engine untouched.

### 5. Variant Generation

**Mortality variants** leverage existing infrastructure directly:
```rust
// Cumulative: pass progressively longer slices
let precomputed = PrecomputedMortalityTable::from_base_and_adjustments_with_order(
    base_table, &adjustments[..=i], order,
);
```

**Lapse variants** use the prebake function:
```rust
// Cumulative: prebake progressively more adjustments
let prebaked = prebake_lapse_adjustments(original_table, &adjustments[..=i])?;
```

### 6. Aggregation

For each variant, all products are projected and cash flows summed per period:

```rust
pub struct AggregatedPeriod {
    pub period: u32,
    pub total_premium: f64,
    pub total_death_benefit: f64,
    pub total_surrender_benefit: f64,
    pub total_present_value: f64,
    pub total_bop_inforce: f64,
    pub total_eop_inforce: f64,
}
```

Population-level totals (`total_pv_benefits`, `total_pv_premiums`, `total_npv`) are also computed per variant.

### 7. Public API

```rust
use actuarial_math::attribution::{
    run_attribution, AttributionInput, AttributionConfig,
    AttributionProduct, DecompositionStrategy,
};

let input = AttributionInput {
    products: vec![AttributionProduct::TermLife(policy)],
    base_mortality_table: &base_mort,
    mortality_adjustments: &[experience_adj, margin_adj],
    lapse_table: &lapse_table,
    underwriting: None,
    config: AttributionConfig {
        strategy: DecompositionStrategy::Cumulative,
        discount_rate: 0.05,
        max_years: None,
        mortality_adjustment_order: AdjustmentOrder::default(),
    },
};

let result = run_attribution(&input)?;
// result.mortality_waterfall: Vec<VariantResult>
// result.lapse_waterfall: Vec<VariantResult>
// result.stats: AttributionStats
```

All result types derive `Serialize` and `Deserialize` for JSON output.

## Testing

23 tests covering all submodules:

| Submodule | Tests | Coverage |
|-----------|-------|----------|
| `lapse_prebake` | 7 | Empty adjustments, multiplicative, additive, sequential, conditional, clamping, multi-dimensional |
| `variant` | 7 | Cumulative/marginal counts, labels, zero adjustments for both axes |
| `runner` | 5 | End-to-end cumulative/marginal, production consistency, last-variant match, no-adjustment edge case |
| `types` | 4 | Defaults, serialization roundtrip |

Key invariant tested: the last cumulative variant in both waterfalls produces identical NPV and per-period cash flows (the consistency check).

## Code Locations

- Module root: `actuarial-math/src/attribution/mod.rs`
- Type definitions: `actuarial-math/src/attribution/types.rs`
- Lapse prebake: `actuarial-math/src/attribution/lapse_prebake.rs`
- Variant generation: `actuarial-math/src/attribution/variant.rs`
- Orchestration: `actuarial-math/src/attribution/runner.rs`
- Module registration: `actuarial-math/src/lib.rs` (line 53)
- Architecture docs: `AGENTS.md` (Assumption Attribution section)
- Demo: `demo/src/bin/attribution_demo.rs` (run: `cargo run -p rips-demo --bin attribution_demo`)

## Next Steps

- **Flexible product support**: Extend `AttributionProduct` to include `UniversalLife` via `FlexibleProductEngine`
- **Interaction analysis**: Compute interaction terms (full result minus sum of marginal deltas)
- **Discount rate axis**: Add discount rate as a third decomposition dimension
- **Delta reporting**: Pre-compute period-level deltas between consecutive variants
- **Streaming output**: Support callback-based or channel-based result streaming for very large populations
