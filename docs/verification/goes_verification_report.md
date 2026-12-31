# NAIC GOES Verification Report

**Status:** Complete (PR-1 … PR-4)
**Date:** 2026-06-01
**Spec:** [spec/goes-verification/](../../spec/goes-verification/)
**Code:** [`actuarial-math/src/scenario/goes_verify.rs`](../../actuarial-math/src/scenario/goes_verify.rs),
[`demo/src/bin/goes_full_comparison.rs`](../../demo/src/bin/goes_full_comparison.rs),
[`demo/src/bin/scenario_gen_benchmark.rs`](../../demo/src/bin/scenario_gen_benchmark.rs)
**Related:** [ADR-003](../design/adrs/003_nested_stochastic_scenario_persistence.md),
[scenario-generation decoupling note](../performance/scenario_generation_decoupling.md)

## Purpose

RIPS has long labelled its 3-factor interest-rate generator "GOES-*style*". This
effort tests that claim rigorously against the **NAIC GOES** generator (Conning /
GEMS) using the published technical documentation and the actual 2026-03-31 GOES
output. The question is narrow and honest: *where does RIPS reproduce GOES exactly,
where does it match distributionally, and where does it differ — and why?*

GOES scenarios **cannot** be reproduced path-by-path (Conning's proprietary GEMS
RNG and calibration). So verification proceeds in two tiers: **exact closed-form**
(the deterministic pricing math) and **distributional** (percentile envelopes over
the scenario population).

## Result in one line

The RIPS Treasury rate model **is the same 3-factor extended-CIR family as NAIC
GOES** — the closed-form bond/yield pricing matches to floating-point precision,
and the initial curve is reproduced exactly. The realized *distribution* agrees at
t=0 and near-term; the original curve-fit start drifted upward at long horizons, but
**a GOES-faithful state fit (anchoring the initial state to the real-world stationary
means) closes that drift** — median |Δp50| over the full grid falls from 138 bps to
24 bps (max 378 → 74 bps) and the lower-tail mismatch is repaired (Tier B.2).

## Tier A — Exact closed-form (PR-1 / PR-2)

### A.1 Bond / yield pricing is identical

The GOES per-factor zero-coupon bond price is `Pᵢ(τ) = exp(Aᵢ(τ) + Bᵢ(τ)·X)` with
`γ = √(κ²+2σ²)` and the standard CIR auxiliary functions. RIPS's
`CirFactor::bond_price(r, τ) = a·e^{−b·r}` uses the **same** `γ` and denominator,
with `b = −Bᵢ`. The two coincide **iff**

```
θ_goes = κ · θ_ours        (equivalently  θ_ours = θ_goes / κ)
```

i.e. GOES parameterises the drift as `(θ + λ⁰ + (λ¹−κ)X)` with long-run mean `θ/κ`,
RIPS as `κ(θ_ours − X)` with long-run mean `θ_ours`. `goes_verify.rs` encodes the
GOES `A`/`B` **independently** of `bond_price` and the test
`bond_price_matches_goes_auxiliary_functions` confirms agreement to **rel < 1e-10**
across a `(τ, X)` grid for all three factors. `yield_curve_matches_goes_formula`
confirms the same for the assembled yield curve. This is the load-bearing result:
the cross-check is genuine (two independent encodings), not a tautology.

### A.2 Initial curve reproduced exactly

`fit_initial_states` recovers the 3 factor states from an observed spot curve by
**yield-space OLS** (the GOES "regression on yields"), and a time-homogeneous CIR++
deterministic shift `l(τ) = market(τ) − model(τ)` makes the t=0 reconstruction
exact. Fit residual on the real 2026-03-31 curve is ~51 bps RMS *before* the shift;
**0 bps after** (the shift absorbs the residual by construction). The t=0 row of the
distributional comparison below is exact at every tenor, confirming the anchor end
to end on real data.

## Tier B — Distributional comparison (PR-3b, full population)

The RIPS side is `generate_goes_yield_samples` (real-world λ-drift via
`step_goes_real_world`, risk-neutral `A/B` pricing, CIR++ shift, Dynamic GFF floor)
at **10,000 scenarios** — matching the GOES population — seed `20260331`. The GOES
side is the **full 10,000-scenario** Basic Data Set, queried directly from ClickHouse
(`projections.goes_basic_data_set_20260331`; see appendix). Both are floored Treasury
spot rates; p5 / p50 / p95 over the scenario population at each horizon × tenor.

