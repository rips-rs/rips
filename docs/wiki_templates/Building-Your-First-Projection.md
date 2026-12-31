# Building Your First Projection

This page is a step-by-step walkthrough for setting up a RIPS
projection end-to-end. Audience: an actuary who has the engine built
locally and wants to run a real projection for the first time.

For the conceptual model behind each artifact, see the
[[Configuration Guide]]. For "where does X belong?" lookups, see the
[[TOML Field Locator]].

---

## What you will produce

By the end of this walkthrough you will have:

1. **A product TOML** describing the contract.
2. **One assumption bundle** for outer-loop projection assumptions
   (typically a best-estimate or pricing bundle).
3. **One or more assumption bundles** for inner-loop reserve
   assumptions (one per basis your product reports).
4. **A run config JSON** naming all of the above plus the inforce
   data, scenarios, and asset model.
5. *(Optional)* A projection-assumptions overlay if your study calls
   for non-default policyholder behavior (e.g. NLG-minimum premiums,
   high withdrawal rates for asset-adequacy work).

You can re-use existing files at each step rather than authoring from
scratch — most first-time runs reuse a production product and a
production bundle, and only the run config is new.

---

## Step 0 — Confirm your environment

```bash
# From the repo root.
cargo build --release                      # CPU-only
cargo build --release --features gpu       # GPU-enabled (Metal/Vulkan)
```

The `rips-engine` binary lands in `target/release/rips-engine`.
Subcommands you will use here: `validate`, `inspect`, `run`.

The Go server is optional for the first projection — you can run the
engine directly. Set it up later when you want the dashboard and
job-management surface.

---

## Step 1 — Pick or author a product

```bash
ls data/products/
# gul_lifetime.toml     iul_accumulation.toml   sul_survivorship.toml
# ul_banded.toml        ul_standard.toml        vul_custom.toml
```

If one of the existing products fits your contract, point at it. To
inspect a product's mechanics:

```bash
./target/release/rips-engine inspect | jq '.products[] | select(.product_id == "UL_2025_Standard")'
```

