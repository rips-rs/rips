# RIPS Developer Guide

Welcome to RIPS development! RIPS is a multi-language workspace featuring high-performance compute in Rust and a coordination server in Go.

---

## Workspace Structure

The repository is structured as a Rust workspace with a companion Go server:

* **[insurance-core/](https://github.com/rips-rs/rips/tree/master/insurance-core)** — Database interactions, ALM orchestrator, double-entry bookkeeping ledgers, asset modeling, and ClickHouse/PostgreSQL clients.
* **[actuarial-math/](https://github.com/rips-rs/rips/tree/master/actuarial-math)** — Pure, dependency-free actuarial calculations (mortality, interest/curves, scenarios, fixed/annuity policy-month drivers, GPU kernels, reinsurance).
* **[flexible-engine/](https://github.com/rips-rs/rips/tree/master/flexible-engine)** — Universal Life cycle driver, reserve recipe framework, and product/assumption TOML formats (ADR-004).
* **[demo/](https://github.com/rips-rs/rips/tree/master/demo)** — Benchmarks, experiment logs, and standalone runnable binaries.
* **[rips-server/](https://github.com/rips-rs/rips/tree/master/rips-server)** — Go service executing job orchestration, audit portal, dashboard, and ClickHouse/PostgreSQL coordination.
* **[src/](https://github.com/rips-rs/rips/tree/master/src)** — Core engine library (`src/engine.rs`) and CLI binaries (`rips-engine`, `rips-data`).

---

## Core Developer Workflow

### Building the Project

```bash
# Build the Rust workspace (CPU only)
cargo build --release

# Build with GPU reserve calculation support
cargo build --release --features gpu

# Build the Go coordination service
cd rips-server && go build ./cmd/server && go build ./cmd/worker
```

### Running Tests

```bash
# Run all unit and integration tests
cargo test --workspace

# Run Go server unit tests
cd rips-server && go test ./...
```

### Formatting and Linting

We enforce strict compilation warning controls. Code must be formatted and lint-free to pass CI pipelines:

```bash
# Format Rust code
cargo fmt

# Run Clippy lints (CI quality gate — includes GPU-gated code)
cargo clippy --workspace --all-features --all-targets -- -D warnings

# Format and test Go code
cd rips-server
go fmt ./...
go vet ./...
```

---

## Key Development Guides

* **Flexible Engine Architecture**: How to add a new life product type or adjust policy charges. See [flexible_engine_guide.md](https://github.com/rips-rs/rips/blob/master/docs/development/flexible_engine_guide.md).
* **Assumption Bundles**: Module at [`flexible-engine/src/assumption_bundle.rs`](https://github.com/rips-rs/rips/blob/master/flexible-engine/src/assumption_bundle.rs) and [`flexible-engine/src/assumption_disposition.rs`](https://github.com/rips-rs/rips/blob/master/flexible-engine/src/assumption_disposition.rs) — `AssumptionBundle` type with its top-level sections, `validate_bundle`, `ValuationAssumptionRegistry`, engine bridges (`build_mortality_from_bundle`, `build_lapse_table_from_bundle`), `section_statuses`, and contextual five-state disposition / table-coverage resolution (`resolve_bundle_dispositions`, `audit_bundle_table_coverage`). All assumption sets live under `data/assumptions/use-cases/*.toml` (legacy multi-basis files have been retired). Spec lives in [`spec/assumption-bundles/`](https://github.com/rips-rs/rips/tree/master/spec/assumption-bundles) and [`spec/assumption-disposition/`](https://github.com/rips-rs/rips/tree/master/spec/assumption-disposition).
* **Deprecation Policy**: Our process for modifying public APIs and changing DB schemas. See [deprecation_policy.md](https://github.com/rips-rs/rips/blob/master/docs/development/deprecation_policy.md).
* **General Guidelines**: See [AGENTS.md](https://github.com/rips-rs/rips/blob/master/AGENTS.md) in the workspace root for current implementation directives.

---

## Where TOML fields are parsed

The configuration loaders are split across modules following the
artifact split documented in the [[Configuration Guide]]:

| Artifact | Type | Module |
|---|---|---|
| Product TOML | `ProductConfigFile` | `flexible-engine/src/product_config.rs` |
| Assumption Bundle | `AssumptionBundle` + section structs | `flexible-engine/src/assumption_bundle.rs` |
| Valuation Method Library | `ValuationMethodLibrary` | `flexible-engine/src/valuation_method.rs` |
| Projection-Assumptions overlay | `ProjectionAssumptionsFile` | `flexible-engine/src/projection_assumptions.rs` |
| Run Config | `RunConfig` | `src/engine.rs` |

`ValuationAssumptionRegistry` (in
`flexible-engine/src/valuation_assumptions.rs`) loads and resolves
`AssumptionBundle` files from `data/assumptions/use-cases/*.toml` by
`(bundle_id, issue_date)` (latest `effective_start <= issue_date` wins).
Legacy multi-basis `ValuationAssumptionFile` / `BasisAssumptions` files have
been retired.
