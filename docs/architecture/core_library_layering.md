# Core Library Layering

RIPS separates pure actuarial calculations from product drivers and database/ALM
orchestration so every product builds on a single, reusable mathematical
foundation (DRY). See also [ADR-004](../design/adrs/004_flexible_engine_crate.md)
and [system_overview.md](system_overview.md).

## Layering Overview

1. **Pure Math & Primitives Layer (`actuarial-math`):** Dependency-free building
   blocks — mortality tables and generational improvements, interest/yield curves,
   decrement tables, economic scenario generation (CIR/GOES, equity regimes,
   credit spreads), GPU kernels, and the policy-month drivers for fixed life,
   ISWL, participating whole life, and deferred annuities (VA/FA/RILA).
2. **Flexible Product Engine Layer (`flexible-engine`):** Depends one-way on
   `actuarial-math` (ADR-004). Implements the Universal Life cycle driver
   (`FlexibleProductEngine`, `CycleStep`), reserve recipe framework, and product /
   assumption-bundle TOML loaders.
3. **Orchestration, Accounting & Data Layer (`insurance-core`):** Depends on both
   pure crates. Owns the six-phase ALM orchestrator, asset models, double-entry
   accounting bridge, chart of accounts, diagnostics, and ClickHouse/PostgreSQL
   clients.

```text
                +-------------------------------------+
                |    actuarial-math (pure math &      |
                |    fixed/annuity policy drivers)    |
                +------------------+------------------+
                                   ^
                 +-----------------+-----------------+
                 |                                   |
  +--------------+--------------+     +--------------+--------------+
  | flexible-engine (UL cycle   |     | insurance-core (ALM, assets,|
  | driver, recipes, TOMLs)     |<----+ accounting, DB/ClickHouse)  |
  +-----------------------------+     +-----------------------------+
```

## Key Properties

- **Single Source of Truth:** Shared actuarial primitives (rate conversions,
  mortality lookups, discounting, CTE aggregation, curve interpolation) live
  once in `actuarial-math` and are reused across every product family.
- **Guaranteed Consistency:** All products share the same underlying
  mathematical conventions (`policy_month::conventions`, `INFORCE_FLOOR`,
  `ProductDefinition` / `ContractFamily` / `CycleStep`).
- **Clear Dependency Direction:** Pure math crates carry zero database or
  async-runtime dependencies, keeping unit tests fast and deterministic.
