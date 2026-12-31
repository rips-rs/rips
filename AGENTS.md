# AGENTS.md

Guidance for coding agents and contributors working in `rips-rs/rips`.

## Overview

The Rust Insurance Projection System (RIPS) is an accounting-centric insurance
projection engine with double-entry ledger integrity, flexible product modeling,
ALM asset simulation, scenario generation, and a Go coordination/audit server.

## Core Principles

1. **Accounting-centric double-entry:** every financial event is a balanced
   transaction (debits = credits) with an immutable audit trail.
2. **Post once, present per basis:** accounts are eight-digit `AA-BB-CC-DD` codes
   with no basis letter; `[[presentation]]` in `config/product_mappings.toml`
   maps accounts to financial-statement lines per basis.
3. **Six-phase month loop:** each ALM month advances through credited-rate
   determination, policy stepping, cash-flow/asset processing, month-end
   valuation, inner-loop reserves/carry, and accounting/trace emission.
4. **No silent degradation:** fail loudly or emit structured diagnostics and
   manifest counts rather than dropping policies, truncating horizons, or
   falling back silently.
5. **External ground truth:** validate new mathematical models against
   independent closed-form or published benchmarks with hard assertions. Keep
   all committed fixtures MIT/Apache-2.0 compatible.

## Workspace Layout

- `actuarial-math/` — pure actuarial primitives and fixed-product engine (no DB deps)
- `flexible-engine/` — Universal Life cycle engine (depends on `actuarial-math`)
- `insurance-core/` — double-entry accounting, ALM, asset modeling, ClickHouse/PG
- `src/` — `rips-engine` binary and orchestration library
- `demo/` — runnable demos and micro-benchmarks
- `rips-server/` — Go coordination service, worker, audit portal, web UI
- `starter/` — minimal clean-room synthetic starter kit (`RIPS_DATA_DIR=starter/data`)
- `data/` — minimal engine reference/method/corridor/lapse fixtures
- `migrations/` — PostgreSQL and ClickHouse schema migrations

## Quality Gate & Common Commands

```bash
make fmt       # cargo fmt -- --check + gofmt -l
make lint      # cargo clippy --workspace --all-features --all-targets -- -D warnings + go vet ./...
make test      # cargo test --workspace + go test ./... + offline WGSL validation
```

## Running With External Data

Point any binary at a run root containing sibling `data/` and
`config/product_mappings.toml` using `--data-dir` or `RIPS_DATA_DIR`:

```bash
RIPS_DATA_DIR=starter/data cargo run --bin rips-engine -- run \
  --config starter/data/sample_runs/starter_smoke.json \
  --output-dir ./output --dry-run
```

## Conventions

- Follow Conventional Commits (`feat`, `fix`, `docs`, `refactor`, `test`, `perf`, `chore`).
- Keep changes minimal and surgical; verify tests before claiming completion.
- Update `CHANGELOG.md` under `[Unreleased]` for user-visible changes.
