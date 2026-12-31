# Implementation

Detailed "as-built" records of significant deliveries — what was built, how,
and the decisions made along the way. Pairs with [`../planning/`](../planning/)
(forward-looking design and deferred items).

[completed_features.md](completed_features.md) is the single rollup of
everything that's shipped, kept in lockstep with `AGENTS.md`. The numbered and
named documents below are deeper records of individual deliveries.

## Numbered records

1. [01_clickhouse_integration.md](01_clickhouse_integration.md) — ClickHouse
   client for high-volume projection storage
2. [02_core_types_implementation.md](02_core_types_implementation.md) —
   foundation domain types (accounts, transactions, policies)
3. [03_database_setup_and_migrations.md](03_database_setup_and_migrations.md) —
   PostgreSQL configuration, connection management, schema migrations
4. [04_clickhouse_schema_and_configuration.md](04_clickhouse_schema_and_configuration.md) —
   ClickHouse working-ledger schema and secure configuration
5. [05_attribution_decomposition.md](05_attribution_decomposition.md) —
   waterfall decomposition of mortality/lapse adjustment layers into cash-flow impacts
6. [06_alm_orchestrator.md](06_alm_orchestrator.md) — asset-liability management
   orchestrator (6-phase loop, bond portfolio, inner-loop reserves)
7. [07_run_manifest_results_viewer.md](07_run_manifest_results_viewer.md) —
   run manifests with engine-input hashes and the portal run viewer

## Named records

- [completed_features.md](completed_features.md) — master rollup of completed work
- [rips_data_cli.md](rips_data_cli.md) — git-backed data source management CLI
- [tracestore_v01.md](tracestore_v01.md) — Slice 1 of the ClickHouse-backed
  per-policy-month tracestore (formerly `docs/migrations/tracestore_v01.md`)

## Format

Each numbered/named record covers, at a minimum: date completed, overview,
implementation details, issues resolved, validation, and code locations. New
records are added by following the next available number (or, for cross-cutting
work that doesn't fit a numeric series, a descriptive filename).
