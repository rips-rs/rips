# ADR-003: Nested-Stochastic Scenario Persistence & Distribution

**Status:** Accepted (forward-looking design; no code changes in this ADR)
**Date:** 2026-06-01
**Related:** [ADR-001](001_reserve_recipe_vm20_bridge.md) (VM-20 DR/SR),
engine-scenario-registry (PRs #43–#45), goes-verification
([spec/goes-verification/](../../../spec/goes-verification/),
[docs/performance/scenario_generation_decoupling.md](../../performance/scenario_generation_decoupling.md))

## Context

A real principle-based reserve (VM-20 SR, VM-21) is a **nested stochastic**
calculation: a stochastic *outer* loop (the ALM projection) runs a stochastic
*inner* loop (a reserve calc) at each scheduled valuation date along each outer
path. The combinatorics are brutal — `O` outer paths × `V` valuation dates × `I`
inner scenarios × months × payload — and each inner scenario set is potentially
multi-gigabyte (measured: a 10k × 1200-month CIR set is ~7.6 GB; see the
performance note).

Three forces collide:

1. **Performance.** Scenario generation is *not* cheap relative to RIPS throughput
   — generating a GOES-scale set (~0.75 s for 10k × 30y, ~2.6 s for the full set)
   is comparable to projecting 10k UL contracts (< 2 s). So generation must stay
   off the per-firing hot path (it already is, post engine-scenario-registry: the
   ALM/inner-loop only *look scenarios up*).
2. **Distribution.** At GOES scale you cannot ship the realized scenario set to
   reserve workers over HTTP/JSON ("heavy IPC kills actuarial systems"). The
   determinism of `generate_single(seed, index)` tempts a "regenerate on each
   worker" approach.
3. **Audit / governance.** Regenerating a stochastic process independently on each
   worker is an audit problem: "we used the same seed and code" is an *assertion*,
   not *evidence*, and cross-machine `exp`/`ln`/`sqrt` (heterogeneous libm:
   macOS / Linux / Windows in our cluster) can differ by ULPs, so independent
   regenerations are not even guaranteed byte-identical.

The question: **how do we generate, persist, distribute, and clean up
nested-stochastic inner-loop scenarios in a way that is performant, distributable,
and auditable — without persisting the astronomical realized data set?**

## Decision

Adopt a **conditioning-state** model: emit the *inputs* needed to (re)generate
each inner-loop scenario set, persist the *one* market-anchored set, and let
everything else be regenerated deterministically from the emitted inputs.

### 1. Every inner loop is a "time-zero calc" — same process, different input

The inner-loop scenario generator is a single state-parameterised process. At the
*actual* valuation date its initial state is **fit** to the observed market curve
(the goes-verification PR-2 `fit_initial_states`). At a *future* valuation date
(e.g. year 10 of outer path *j*) the initial state is **handed to it** by the
outer simulation — no fitting needed. So the inner loop is the same algorithm with
a different starting state, whether the clock reads `t = 0` or `t = +10y`.

### 2. Persist the input (a sufficient-statistic state snapshot), not the output

The outer loop SHALL emit, at each valuation node `(outer-path j, valuation-month
m)`, a **sufficient statistic** for the generator — everything required to
deterministically continue it — rather than the realized inner scenario set. Cost
is decisive:

| | size |
|---|---|
| realized inner data (`O×V×I×months×payload`) | astronomical (don't persist) |
| conditioning state (`O×V×` a few floats) | ~1.4 MB (1000 × 30 × ~6 × 8 B) |

RIPS already carries most of this: `GeneratedMonth.factor_values: [f64; 3]` is the
CIR rate state at every outer-path month. **The sufficient statistic, however, is
more than the observable curve** — it MUST include the *latent* generator state,
or regeneration silently diverges:

- CIR rates / single-equity GBM → Markovian; a point snapshot suffices.
- Dynamic MRP → its **trailing-window history**.
- `RegimeSwitching` → the **current regime**.
- `StochasticVolJumps` → the **current log-volatility**.
- Stochastic credit → the **current OAS / cycle-modulator state**.

This is the scenario-generator analogue of the existing `PeriodSnapshot`
(state checkpointing). "Emit all the items to create the inner loop" specifically
means **emit the latent state, not just the rates.**

### 3. Audit tiers: market-reproducibility vs computation-reproducibility

Two distinct properties with different audit weight:

- **Reproducibility to market** (does the set reprice observed prices?) is
  meaningful **only at time zero** — the real valuation date anchored to the
  actual market curve. The reported reserve rests on this one set. THEREFORE the
  **realized time-zero inner set SHALL be persisted to ClickHouse**, fingerprinted
  (SHA-256 over the rows, as we already do for table lineage / git provenance) and
  linked from the run manifest. It is the single artifact the auditor points at,
  re-reads, and re-hashes.

  **Measured cost of one realized set.** The NAIC GOES 2026-03-31 Basic Data Set —
  10,000 scenarios × 1,201 months × 94 yield/asset columns, a real production-scale
  realized set — was loaded into ClickHouse (`projections.goes_basic_data_set_20260331`)
  to size this. The 10.36 GB raw CSV settles to **3.68 GiB** on disk as
  `Float32 CODEC(ZSTD(3))` — lossless to the source's 6-decimal resolution
  (Float32-vs-Float64 max error 1.5e-8 ≪ 1e-6). Naïve `Float64 Delta+ZSTD` is 6.40 GiB
  and `Gorilla+ZSTD` is *worse* at 7.86 GiB (≈50 bps monthly moves churn the float
  mantissa, defeating Gorilla's XOR trick). So persisting one fingerprinted time-zero
  realized set costs **single-digit GiB, not tens** — affordable per retained run, and
  the Float32 column type is the codec decision this measurement settles. The full
  layout and load mechanics are in the goes-verification report
  ([../../verification/goes_verification_report.md](../../verification/goes_verification_report.md)).
- **Reproducibility of computation** (does re-running give the same reserve?) is a
  model-validation (ASOP-56) property wanted for the *whole* run, but it is **free**
  given §2: re-running from the same emitted conditioning states + seeds reproduces
  the same reserves. Future-period realized sets therefore **need not be persisted**
  — they are statistical constructs, not market-anchored, and are regenerated on
  demand.

Future projected periods do **not** require market-reproducibility (future "actual"
values are at best rough statistical matches absent assumption drift); they require
only computation-reproducibility, which the emitted state already guarantees.

### 4. Cleanup by manifest reference-count, not blind TTL

Because only **one** realized set (time zero) plus a **tiny** conditioning-state
table are persisted per run, the lifecycle problem shrinks to: *when may a
persisted time-zero set be deleted?*

A persisted scenario set SHALL be evictable **iff no retained run manifest
references its fingerprint.** Retention is thereby inherited from the *regulatory
retention of the reported reserve* it supports (VM-20/21 numbers live for years) —
never a guessed TTL. The transient regenerated future sets are never persisted, so
they need no cleanup. This is the mechanical form of "don't remove something that's
needed."

### 5. Two operating modes

- **Audit-grade (reported / regulated reserve):** a dedicated scenario instance
  generates the time-zero inner set once, fingerprints it, writes it to ClickHouse;
  the outer loop emits conditioning states for all valuation nodes; reserve workers
  consume the time-zero set from ClickHouse and regenerate future sets from the
  emitted state. Single source of truth; no cross-machine divergence.
- **Exploratory / sensitivity:** regenerate locally from `(seed, config,
  engine_version)`; no persistence, no audit obligation. Cheapest path.

This mirrors existing RIPS switches (`audit_source`, the trace-capture flags): the
audit-grade path is opt-in and heavier; the fast path is the default for throughput
work.

### 6. Distribution

Workers SHALL receive the **recipe** (`seed, config, engine_version/git-commit`)
plus, for the audit-grade mode, a ClickHouse handle to the persisted time-zero set —
**never** the realized set over the wire. Prefer **scenario-partitioning** (each
worker owns a slice of scenarios, regenerates only its slice from the emitted state,
returns per-scenario reserve scalars; the coordinator does the CTE aggregation).
This bounds per-worker memory, keeps the wire to seeds + scalars, generates each
path exactly once on exactly one machine (no cross-machine ULP divergence), and is
the distributed twin of scenario-major loop reordering. AIRG/file-sourced sets
(not regenerable) are distributed via shared / content-addressed storage, not the
wire.

## Alternatives considered

- **Persist every realized inner set to ClickHouse.** Rejected: `O×V×I` realized
  sets are astronomical; the cleanup problem becomes intractable. §2 persists
  inputs instead.
- **Regenerate everything on every worker, persist nothing.** Rejected for the
  reported reserve: no auditable artifact, and heterogeneous-libm regeneration is
  not byte-identical. Retained as the *exploratory* mode (§5).
- **Lazy `ScenarioRegistry` that regenerates on each `get(i)`.** Rejected for the
  inner-loop access pattern: scenarios are read per policy per firing, so
  per-access regeneration re-incurs cost `policies × firings × scenarios` times and
  explodes (see the performance note). Eager materialisation (generate once, look up
  many) stays correct; if memory binds, the lever is scenario-major reordering.
- **Persist the first N realized sets (not just time zero).** Acceptable as an
  optional near-term audit-checkpoint refinement, but not required — the
  conditioning-state emit already makes those periods reproducible.

## Consequences

**Positive**
- The nested-stochastic data explosion is avoided: persist inputs (~MB) + one
  realized set, not outputs (~TB).
- Audit gets a single, fingerprinted, manifest-linked artifact at time zero;
  computation-reproducibility everywhere for free.
- Cross-machine FP non-determinism stops being a correctness/audit risk in the
  audit-grade mode (one generation) and is sidestepped by scenario-partitioning in
  the distributed mode.
- Cleanup is mechanical and audit-safe (reference-count by manifest fingerprint).
- Generation stays off the per-firing hot path; distribution moves KB, not GB.

**Negative / cost**
- Requires a **generator state snapshot** (sufficient statistic incl. latent state)
  — new emit/serialise surface on the outer loop, analogous to `PeriodSnapshot`.
  The stateful models (MRP, regime, stoch-vol, credit) must expose their latent
  state; getting the sufficient statistic wrong = silent divergence.
- Adds a ClickHouse `scenario_set` table + fingerprint plumbing + manifest linkage
  + the reference-count eviction job.
- A dedicated scenario-generation instance is a new operational component (the
  audit-grade producer).
- The conditional/re-projected inner loop (state seeded by the stochastic outer
  path) remains the heavy case; this ADR makes it *tractable* (persist inputs, not
  outputs) but does not make the compute cheap — that is the SR/VM-21 nested-loop
  cost itself.

## Implementation notes (when this becomes real)

A natural phasing, additive and opt-in (NFR-001 throughout):
1. **Generator state snapshot** — a sufficient-statistic struct per model
   (extending the `factor_values` already emitted) + serialise/restore; round-trip
   determinism tests.
2. **Outer-loop emit** — write the conditioning state at each valuation node
   (ClickHouse, alongside the tracestore tables).
3. **Time-zero persistence + fingerprint + manifest linkage** — the audit-grade
   `scenario_set` table; the audit portal surfaces it (inspect / re-hash / verify).
4. **Reference-count eviction** — evictable iff unreferenced by a retained manifest.
5. **Scenario-partitioned distribution** — workers regenerate their slice from the
   emitted state; coordinator aggregates scalars.

No code in this ADR; it records the direction so the reasoning is on file before
the nested-stochastic / distributed-reserve work begins.

## Addendum (2026-12-04): VA Nested Inner-Loop Conditioning & Seed Contract

The implemented VA nested stochastic inner loop (`insurance-core/src/alm/va_inner_loop.rs`,
`spec/va-nested-stochastic/design.md` §D-5) records the following conditioning and
seeding contract for auditability:

- **Conditioned outer state:** 3-factor CIR `factor_values` when present on the
  outer path (`OuterCirFactors`), or proportional scaling of template
  `initial_factors` to match the outer month's `risk_free_rate`
  (`ScaledFromOuterRf`) for factorless outer sets (AIRG/GOES), with a `Warning`
  diagnostic on `TemplateFallback`.
- **Unconditioned outer state:** Outer equity level/returns have already updated
  separate-account balances before Phase 5; because the inner risk-neutral
  equity generator is constant-volatility GBM (no latent stochastic-volatility
  or regime state), no outer equity/volatility latent state is carried into
  `ScenarioGenerator`. Future stochastic-vol or regime-switching inner models
  must extend the conditioning snapshot per §Implementation notes item 1.
- **Inner RNG seed derivation:** By default (`common_random_numbers = false`),
  the inner seed mixes `(base_seed, alm_month, outer_scenario_index)` via
  `base_seed + alm_month * 10_000 + outer_scenario_index * 0x9e3779b97f4a7c15`
  so distinct outer paths draw independent inner paths (and `outer_scenario_index = 0`
  is bit-identical to `base_seed + alm_month * 10_000`). Setting
  `inner_loop.stochastic.common_random_numbers = true` explicitly opts in to
  Common Random Numbers (`base_seed + alm_month * 10_000`) across outer paths.
