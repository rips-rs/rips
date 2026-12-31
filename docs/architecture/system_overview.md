# Insurance Projection System - Comprehensive Architecture

## Overview
A modern, flexible insurance projection system designed for complex reinsurance analytics, real-time performance monitoring, and rapid actuarial experimentation.

## Core Architecture Principles

### 1. Accounting-Centric Design
- **Every financial event is a transaction** - no untraceable cash flows
- **Double-entry system** ensures balance sheet integrity
- **Append-only per-run working ledger** with complete audit trail (ClickHouse working-ledger rows are immutable within a run; old runs may be pruned by TTL or `delete_by_run` for working-ledger housekeeping)
- **Post once, present per basis** — eight-digit account codes carry no basis letter; `[[presentation]]` maps an account to its statement line per basis ([chart_of_accounts.md](chart_of_accounts.md), [projection_to_ledger.md](projection_to_ledger.md))

### 2. Technology Stack
- **Core Engine**: Rust (performance, safety, trait-based polymorphism)
- **Working Ledger**: ClickHouse (high-volume projection transactions)
- **Books of Record**: PostgreSQL (permanent business data, chart of accounts)
- **Multi-Machine Development**: Linux (core), Windows (PostgreSQL), Mac (development tools)

### 3. Data Flow Architecture
```
Projection Engine (Rust) 
    ↓ (bulk writes, millions of transactions)
ClickHouse (temporary projection data)
    ↓ (ETL of significant results)
PostgreSQL (permanent business records)
```

### 4. What `inforce` means

`PolicyState.inforce` is **survivorship**, not a flag. A policy entry is one
model point, and `inforce` is the fraction of its lives still there — 1.0 at
issue, decaying every month as the mortality and lapse decrements run. Every
amount a period reports is already multiplied by it: a death claim is
`inforce × q × benefit`, a charge is `inforce × charge`, and the block's
account value is `Σ AV × inforce`.

Three consequences worth knowing before touching the projection loop:

- **A policy is never "half gone".** There is no point at which survivorship
  becomes small enough to round away. `is_inforce` is a floating-point floor
  (`INFORCE_FLOOR`, 1e-12) and nothing else. It was `> 0.5` until 2026-09-17,
  a tolerance written for the flag case that acted as a business rule on the
  survivorship case and silently dropped every policy the month half its lives
  had gone — see [spec/inforce-threshold](../../spec/inforce-threshold/).
- **On the standalone and inner-loop paths it IS 1 or 0**, because those
  project one policy rather than a model point. Both readings share the field,
  which is how the confusion started.
- **A policy that leaves the books must release what it holds.** Value that
  stops being counted without a posting leaves the ledger and the memo
  disagreeing for the rest of the run.

## System Components

### Core Engine Components

#### Transaction Processor
```rust
pub struct Transaction {
    pub id: TransactionId,
    pub projection_run_id: ProjectionRunId,
    pub policy_id: PolicyId,
    pub projection_date: NaiveDate,
    pub source: TransactionSource,
    pub entries: Vec<JournalEntry>,
}
```

#### Projection Engine (Six-Phase Month Loop)
- **Deterministic six-phase ALM month loop** (`AlmOrchestrator::step_block_month` in `insurance-core::alm`): each projection month advances every block through (1) credited-rate determination, (2) per-policy stepping via the policy-month driver (`actuarial-math::policy_month` / `flexible-engine`), (3) cash-flow aggregation and asset processing, (4) month-end asset valuation, (5) periodic inner-loop reserve valuation / carry, and (6) earned-rate recording and double-entry ledger / trace emission.
- **Contractual vs. assumption ordering**: separate fixed contract mechanics from configurable projection assumptions.
- **Post once, present per basis**: transactions post once to eight-digit account codes and map to STAT, GAAP, and Tax statement lines via `[[presentation]]` in `config/product_mappings.toml`.

#### Product Libraries
Product definitions split across two crates on the engine axis: Term and Whole
Life live in `actuarial-math` under `fixed/`, the variable annuity's deferred
chassis beside them under `annuity/` (`spec/variable-annuity`), while Universal
Life / IUL / VUL / GUL live in the `flexible-engine` crate. The block holds one
of three liability kinds — `BlockProduct::UniversalLife`, `::Fixed`,
`::DeferredAnnuity` — and matches on it where the mechanics differ. They share the `ProductDefinition` +
`CycleStep` traits for consistent composition. Which products exist is declared
once, in `config/product_mappings.toml`; each crate registers only the product
*kinds* whose mechanics it owns.

(Earlier designs envisioned a per-product crate per family — consolidated into
`actuarial-math` during Phase 2, then split again on the fixed/flexible line by
ADR-004, which is a split by driver rather than by product family.)

#### Coordination & Audit Portal (`rips-server`)
- **Go coordination server**: PostgreSQL `SKIP LOCKED` job queue, subprocess execution of `rips-engine` with JSON-lines progress streaming, and live SSE dashboard updates.
- **ClickHouse tracestore & audit portal**: per-policy-month period records, reserve breakdowns, and calculation-trace DAGs queried from ClickHouse.

#### Assumption Attribution & Reserve Recipes
- **Compiled Rust waterfall attribution** (`actuarial-math::attribution`): supports both cumulative and marginal decomposition across mortality and lapse adjustments (with prebaked lapse tables so the final waterfall step matches production bit-for-bit).
- **Declarative TOML configuration**: products (`data/products/*.toml`), reserve recipes (`data/valuation-methods/library.toml`), assumption bundles (`data/assumptions/*.toml`), and account presentation mappings (`config/product_mappings.toml`) are configured declaratively without an embedded scripting engine.

#### Stochastic Inner Loops & GPU / Distributed Dispatch
- **Single-source kernel IR (`actuarial-math::gpu`)**: `UlStandard`, `VariableAnnuity`, `Rila`, and `Iul` emit both WGSL shaders and host Rust mirrors from a single validated IR, gated by wildcard-free product allow-lists and registered in `KernelRegistry`.
- **Two-tier reserve provenance (`ReserveModelTier`)**: `FullEngine` runs the full policy-month / flexible-engine loop (`FlexibleProductEngine`, `DeferredAnnuityFamily`), while `SimplifiedKernel` runs a registered kernel (on opt-in GPU hardware or its CPU `f64` IR mirror) with strict all-or-nothing block CTE gating.
- **Distributed reserve compute**: optional `HybridDispatcher` / `rips-engine serve-worker` HTTP workers (explicitly opted in via `RunConfig.remote_workers` and `--use-gpu`; see [infrastructure_operations_guide.md](../operations/infrastructure_operations_guide.md)).

## Verification & Controls
- **Double-entry balance-sheet integrity**: every transaction balances (`debits == credits`) before writing to the ClickHouse working ledger.
- **Provenance & degradation accounting**: every run writes a `RunManifest` recording SHA-256 input/table lineage, `AccumulationMode` (`exact_cpu_f64` vs. `gpu_workgroup_f32_neumaier`), `ReserveModelTier`, GPU/remote-worker provenance, `gpu_routing` per-basis dispatch/refusal telemetry, and `degradation_counts` for every warning/error diagnostic or loader/setup fallback.
- **Independent mathematical ground truth**: closed-form analytical identities and published regulatory/literature comparison points verified with hard CI assertions (strictly MIT-compatible clean-room fixtures).
- **Feature status catalog**: see [completed_features.md](../implementation/completed_features.md) for the complete inventory of implemented modules, specs, and ADRs.