| horizon | tenor | RIPS p50 | GOES p50 | Δp50 | RIPS p5 | GOES p5 | RIPS p95 | GOES p95 |
|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| t=0 | 1y | 3.65% | 3.65% | +0 bps | 3.65% | 3.65% | 3.65% | 3.65% |
| t=0 | 10y | 4.31% | 4.31% | +0 bps | 4.31% | 4.31% | 4.31% | 4.31% |
| t=0 | 30y | 4.99% | 4.99% | +0 bps | 4.99% | 4.99% | 4.99% | 4.99% |
| 1y | 1y | 3.46% | 3.28% | +18 bps | 0.99% | 0.85% | 6.41% | 6.08% |
| 1y | 10y | 4.43% | 4.48% | −5 bps | 3.23% | 2.69% | 5.87% | 6.61% |
| 1y | 30y | 5.20% | 4.86% | +35 bps | 4.69% | 3.58% | 5.83% | 6.37% |
| 5y | 10y | 4.97% | 4.49% | +49 bps | 2.68% | 1.38% | 8.11% | 8.76% |
| 5y | 30y | 5.95% | 4.84% | +110 bps | 4.73% | 2.62% | 7.70% | 7.98% |
| 10y | 10y | 5.51% | 4.47% | +104 bps | 2.71% | 0.89% | 9.75% | 9.71% |
| 10y | 30y | 6.60% | 4.81% | +179 bps | 4.88% | 2.33% | 9.36% | 8.75% |
| 20y | 20y | 7.72% | 4.82% | +290 bps | 4.93% | 1.66% | 12.44% | 10.00% |
| 30y | 10y | 6.95% | 4.45% | +250 bps | 3.16% | 0.73% | 13.08% | 10.65% |
| 30y | 20y | 8.21% | 4.88% | +333 bps | 5.10% | 1.70% | 13.43% | 10.29% |
| 30y | 30y | 7.94% | 4.85% | +309 bps | 5.33% | 2.17% | 12.37% | 9.51% |
| 100y | 20y | 8.74% | 4.96% | +378 bps | 5.33% | 1.75% | 14.30% | 10.44% |
| 100y | 30y | 8.40% | 4.92% | +348 bps | 5.52% | 2.20% | 13.15% | 9.61% |

*(Abridged for readability; the full 8 horizons × 5 tenors are produced by
`goes_full_comparison --tsv`. Reproduce with
`cargo run --release -p rips-demo --bin goes_full_comparison`.)*

### What agrees

- **t=0: exact (0 bps)** at every tenor — the fit + shift + pricing chain reproduces
  the actual 3/31/2026 curve end to end on real data.
- **Near-term (≤ 1y horizon): within ~40 bps** on the median, and the GOES median's
  characteristic **flat long end (~4.8–5.0% at every horizon out to 100 years)** is
  visible in both.

### What differs — and the diagnosis

Two systematic effects, both growing with horizon × tenor:

1. **Upward median drift** — median |Δp50| over non-zero horizons is **138 bps**,
   rising to **+378 bps** at the 100y/20y corner. RIPS's real-world λ-drift
   mean-reverts the factors to a stationary level whose *long end sits above the
   anchored curve*; the time-homogeneous CIR++ shift, fixed at t=0, cannot track that
   drift, so the long-tenor medians climb while GOES's stay pinned near ~4.9%.
2. **Compressed lower tail** — RIPS p5 is far *too high* at long tenors (e.g. 30y/20y:
   RIPS 5.10% vs GOES 1.70%). The unconstrained yield-space fit lands factor `X₃`
   slightly negative; floored to 0 it then drifts up toward its ~6% mean, and because
   `κ₃ ≈ 0` the loading `B₃(30y)` is large — so the long end inherits a floored,
   upward-only factor that cannot produce GOES's deep low-rate scenarios.

Both effects share one root cause: **a real-world, non-negativity-floored state
evolution against a t=0-fixed deterministic shift**, where GOES's published process
keeps the long end near the initial anchor. This is a *generation-calibration*
difference, not a pricing-math difference — Tier A already proved the math identical.

### Tier B.2 — the GOES-faithful state fit (resolution)

