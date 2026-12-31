# RIPS Documentation

Documentation for the Rust Insurance Projection System. Organized by reader
intent — pick the section that matches what you're trying to do.

For the current working state of the system, also see:

- [`../README.md`](../README.md) — project overview and getting started
- [`../AGENTS.md`](../AGENTS.md) — top-level guidance, kept in lockstep with the code
- [`implementation/completed_features.md`](implementation/completed_features.md) — feature-by-feature catalog

Per-crate guidance lives next to each crate:
[`insurance-core`](../insurance-core/AGENTS.md) ·
[`actuarial-math`](../actuarial-math/AGENTS.md) ·
[`flexible-engine`](../flexible-engine/AGENTS.md) ·
[`rips-server`](../rips-server/AGENTS.md) ·
[`demo`](../demo/AGENTS.md).

## I want to understand how the system works

Start with [architecture/](architecture/). It covers the transaction model and
projection engine, the layering between `actuarial-math`, `flexible-engine`
and `insurance-core`,
the chart of accounts, and the bookkeeping conventions for policy-year vs
calendar-year accounting.

## I'm configuring a product

[products/](products/) has specifications for every product family (UL/GUL/IUL/VUL/SUL,
fixed life, ISWL, par WL, variable annuity, fixed annuity, policy loans) and the
TOML configuration references: product TOMLs (`data/products/*.toml`),
assumption bundles and components (`data/assumptions/use-cases/*.toml`),
projection-assumptions overlays (`data/projection-assumptions/*.toml`), and
reinvestment config (`RunConfig.reinvestment`).

## I'm planning or scoping new work

[planning/](planning/) holds active design notes (`scaling.md`,
`face_amount_changes.md`, `calculation_trace_viewer.md`) and trigger-based
deferred items (`deferred_decisions.md`, `columnar_scenario_curve_storage.md`).

## I'm looking at what's already been built

[implementation/](implementation/) is the archive of as-built records — one
document per significant delivery, with `completed_features.md` as the
authoritative feature catalog (per `AGENTS.md §8`, `AGENTS.md` keeps durable
rules and orientation rather than duplicating feature status).

## I'm running or operating the system

[operations/](operations/) covers the deployment topology, scaling guidance,
and a query cookbook for the working-ledger ClickHouse cluster.

## I'm adding a value to the ledger, or need one that isn't there

[architecture/projection_to_ledger.md](architecture/projection_to_ledger.md) —
how a computed value becomes a posting, and the rule that the projection emits
primitives while the presentation is constructed by rule. Read it with
[architecture/chart_of_accounts.md](architecture/chart_of_accounts.md) for the
accounts, [architecture/statutory_accounting.md](architecture/statutory_accounting.md)
for what the statutory basis requires of each posting, and
[architecture/value_capture.md](architecture/value_capture.md) for the GAAP
findings. The `map-item-to-account` skill walks the steps.

## I'm making (or reviewing) a design decision

[design/adrs/](design/adrs/) holds numbered architecture decision records.
Open one before diverging from a documented choice. Broader, less-formal
design notes — including UI handoff bundles — live alongside under
[design/](design/).

## I'm contributing code

[development/](development/) covers the flexible engine guide, the
deprecation policy, and the documentation/storage format policy (Markdown vs.
HTML). Cross-cutting standards (commit format, code-quality
gate) are in the top-level [`CONTRIBUTING.md`](../CONTRIBUTING.md) and
[`AGENTS.md`](../AGENTS.md).

## I need a CLI tool

[tools/](tools/) documents the supporting utilities — `rips-data` for git-
backed data source management, and the storage benchmark.

## I want a contract or spec for a feature

- [`../spec/`](../spec/) — active per-feature specification folders (`scope.md`,
  `requirements.md`, `design.md`, `tasks.md`) for most features and subsystems.
- [specs/](specs/) — standalone single-file specifications (`git_source_provenance.md`,
  `rila.md`, `va_rider_extensions.md`).

## I need domain reference material

[reference/](reference/) — consolidated model specifications (reserve and
valuation framework, ESG and yield curves, asset models and valuation analytics,
core actuarial primitives, mortality tail) and design principles
(`conceptual_framework.md`).

## I'm writing a stress test

[testing/](testing/) — notes on test strategy beyond the standard
unit/integration suites.

## I'm checking a number against an external source

[verification/](verification/) — verification reports that reconcile RIPS
output against published references (currently the GOES scenario generator
and its implied credit spreads).

## I'm chasing a performance regression

[performance/](performance/) — profiling write-ups, baseline logs, and the reasoning behind
performance-motivated restructurings: the September 2026 engine audit
(scaling, flamegraphs, allocations, the ledger write), scenario-generation
decoupling, and the append-only [GPU benchmark log](performance/gpu_benchmarks.md).
Operational scaling guidance lives in [operations/](operations/)
and forward-looking capacity work in [planning/scaling.md](planning/scaling.md).

## I'm changing data that already exists

[migrations/](migrations/) — one note per behaviour or data migration that
affects existing runs or stored artifacts, recording what flipped, when, and
what to do with data written before the change. Database schema migrations live
across three directories documented in [`../migrations/README.md`](../migrations/README.md)
(`rips-server/internal/database/migrations/`, `migrations/clickhouse/`, and
`migrations/*.sql`).

## I'm updating the wiki

[wiki_templates/](wiki_templates/) — source for the published wiki pages.
Edit here, never in the wiki repository; `scripts/setup_wiki.sh` clones the
wiki and copies these over. Because the published pages live in a separate
repository, links out of these templates must be absolute repository URLs,
not relative paths.

## Demos and benchmarks

Runnable binaries live in `demo/src/bin/`. See
[`../demo/AGENTS.md`](../demo/AGENTS.md) for the committed list and usage.
Run with `cargo run -p rips-demo --bin <name>` (add `--release` for
benchmarks). Scratch demos use the `scratch_` prefix and are gitignored.
