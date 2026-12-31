# Welcome to the RIPS Wiki

The **Rust Insurance Projection System (RIPS)** is a hybrid platform designed for high-performance insurance projections, asset/liability management (ALM), and reserve valuation. It combines a high-speed, safety-critical Rust compute engine with a Go-based coordination service for multi-user job management, real-time dashboards, and audit logging.

## Architectural Overview

RIPS runs long-horizon projections with double-entry accounting at every step, creating millions of balanced journal transactions. These feed a high-throughput working ledger in ClickHouse, which is subsequently rolled up into PostgreSQL for formal books of record.

```
                  ┌──────────────────────┐
                  │   Go coordination    │
                  │    (rips-server)     │
                  └──────────┬───────────┘
                             │
                             ▼ HTTP/JSON Dispatch
                  ┌──────────────────────┐
                  │  Rust compute engine │
                  │    (rips-engine)     │
                  └──────────┬───────────┘
                             │
            ┌────────────────┴────────────────┐
            ▼                                 ▼
┌──────────────────────┐           ┌──────────────────────┐
│  ClickHouse Ledger   │ ────────> │  PostgreSQL Records  │
└──────────────────────┘  Rollup   └──────────────────────┘
```

---

## Wiki Navigation Portal

### Getting started

* **[[Building Your First Projection]]** — End-to-end walkthrough: pick a product, pick (or build) the assumption bundles, write the run config, validate, run.
* **[[TOML Field Locator]]** — "Where does X belong?" Alphabetical lookup across product, bundle, run-config, and overlay artifacts.

### Reference

* **[[Configuration Guide]]** — The four-artifact model (product, bundle, run config, optional overlay), real TOML snippets, dual-shape transition notes, developer-side code pointers.
* **[[Developer Guide]]** — Workspace layout, build commands, testing paradigms, pointers into the Rust and Go modules.
* **[[Operations Guide]]** — Deploying the server/workers, setting up ClickHouse/PostgreSQL, GPU compute, environment variables.
* **[[Glossary & Account Codes]]** — Actuarial glossary, GAAP/STAT account mapping prefixes, and ledger table schemas.

---

*For detailed code-level documentation, ADRs, and planning documents, see the [docs/](https://github.com/rips-rs/rips/tree/master/docs) directory in the main repository.*
