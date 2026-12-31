# RIPS Operations Guide

This guide details the deployment, configuration, and monitoring of the RIPS application suite in staging and production.

---

## Deployment Architecture

RIPS is designed as a distributed, high-performance system:

```
               ┌───────────────────────┐
               │    Go Web Server      │
               │ (dashboard, scheduler)│
               └───────────┬───────────┘
                           │
             ┌─────────────┴─────────────┐
             ▼                           ▼
    ┌─────────────────┐         ┌─────────────────┐
    │  Worker Node 1  │         │  Worker Node 2  │
    │  (CPU or GPU)   │         │  (CPU or GPU)   │
    └────────┬────────┘         └────────┬────────┘
             │                           │
             └─────────────┬─────────────┘
                           ▼
               ┌───────────────────────┐
               │  ClickHouse Ledger    │
               │ (analytical database) │
               └───────────┬───────────┘
                           │ Rollup
                           ▼
               ┌───────────────────────┐
               │   PostgreSQL DB       │
               │  (books of record)    │
               └───────────────────────┘
```

* **Go Web Server**: Serves user dashboards, schedules jobs, and orchestrates projections.
* **Worker Nodes**: Run the Rust compute engine to execute projection runs and stochastic reserves (can scale horizontally and run on GPUs via WebGPU).
* **ClickHouse**: The primary data lake storing detailed double-entry projection journals (millions of rows).
* **PostgreSQL**: Stores metadata, product tables, contract data sources, and the monthly aggregated books of record.

---

## Datasets and Migrations

Before running projections, both database schemas must be migrated (see [`migrations/README.md`](https://github.com/rips-rs/rips/blob/master/migrations/README.md) for the full inventory):

```bash
# PostgreSQL — Go server & inforce tables (rips-server/internal/database/migrations/)
# Applied automatically on `rips-server` startup via its embedded migration runner.

# PostgreSQL — Core accounting / Chart of Accounts tables (migrations/*.sql)
# Applied manually with `psql "$DATABASE_URL" -f migrations/<file>.sql`.

# ClickHouse — Working ledger & tracestore (reads ~/.clickhouse-client/config.xml)
./migrations/clickhouse/run_migrations.sh
```

---

## Deploying Worker Nodes

Workers run a lightweight HTTP daemon listening for projection reserve batches dispatched by the Go coordination layer:

```bash
# Launch CPU-exact worker on port 9090 (default)
./target/release/rips-engine serve-worker --port 9090

# Launch GPU-enabled worker (explicit opt-in required; requires `--features gpu` build)
./target/release/rips-engine serve-worker --port 9090 --use-gpu
```

---

## Ledger Analysis and ClickHouse Queries

ClickHouse serves as our high-performance analytical engine. Key actions include:
* Running transaction audit logs.
* Calculating balance sheet rollups.
* Tracking calculation trace logs.

For standard operational scripts, see the [clickhouse_queries.md](https://github.com/rips-rs/rips/blob/master/docs/operations/clickhouse_queries.md) query cookbook.
For infrastructure provisioning, sizing, and security rules, see the [infrastructure_operations_guide.md](https://github.com/rips-rs/rips/blob/master/docs/operations/infrastructure_operations_guide.md).
