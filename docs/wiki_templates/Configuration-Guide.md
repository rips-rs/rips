# Configuration Guide

This page explains the artifacts you author to set up a projection, where
each lives on disk, and what each one is responsible for. It is split by
audience:

- **Authoring a projection** — for actuaries setting up a run.
- **Extending the engine** — for developers adding fields, sections, or
  wiring new behavior.

For "where does X belong?" lookups across artifacts, see the
[[TOML Field Locator]]. For an end-to-end walkthrough, see
[[Building Your First Projection]].

---

## For Actuaries Authoring a Projection

RIPS separates configuration into **four artifacts**, each with a single
responsibility. You will always author at least three of them; the
fourth is optional.

| # | Artifact | Lives in | What it answers |
|---|----------|----------|-----------------|
| 1 | **Product TOML**             | `data/products/*.toml`                     | What is this *contract*? (mechanics, charges *to* the policyholder, guaranteed rates, valuation bases the product supports) |
| 2 | **Assumption Bundle**        | `data/assumptions/use-cases/*.toml`        | What assumptions apply for *this use case*? (mortality, behavior, expenses, commissions, credited-rate strategy, inflation) — one file = one purpose (pricing study, statutory reserve, GAAP best-estimate, …) |
| 3 | **Run Config**               | `data/configs/*.json`                      | What study am I running? (which inforce, which scenarios, which outer-loop bundle, per-basis bundle overrides) |
| 4 | **Projection-Assumptions Overlay** (optional) | `data/projection-assumptions/*.toml` | Per-run policyholder behavior toggles applied on top of a bundle (premium strategy, withdrawal rate, loan utilization, lapse-prevention top-up) |