If you are authoring a new product, copy
[data/products/ul_standard.toml](https://github.com/rips-rs/rips/blob/master/data/products/ul_standard.toml)
as a starting point and edit. The fields you almost always change:

- `[product] product_id`, `valuation_group`, `guaranteed_interest_rate`
- `[constraints] issue_age`, `face_amount` ranges, `default_db_option`
- `[[charges]]` rows for your product's policy fee, premium load,
  unit load
- `[surrender_schedule]` if your product has one
- `[[rate_table_mappings]]` to your COI and unit-load CSVs
- `[[valuation_bases]]` naming the method library entry and
  `assumption_set` (bundle id) for each basis

Full field reference:
[product_toml_reference.md](https://github.com/rips-rs/rips/blob/master/docs/products/product_toml_reference.md).

---

## Step 2 — Pick the outer-loop bundle

This is the assumption set that drives the projection itself —
mortality, lapse, expenses, credited rate, etc. For pricing /
cash-flow / best-estimate / earnings work, you want a best-estimate
bundle.

```bash
ls data/assumptions/use-cases/
# pricing_2025Q1.toml          vm20_statutory_2025Q1.toml
```

Open the sample bundle to see the section layout in production form:
[pricing_2025Q1.toml](https://github.com/rips-rs/rips/blob/master/data/assumptions/use-cases/pricing_2025Q1.toml).

If you need to author a new bundle, copy that file and edit. Required
sections (`[discount]`, `[inflation]`, `[mortality]`) plus whatever
behavior / expenses / commissions / credited-rate the use case calls
for. The bundle's `bundle_id` (root key) must be unique across the
registry — convention is `<purpose>_<vintage>`, e.g.
`pricing_2025Q1`, `gaap_best_estimate_2026Q1`.

> If you skip this step entirely, RIPS auto-selects the bundle bound
> to your product's `best_estimate` basis (or `statutory` as a
> fallback). For a true first projection, accepting the default is
> reasonable.

---

## Step 3 — Pick the inner-loop bundles (per basis)

Each basis your product reports (statutory, best-estimate, NLG,
alt-min, GAAP DAC) gets its own bundle — that's the heart of the
"one bundle = one use case" shape.

In the product TOML, every `[[valuation_bases]]` block carries an
`assumption_set` field naming the bundle it consumes:

```toml
[[valuation_bases]]
name           = "statutory"
method         = "ul_crvm_model_reg"
assumption_set = "ul_standard_statutory_2025Q1"   # ← the bundle id

[[valuation_bases]]
name           = "best_estimate"
method         = "best_estimate_pv_continue_current"
assumption_set = "gaap_best_estimate_2025Q1"
```

For the legacy assumption files still living at `data/assumptions/*.toml`
(not `use-cases/`), the loader synthesizes a bundle id automatically as
`<group>_<basis>_legacy`. So existing product TOMLs that say
`assumption_set = "ul_standard"` continue to work without edits during
the rollout window — they resolve to e.g.
`ul_standard_statutory_legacy` under the hood.

If you want to **override** a basis's bundle for one specific run
(without editing the product TOML), use `basis_overrides` in the run
config — see Step 4.

---

## Step 4 — Write the run config

A run config is a JSON file in `data/configs/`. The minimal shape:

```json
{
  "run_name":            "First projection",
  "projection_date":     "2026-01-01",
  "contract_file":       "inforce/policies.csv",
  "projection_months":   360,
  "asset_model":         "bond_portfolio",
  "holdings_file":       "inforce/nport_sample_holdings.csv"
}
```

What this resolves implicitly:

- **Outer-loop bundle** → whichever bundle the product's
  `best_estimate` basis names (fallback: `statutory` basis).
- **Per-basis bundles** → whatever the product's `[[valuation_bases]]`
  block specifies for each basis.

If you want to be explicit (recommended for any run that goes into
formal reporting), name the bundles directly:

```json
{
  "run_name":            "VM-20 Q2 refresh",
  "projection_date":     "2026-04-01",
  "contract_file":       "inforce/ul_inforce_2026q2.csv",
  "projection_months":   720,
  "asset_model":         "bond_portfolio",
  "holdings_file":       "inforce/nport_2026q2.csv",
  "credit_spread_file":  "tables/credit_spreads/credit_spreads.csv",

  "outer_loop_assumption_bundle": "pricing_2025Q1",
  "basis_overrides": {
    "statutory":     "vm20_statutory_2025Q1",
    "best_estimate": "gaap_best_estimate_2025Q1"
  }
}
```

Real reference: [data/configs/full_portfolio_test.json](https://github.com/rips-rs/rips/blob/master/data/configs/full_portfolio_test.json).

---

## Step 5 *(optional)* — Projection-assumptions overlay

Use an overlay only when you want a behavior assumption that *differs*
from what the outer-loop bundle implies, or when you want to flip a
study from central-estimate to adverse-policyholder without rebuilding
the bundle.

Real reference: [data/projection-assumptions/example_conservative_ph.toml](https://github.com/rips-rs/rips/blob/master/data/projection-assumptions/example_conservative_ph.toml).

Add to the run config:

```json
"projection_assumptions": "projection-assumptions/example_conservative_ph.toml"
```

> During the assumption-bundle rollout (Step 1, current), this overlay
> is the canonical place to set `premium_strategy`, `withdrawal_rate`,
> `loan_utilization_rate`, and `[lapse_prevention]` toggles. The
> bundle's `[behavior]` section will absorb more of this content in
> later rollout steps; until then, treat the overlay as authoritative
> for those four fields specifically.

---

## Step 6 — Validate

```bash
./target/release/rips-engine validate --config data/configs/your_run.json
```

This loads every referenced product, bundle, scenario, and rate
table — it surfaces missing files, mismatched bundle ids, validation-
rule failures, and unresolvable references **before** you start a run.

Exit code 0 = clean. Non-zero = read the message and fix the named
file.

---

## Step 7 — Run

Direct engine invocation (no Go server, no dashboard):

```bash
./target/release/rips-engine run --config data/configs/your_run.json
```

Progress emits as JSON-lines on stdout. Trace artifacts land in the
configured tracestore (ClickHouse `policy_monthly_period` table by
default). Run manifest is written to disk so the audit portal can
reconstruct the run after the fact (NFR-004 reproducibility from
manifest).

For a managed run with dashboard and SSE progress, submit through the
Go server's new-run form instead — see [[Operations Guide]].

---

## When something doesn't work

| Symptom | Most likely cause | Fix |
|---|---|---|
| `bundle 'X' must match ^[a-z][A-Za-z0-9_]*$` | bundle_id starts with a digit or uppercase | rename to start with a lowercase letter |
| `inflation.mode = Flat requires a 'rate'` | inflation section missing `rate` | add `rate = 0.025` (or whatever) under `[inflation]` |
| `commission row 'X' uses dollar basis ...` | a `[[commissions.items]]` row has a `PerPolicy`-style basis | switch to a `PercentOf*` basis (commissions are always percentage-based) |
| `expense row 'X' has inflates=true on a percent-basis` | row has `inflates = true` on a `PercentOf*` basis | change to `inflates = false` — percent bases inflate via their underlying quantity |
| `no basis 'best_estimate' or 'statutory' on product` | run config didn't name `outer_loop_assumption_bundle` and the product TOML has neither basis name | add an explicit `outer_loop_assumption_bundle` to the run config |
| `bundle 'X' not found for issue_date Y` | bundle's `effective_start` is after the policy's `issue_date` | use a bundle whose effective period covers the issue cohort |
| Numbers don't match a prior run after a bundle edit | numeric regression — bundle data changed | run the inner-loop regression test for the affected product; investigate the delta |

---

## Related pages

- [[Configuration Guide]] — the four-artifact model and where each lives
- [[TOML Field Locator]] — "where does X belong?"
- [[Operations Guide]] — running through the Go server with the dashboard
- [[Developer Guide]] — workspace layout and build commands