The diagnosis localises the drift to one mechanism, confirmed by a deterministic
drift-path decomposition (`scratch_goes_statefit_diag`): the curve-fit lands
`X₃(0) = −0.108`, the generator floors it to 0, but factor 3's **real-world
stationary mean is `X₃* = +6.05%`** (`X*ᵢ = (θᵢ+λ⁰ᵢ)/(κᵢ−λ¹ᵢ)`). As the process
reverts 0 → 6%, and because `κ₃ ≈ 0` makes the 30y loading `b₃(30) = 0.75`, that
single factor injects **+1265 bps** of raw long-yield drift (factor 2 offsets −84).

The fix is **mean-anchoring**, not NNLS: a non-negative curve fit would *still* start
the state away from `X*` and still drift. Instead, anchor the initial state directly
to the stationary means (`generate_goes_yield_samples_anchored` /
`goes_stationary_means`). Because the linear drift keeps `E[X(t)]` at its fixed
point, the median curve stays at the market anchor at **all** horizons, and the
time-homogeneous CIR++ shift — which only legitimately anchors t=0 when the state is
stationary — becomes correct over the whole projection. t=0 stays exact (the shift
absorbs any X₀). This closes the drift and, as a bonus, repairs the lower tail:
factor 3 now starts positive, so it carries proper diffusion from t=0 instead of
zero.

| horizon | tenor | GOES p50 | curve-fit Δp50 | **anchored Δp50** | GOES p5 | curve-fit p5 | **anchored p5** |
|--:|--:|--:|--:|--:|--:|--:|--:|
| t=0 | 30y | 4.99% | +0 bps | **+0 bps** | 4.99% | 4.99% | **4.99%** |
| 5y | 30y | 4.84% | +110 bps | **−2 bps** | 2.62% | 4.73% | **2.41%** |
| 10y | 30y | 4.81% | +179 bps | **−12 bps** | 2.33% | 4.88% | **1.97%** |
| 20y | 20y | 4.82% | +290 bps | **−15 bps** | 1.66% | 4.93% | **1.30%** |
| 30y | 20y | 4.88% | +333 bps | **−21 bps** | 1.70% | 5.10% | **1.27%** |
| 30y | 30y | 4.85% | +309 bps | **−22 bps** | 2.17% | 5.33% | **1.77%** |
| 100y | 20y | 4.96% | +378 bps | **−24 bps** | 1.75% | 5.33% | **1.31%** |
| 100y | 30y | 4.92% | +348 bps | **−24 bps** | 2.20% | 5.52% | **1.81%** |

Over the full grid, **median |Δp50| drops from 138 bps to 24 bps; max from 378 bps to
74 bps** — and the long-tenor p5 moves from badly-too-high to within ~40 bps of GOES.
Residuals are now second-order and mixed-sign: a slight ~50–74 bps *under*shoot at the
5–10y tenors at mid-long horizons (where GOES's own fit is not exactly the stationary
mean) and a marginally wide p95. The systematic structural drift is removed. Reproduce
with `cargo run --release -p rips-demo --bin goes_full_comparison -- --anchored`.

## Correspondence table

| Aspect | RIPS default generator | NAIC GOES | Verified |
|---|---|---|---|
| Rate model family | 3-factor extended-CIR | 3-factor extended-CIR | **same family** |
| Per-factor bond price `A/B` | `CirFactor::bond_price` | `exp(A+B·X)` | **exact, rel<1e-10** |
| Drift parameterisation | `κ(θ_ours−X)` | `θ+λ⁰+(λ¹−κ)X` | maps via `θ_goes=κ·θ_ours` |
| Risk premia `λ⁰,λ¹` (P↔Q) | not in default path | essentially-affine | encoded in `goes_verify` |
| Initial-curve fit | yield-space OLS + CIR++ shift | regression on yields | **t=0 exact** |
| Negative-rate floor | `FloorMode` variants | Dynamic GFF | GFF encoded + tested |
| Long-horizon distribution (curve-fit) | drifts up +378 bps | flat long end | differs, diagnosed |
| Long-horizon distribution (mean-anchored) | flat (median \|Δ\| 24 bps) | flat long end | **matches; drift closed** |
| Path-by-path values | deterministic RIPS RNG | proprietary GEMS RNG | not reproducible (by design) |

## Honesty notes

- **No path reproduction is claimed or possible** — Conning's GEMS RNG/calibration is
  proprietary. Tier A verifies deterministic closed forms; Tier B verifies envelopes.
