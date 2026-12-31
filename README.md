# RIPS — Rust Insurance Projection System

A hybrid Rust + Go platform for high-performance insurance projections, asset/liability management, and reserve valuation. RIPS combines a Rust compute engine for speed and safety with a Go coordination layer for multi-user job management, real-time dashboards, and audit evidence capture.

## Overview

RIPS runs long-horizon insurance projections with double-entry accounting at every step, producing millions of balanced transactions that feed a working ledger in ClickHouse. The compute engine supports deterministic scenario outer loops and stochastic inner-loop reserves (CPU or GPU), and can distribute reserve batches across a network of workers. A Go coordination service provides the user-facing surface: job submission, live block-month dashboards, and an audit portal with complete lineage back to source data.

The system is built around the principle that actuarial production systems break when data is copied — so the engine reads directly from source systems (PostgreSQL or CSV) with no intermediate staging.

## Key Features

### Compute engine (Rust)

- **Accounting-centric projections** — every financial event is an immutable, double-entry transaction with a balanced journal entry
- **Multi-basis ledger** — every event posts once to an eight-digit account and is presented per basis (STAT and GAAP) through a configuration-driven presentation layer, with IRC §7702 tax compliance as a diagnostic layer
- **Flexible product engine** — cycle-driven UL, IUL (index segments with cap/floor/par and averaging), VUL (asset-class returns), and GUL (shadow accounts + CG bucket system), with no-lapse guarantee, policy loans, withdrawals, and maturity processing
- **Fixed product engine** — Term and Whole Life (including ISWL and participating Whole Life)
- **Composable assumptions** — reusable components (mortality, lapse, expenses, premium behavior) assembled by recipe per valuation basis, with `Arc`-cached sharing
- **ALM orchestrator** — six-phase loop over assets and liabilities with bond portfolios, MBS (prepayment and default models), interest rate swaps, policy loans, and cash
- **Stochastic inner-loop reserves** — CPU or GPU (wgpu — Metal on macOS, Vulkan on Linux/Windows, DX12 on Windows), with a hybrid CPU-asset/GPU-liability mode and roll-forward asset/liability generator
- **Economic scenarios** — AIRG reader (Academy Interest Rate Generator CSVs) and a 3-factor CIR generator (NAIC GOES), run as a deterministic outer loop with per-scenario fresh block state
- **Distributed reserve compute** — reserve batches dispatched to local, remote, or hybrid worker pools over HTTP/JSON
- **Reinsurance** — coinsurance and YRT treaties with explicit DR/CR direction control

### Coordination service (Go)

- Multi-user job management with SSE progress streaming
- Live dashboard with sparklines for block-month results (AV, MV, cash flow, policy count) and click-to-expand monthly detail
- Audit portal with product, assumption, and rate-table inspection, lineage verification, run manifests, and CG waterfall detail
- Contract source abstraction — CSV for dev, PostgreSQL snapshot queries for production, with table/snapshot column/filter all user-specified
- Prometheus `/metrics` endpoint on each worker

### Data handling

- **No copies in production** — the engine reads contracts and holdings directly from source systems
- **Unified holdings loader** — bonds, MBS, and swaps from a single CSV, with column aliasing for Schedule D and N-PORT formats
- **Ledger aggregation** — ClickHouse → PostgreSQL monthly-by-account rollup, opt-in via environment flag

## Architecture

```
Data Sources (PostgreSQL or CSV)
        │  direct reads — no copies
        ▼
┌────────────────┐        ┌──────────────────────┐
│  Go Server     │ ◀────▶ │  Rust Engine         │
│  (rips-server) │        │  (rips-engine)       │
│                │        │                      │
│  jobs, SSE,    │        │  ALM, reserves,      │
│  dashboard,    │        │  scenarios, GPU      │
│  audit portal  │        │                      │
└───────┬────────┘        └──────────┬───────────┘
        │                            │
        │                            │ HTTP/JSON dispatch
        │                            ▼
        │                  ┌──────────────────┐
        │                  │  Remote Workers  │
        │                  │  (CPU or GPU)    │
        │                  └──────────────────┘
        │                            │
        │                            │ bulk writes
        │                            ▼
        │                 ┌──────────────────────┐
        │                 │  ClickHouse          │
        │                 │  (working ledger)    │
        │                 └──────────┬───────────┘
        │                            │ monthly rollup
        │                            ▼
        │                 ┌──────────────────────┐
        └─────────────── ▶│  PostgreSQL          │
                          │  (books of record)   │
                          └──────────────────────┘
```

## Technology Stack