The cleanest mental model: **the product TOML defines what the contract
*is*; the assumption bundle says what we *believe* about the world; the
run config says what *study* we are doing.** The overlay is a focused
intervention layer where per-run actuarial judgments (e.g. "assume
adverse policyholders for this asset-adequacy run") sit.

### 1. Product TOML — the contract

Real example: [data/products/ul_standard.toml](https://github.com/rips-rs/rips/blob/master/data/products/ul_standard.toml).
Full field reference: [product_toml_reference.md](https://github.com/rips-rs/rips/blob/master/docs/products/product_toml_reference.md).
UL-specific deep-dive: [universal_life.md](https://github.com/rips-rs/rips/blob/master/docs/products/universal_life.md).

A product TOML carries:

- **Product identity** (`[product]`): product id, valuation group,
  guaranteed interest rate, COI rate convention.
- **Constraints** (`[constraints]`): valid issue-age range, face range,
  premium modes, default DB option.
- **Charges TO the policyholder** (`[[charges]]`): premium load,
  per-thousand unit load, policy fee, with separate current vs.
  guaranteed columns. *Note: these are charges the policyholder pays;
  the insurer's own expenses (acquisition, maintenance, overhead) live
  on the assumption-bundle side under `[expenses]`.*
- **Surrender schedule** (`[surrender_schedule]`).
- **Rate-table mappings** (`[[rate_table_mappings]]`): which COI / unit
  load / other tables apply for which categorical buckets (gender ×
  risk class).
- **Valuation bases** (`[[valuation_bases]]`): which method library
  entry computes each reserve basis (statutory, best estimate, NLG,
  alt-min), and the `assumption_set` reference naming the bundle that
  drives each basis's inputs.
- **Tax qualification** (`[tax_qualification]`): GPT or CVAT
  parameters when 7702 testing is on.

### 2. Assumption Bundle — one use case, full picture

Real examples:
- [data/assumptions/use-cases/pricing_2025Q1.toml](https://github.com/rips-rs/rips/blob/master/data/assumptions/use-cases/pricing_2025Q1.toml) — outer-loop pricing study
- [data/assumptions/use-cases/vm20_statutory_2025Q1.toml](https://github.com/rips-rs/rips/blob/master/data/assumptions/use-cases/vm20_statutory_2025Q1.toml) — inner-loop VM-20 prudent-estimate

Spec and migration record: [spec/assumption-bundles/](https://github.com/rips-rs/rips/tree/master/spec/assumption-bundles).
Schema reference: [assumption_toml_reference.md](https://github.com/rips-rs/rips/blob/master/docs/products/assumption_toml_reference.md).

A bundle file carries eleven top-level sections:

| Section | Carries |
|---|---|
| `bundle_id` (root) | Unique identifier; latest `effective_start ≤ issue_date` wins on resolve |
| `effective_start` / `effective_end` (root) | Coverage period for this bundle |
| `[discount]` | Annual discount/hurdle rate for PV calculations |
| `[earned_rate]` (optional) | Flat or vector override of the ALM-derived earned rate; useful for verification / illustration |
| `[inflation]` | `Flat` / `Vector` / `Scenario` — drives dollar-basis expense inflation |
| `[mortality]` | Table reference + ordered adjustment chain (company experience, regulatory margin, flat extras, age-group factors); `adjustment_order` says how multiplicative and additive rows combine; `improvement = { scale, base_year }` improves the table generationally, by the calendar year each policy attains each age |
| `[behavior]` | Lapse base/shock/dynamic; premium funding pattern; withdrawals (`utilization` is read by a variable annuity's elective withdrawal); loans — *forward-looking only; history stays on inforce records* |
| `[expenses]` | Company-side expense rows with `deferrable` flag (GAAP DAC) and `inflates` flag; `[[expenses.adjustments]]` row applies §9-style margins |
| `[commissions]` | Schedule rows with `deferrable` flag and up-to-target / over-target bases |
| `[credited_rate]` | Strategy (`Static`, `SpreadOffEarned`, `SpreadOffNewMoney`, `Portfolio`, `Indexed`), smoothing, sales inducements |
| `[index_returns.<index>]` (optional) | Monthly index returns by policy month (`monthly = [...]` or `annual = x`) for an IUL product's index segments on the current basis; a scenario run reads the scenario's equity path instead |

One bundle = one use case. If you need statutory reserves and a pricing
study, that's two bundle files. The product TOML's `[[valuation_bases]]`
list names which bundle drives each basis; the run config picks the
outer-loop bundle (REQ-090 / REQ-091).

### 3. Run Config — what study am I doing?

Real example: [data/configs/full_portfolio_test.json](https://github.com/rips-rs/rips/blob/master/data/configs/full_portfolio_test.json).

The run config names everything that varies per study:

```json
{
  "run_name":                  "VM-20 Q2 refresh — UL standard block",
  "projection_date":           "2026-01-01",
  "contract_file":             "inforce/ul_inforce_2026q2.csv",
  "projection_months":         360,
  "holdings_file":             "inforce/nport_2026q2.csv",
  "credit_spread_file":        "tables/credit_spreads/credit_spreads.csv",
  "asset_model":               "bond_portfolio",

  "outer_loop_assumption_bundle": "pricing_2025Q1",
  "basis_overrides": {
    "statutory":     "vm20_statutory_2025Q1",
    "best_estimate": "gaap_best_estimate_2025Q1"
  },

  "projection_assumptions":    "projection-assumptions/example_conservative_ph.toml"
}
```

`outer_loop_assumption_bundle` and `basis_overrides` are introduced by
the assumption-bundle rollout (see Status note below). Existing fields
keep working unchanged.

When `outer_loop_assumption_bundle` is omitted, RIPS resolves in order:
**(1)** the bundle bound to the product's `best_estimate` basis, **(2)**
the bundle bound to the `statutory` basis, **(3)** validation error if
neither exists.

### 4. Projection-Assumptions Overlay (optional)

Real example: [data/projection-assumptions/example_conservative_ph.toml](https://github.com/rips-rs/rips/blob/master/data/projection-assumptions/example_conservative_ph.toml).
Reference: [projection_assumptions_reference.md](https://github.com/rips-rs/rips/blob/master/docs/products/projection_assumptions_reference.md).

A small, optional overlay file for **per-run policyholder behavior
toggles**:

- `premium_strategy` — `level`, `nlg_minimum`, `solve_to_maturity`
- `withdrawal_rate` — fraction of eligible AV withdrawn per year
- `loan_utilization_rate` — fraction of AV continuously loaned
- `[lapse_prevention]` — closed-form premium top-up to prevent lapses

Why a separate file rather than baking it into the bundle? Two
reasons: (a) you often want to run the *same* bundle with different
behavior assumptions (adverse policyholder vs. central estimate), and
(b) this content is run-scoped — not a property of the use case the
bundle represents.

> **Section consumption status:**
> Each bundle section reports whether it is `CONSUMED` or `SCHEMA_ONLY` via
> `flexible_engine::assumption_bundle::section_statuses` (surfaced as chips in
> the audit portal, with one-shot `tracing::warn!` on any populated
> `SCHEMA_ONLY` section). Core bundle sections — `[mortality]`, `[discount]`,
> `[earned_rate]`, `[inflation]`, `[expenses]`, `[commissions]`,
> `[credited_rate]`, `[index_returns]`, and `[behavior]` (lapse, premium
> funding, withdrawals, loans) — are consumed by the engine; the
> `projection-assumptions` overlay remains available for per-run behavioral
> overrides on top of a bundle.

### Bundle directory layout

All committed assumption bundles live under `data/assumptions/use-cases/*.toml`
(one file per use case, keyed by root `bundle_id`). The legacy multi-basis
`ValuationAssumptionFile` / `BasisAssumptions` shape has been retired.

---

## For Developers Extending the Engine

The configuration surface is implemented across Rust and Go. Quick
pointers to the load-bearing modules:

### TOML parsing and validation

- **Product TOML**:
  [`flexible-engine/src/product_config.rs`](https://github.com/rips-rs/rips/blob/master/flexible-engine/src/product_config.rs) —
  `ProductConfigFile`. Hydrated with `ValuationMethodLibrary` (`flexible-engine/src/valuation_method.rs`) and built via `ProductConfigFile::build(...)`.
- **Assumption bundle**:
  [`flexible-engine/src/assumption_bundle.rs`](https://github.com/rips-rs/rips/blob/master/flexible-engine/src/assumption_bundle.rs) —
  `AssumptionBundle` + section structs, `validate_bundle`,
  `build_mortality_from_bundle` / `build_lapse_table_from_bundle`
  engine bridges, `section_statuses`, and contextual disposition /
  table-coverage resolution (`flexible-engine/src/assumption_disposition.rs`).
- **Projection-assumptions overlay**:
  [`flexible-engine/src/projection_assumptions.rs`](https://github.com/rips-rs/rips/blob/master/flexible-engine/src/projection_assumptions.rs) —
  `ProjectionAssumptionsFile`, `load_projection_assumptions`.

### Registry and resolution

- **`ValuationAssumptionRegistry`** (in
  [`flexible-engine/src/valuation_assumptions.rs`](https://github.com/rips-rs/rips/blob/master/flexible-engine/src/valuation_assumptions.rs))
  loads `AssumptionBundle` files from `data/assumptions/use-cases/` and resolves
  them by `(bundle_id, issue_date)` (latest `effective_start <= issue_date`
  wins). Legacy `ValuationAssumptionFile` / `BasisAssumptions` support has been
  retired.

### Spec and design

- [`spec/assumption-bundles/scope.md`](https://github.com/rips-rs/rips/blob/master/spec/assumption-bundles/scope.md) —
  feature overview, integration points, breaking changes.
- [`spec/assumption-bundles/requirements.md`](https://github.com/rips-rs/rips/blob/master/spec/assumption-bundles/requirements.md) —
  REQ-001 through REQ-120 (functional) + NFR-001 through NFR-005
  (non-functional).
- [`spec/assumption-bundles/design.md`](https://github.com/rips-rs/rips/blob/master/spec/assumption-bundles/design.md) —
  Rust types, dual-shape loader, registry, engine bridges, validation
  rules table, test strategy.
- [`spec/assumption-bundles/tasks.md`](https://github.com/rips-rs/rips/blob/master/spec/assumption-bundles/tasks.md) —
  six-step rollout plan, T-001 through T-065.
- [`spec/assumption-bundles/migration.md`](https://github.com/rips-rs/rips/blob/master/spec/assumption-bundles/migration.md) —
  block-by-block mapping from legacy to bundle shape.

### Adding a new field

The relevant pattern depends on which artifact the field belongs to.
Consult the [[TOML Field Locator]] to find the owning artifact, then:

| Artifact | Where the type lives | Validation extends |
|---|---|---|
| Product TOML | `flexible-engine/src/product_config.rs` | `ProductConfigFile::validate` |
| Assumption Bundle | `flexible-engine/src/assumption_bundle.rs` | `validate_bundle` (collect into `errors` vec; never short-circuit) |
| Run Config | `src/engine.rs::RunConfig` | run-start validation |
| Projection-Assumptions | `flexible-engine/src/projection_assumptions.rs` | `ProjectionAssumptionsFile::validate` |

For every new validation rule, add **both** a passing and a failing
test fixture (this is the convention enforced for V-01 through V-11 in
`assumption_bundle::tests`).

### Validating configurations from the CLI

```bash
# Validate a run configuration end-to-end (loads all referenced
# products, bundles, scenarios, tables).
./target/release/rips-engine validate --config data/configs/<your_run>.json

# Catalog dump for the audit portal — emits one record per product,
# assumption file/bundle, scenario set, and rate table.
./target/release/rips-engine inspect
```

---

## Related pages

- [[Building Your First Projection]] — end-to-end walkthrough
- [[TOML Field Locator]] — "where does X belong?" lookup
- [[Developer Guide]] — workspace layout and build commands
- [[Operations Guide]] — deployment and monitoring
- [[Glossary & Account Codes]] — actuarial terms and ledger conventions