- **The committed test asserts only what holds** (`goes_distribution_vs_basic_data_set`:
  t=0 exact + near-term within tolerance) and *prints* the divergence rather than
  threshold-gaming it. This report records the full divergence openly.
- **Only published parameters are committed** (cited to the GOES technical docs);
  Conning's scenario output is never committed — it is read locally / lives in
  ClickHouse only.

## Remaining residual — the shrinkage blend, tested and rejected

The mean-anchored fit leaves a second-order, mixed-sign residual: a ~50–74 bps median
*under*shoot at the 5–10y tenors at mid-to-long horizons, plus a marginally wide p95.
The natural hypothesis was that GOES's own state fit carries a little curve-shape
information, so an NNLS **shrinkage blend** `X(0) = X* + w·(X_nnls − X*)` (`w = 0` ≡
mean-anchor, `w = 1` ≡ non-negative curve fit) might absorb it. **We implemented and
swept it against the full 10k GOES population; it does not help — `w = 0` is optimal
and every positive weight strictly worsens the fit:**

| w | median \|Δp50\| | max \|Δp50\| | transient (≤10y horizon) | stationary (≥50y horizon) |
|--:|--:|--:|--:|--:|
| **0.0** (anchor) | **24 bps** | **74 bps** | **14 bps** | **29 bps** |
| 0.15 | 52 | 173 | 26 | 70 |
| 0.25 | 115 | 281 | 57 | 137 |
| 1.0 (NNLS fit) | 520 | 1124 | 260 | 731 |

The decisive observation is that the **stationary (≥50y) residual grows with `w`**
(29 → 731 bps). That proves the long-horizon belly undershoot is **not** an `X(0)`
effect — by 50y every factor has reverted to `X*` regardless of where it started, so
the residual there is **stationary-distribution skew** (the median of the right-skewed
CIR yield sits below the mean/anchor) compounded by **GOES's own percentile-targeting
calibration**, which a published-parameter SDE reproduction does not reproduce exactly.
Initial-state blending cannot reach it; it only re-injects the transient drift the
anchor removed. (NNLS at `w = 1` is even worse than the original floored-OLS curve fit
because the `X₃ ≥ 0` constraint forces compensating inflation of `X₁/X₂`, which then
revert and drift harder.)

**Conclusion:** the mean-anchored fit (`w = 0`) is the correct and final initial-state
choice. The ~24 bps median residual is intrinsic to a published-parameter reproduction
(stationary skew + GOES calibration targets) and is not closable by any initial-state
method; closing it further would require GOES's proprietary calibration, which is out
of scope. The blend/NNLS code was reverted (it adds a strictly-worse-than-default knob);
this finding records why so it is not re-litigated.

## Appendix — GOES data in ClickHouse

Loaded for this verification (and reusable for any GOES statistics) into the
`projections` database:

| table | rows | on-disk | content |
|---|--:|--:|---|
| `goes_basic_data_set_20260331` | 12,010,000 | **3.68 GiB** | 10,000 scen × 1,201 mo × 94 cols |
| `goes_sert_scenarios_20260331` | 19,216 | 2.43 MiB | 16 SET scenarios + initial curve |

**Storage footprint** (an ADR-003 datapoint): the 10.36 GB raw CSV / 3.1 GB zip
settles at **3.68 GiB** as `Float32 CODEC(ZSTD(3))` — lossless to the source's
6-decimal resolution (Float32-vs-Float64 max error 1.5e-8). `Float64 Delta+ZSTD` =
6.40 GiB; `Gorilla+ZSTD` = 7.86 GiB (worse — ~50 bps monthly moves churn the
mantissa). The 96-column layout is `scen, time, 33 spot + 33 coupon Treasury yields,
14 asset-class price/income pairs`.

**Load mechanics** (for reproduction): the `rips` CH user has DML/DDL on
`projections.*` only (no `system.parts`, `TRUNCATE`, or `OPTIMIZE`). Stream a large
CSV over HTTP with `curl -X POST -T -` (chunked; `--data-binary @-` OOMs by buffering
for Content-Length), gzip on the wire (`-H 'Content-Encoding: gzip'`), and skip the
header via `&input_format_with_names_use_header=0` on `FORMAT CSVWithNames`. The full
12 M-row load runs in ~60 s. Read on-disk sizes from `system.tables.total_bytes`.