| Layer | Technology |
|-------|-----------|
| Compute engine | Rust (stable) |
| GPU compute | wgpu (Metal / Vulkan / DX12) |
| Coordination service | Go 1.27+ |
| Working ledger | ClickHouse |
| Books of record | PostgreSQL 14+ |
| Engine ↔ worker transport | axum + reqwest (Rust), go-chi (Go) |

## Workspace Structure

```
rips/
├── Cargo.toml              # Workspace root: ., insurance-core, actuarial-math, flexible-engine, demo
├── AGENTS.md               # Project-wide guidance
├── src/                    # Engine library and binaries
│   ├── engine.rs           # Shared types (RunConfig, ProgressEvent, ...)
│   └── bin/
│       ├── rips-engine/    # Machine-consumable projection CLI for Go
│       └── rips-data.rs    # Git-backed data source management
├── insurance-core/         # Data, accounting, ALM, asset modeling
├── actuarial-math/         # Pure actuarial math & fixed/annuity drivers (no DB dependencies)
├── flexible-engine/        # Universal Life cycle driver & UL/product TOML formats (ADR-004)
├── demo/                   # Runnable demos and experiments
├── rips-server/            # Go coordination service (not a cargo member)
│   └── cmd/                # server, worker, prune, audit-workbook binaries
├── docs/                   # Architecture docs, planning, references
├── spec/                   # Feature specifications (scope, requirements, design, tasks)
├── migrations/             # PostgreSQL and ClickHouse schema migrations
├── data/                   # Products, assumption bundles, rate tables, holdings, scenarios
└── training-data/          # Decision documentation (per-entry JSON)
```

Crate-specific details live in each crate's own `AGENTS.md`.

## Getting Started

### Prerequisites

- **Rust** — latest stable
- **Go** — 1.27+ (required to build `rips-server`)
- **PostgreSQL** — 14+
- **ClickHouse** — for the working ledger
- **GPU toolchain** (optional) — Metal, Vulkan, or DX12 drivers if you plan to enable the `gpu` feature

### Building

```bash
# Clone
git clone https://github.com/rips-rs/rips.git
cd rips

# Build the Rust workspace (CPU only)
cargo build --release

# Build with GPU inner-loop support (wgpu auto-selects the backend)
cargo build --release --features gpu

# Build the Go coordination service
cd rips-server && go build ./cmd/server && go build ./cmd/worker
```

### Running

```bash
# Single-scenario projection from a JSON config
./target/release/rips-engine run --config run.json

# Multi-scenario ALM across AIRG CSVs
./target/release/rips-engine run-scenarios --config run.json

# Start a remote reserve worker (accepts reserve batches over HTTP)
./target/release/rips-engine serve-worker --port 9090
```

See [AGENTS.md](AGENTS.md) for distributed cluster setup, contract-source configuration, and environment variables.

### Development

```bash
cargo fmt                                                            # Format
cargo clippy --workspace --all-features --all-targets -- -D warnings # Lint (CI quality gate)
cargo check                                                          # Type check
cargo test --workspace                                               # Full test suite (including doctests)
```

## Documentation

- [AGENTS.md](AGENTS.md) — top-level project guidance and invariants
- [docs/implementation/completed_features.md](docs/implementation/completed_features.md) — feature-by-feature catalog with design-doc and spec links
- [docs/architecture/system_overview.md](docs/architecture/system_overview.md) — complete system architecture
- [docs/planning/](docs/planning/) — phase-by-phase planning and design documents
- [docs/operations/infrastructure_operations_guide.md](docs/operations/infrastructure_operations_guide.md) — deployment and operations
- [docs/architecture/error_and_warning_logging.md](docs/architecture/error_and_warning_logging.md) — structured diagnostics, direction-change detection, and ClickHouse error/diagnostic tables (`run_errors`, `system_errors`, `direction_changes`, `block_diagnostic_counts`)
- [CONTRIBUTING.md](CONTRIBUTING.md) — development guidelines and commit conventions
- [SECURITY.md](SECURITY.md) — security policy

## Project Status

The system is in active development beyond the original Phase 1–3 roadmap, with production-grade ALM, reserve valuation (CPU and GPU), distributed compute, and a full Go coordination layer. For a feature-by-feature breakdown see [docs/implementation/completed_features.md](docs/implementation/completed_features.md); for deferred items and their revival triggers see [docs/planning/deferred_decisions.md](docs/planning/deferred_decisions.md).

## Contributing

Contributions are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) for development guidelines, [SECURITY.md](SECURITY.md) for the security policy, and the documentation in `/docs` to understand the architecture and design principles.

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option. Third-party attributions are listed in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES).

## Contact

[Contact information to be added]
