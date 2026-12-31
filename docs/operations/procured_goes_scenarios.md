# Using Procured NAIC GOES Scenarios (Exact-Match Reserves)

RIPS's own interest-rate generator is the *same 3-factor extended-CIR family* as
NAIC GOES, verified closed-form (see the
[GOES verification report](../verification/goes_verification_report.md)), but it
**cannot** reproduce GOES path-by-path (Conning's proprietary GEMS RNG), and a
published-parameter reproduction leaves an intrinsic ~24 bps distributional
residual. When a calculation must use the *exact* prescribed scenarios — a
regulator-facing VM-20 stochastic reserve or VM-21 — the right move is to **procure
the official GOES data and use it directly**.

This page shows how to wire a procured GOES scenario set into RIPS's **inner-loop
reserve** scenario registry.

## 1. Load the procured set into ClickHouse

Procure the official GOES output (e.g. the *Basic Data Set* for the valuation date)
and load it into ClickHouse in the published column layout. The goes-verification
work loaded the 2026-03-31 set this way; the
[verification report appendix](../verification/goes_verification_report.md#appendix--goes-data-in-clickhouse)
documents the schema, the load mechanics (stream over HTTP with `curl -X POST -T -`,
gzip on the wire, `input_format_with_names_use_header=0`), and the storage footprint
(3.68 GiB as `Float32 + ZSTD`).

The loader reads these columns (sanitized names from that load): `scen UInt16`,
`time UInt16`, the 33 spot tenors `ust_<n>{m|y}_spot` (`ust_1m_spot … ust_30y_spot`),
and the 14 asset-class `<class>_price` / `<class>_income` pairs. The 33 coupon
columns are not read. Extra columns are ignored (`SELECT ?fields` selects only what
the loader needs by name).

> **Audit note (ADR-003).** A procured GOES set is a **time-zero**, market-anchored
> artifact — the audit-grade source for the *actual* valuation date. RIPS's CIR/AIRG
> generators remain the source for projected/future inner loops. See
> [ADR-003](../design/adrs/003_nested_stochastic_scenario_persistence.md).

## 2. Reference the set from a reserve recipe

Nothing special: a reserve recipe references a named scenario set by its
`scenario_set` / `baseline_set` exactly as it would for an AIRG or CIR set. The name
you give the source (below) must match what the recipe references.

## 3. Declare the ClickHouse source in the run config

Add a `clickhouse` source under `inner_loop.inner_loop_scenarios.sets`. The run
config is JSON:

```json
{
  "inner_loop": {
    "frequency": "annual",
    "bases": ["statutory"],
    "inner_loop_scenarios": {
      "sets": [
        {
          "name": "goes_sr",
          "source": {
            "kind": "clickhouse",
            "table": "goes_basic_data_set_20260331",
            "credit_spread": 0.0
          }
        }
      ]
    }
  }
}
```

`table` is resolved inside `CLICKHOUSE_DATABASE` (default `projections`); the
connection comes from the environment (`CLICKHOUSE_URL` / `CLICKHOUSE_DATABASE` /
`CLICKHOUSE_USERNAME` / `CLICKHOUSE_PASSWORD`, loaded from `.env`).

### Optional fields

| field | default | purpose |
|---|---|---|
| `filter_column` + `filter_value` | none | restrict to one valuation-date / dataset id (`WHERE {filter_column} = {filter_value}`, value bound) |
| `max_scenarios` | all | cap the read (`scen <= max_scenarios`) — handy for smoke runs |
| `credit_spread` | `0.0` | flat spread stamped on every generated month |
| `asset_classes` | default map (below) | GOES-column → `AssetClass` mapping |

## 4. Asset-class mapping

Each GOES month carries 14 asset classes; RIPS's `AssetClass` enum is coarser (7),
so the loader maps GOES columns to RIPS classes with **total return =
`price + income`**. With `asset_classes` omitted, the default mapping is used:

| GOES class | RIPS `AssetClass` |
|---|---|
| `large_cap` | `Equity` |
| `international_diversified_equity` | `InternationalEquity` |
| `money_market` | `MoneyMarket` |
| `long_inv_corp_bonds` | `FixedIncome` |
| `high_yield_corp_bonds` | `Alternatives` |

The finer GOES sleeves (Small/Mid Cap, Aggressive US/Foreign, the other bond
tranches) have no distinct RIPS class and are omitted by default. To override —
e.g. drive `Equity` from Small Cap, or take a price-only return — supply your own
list:

```json
"asset_classes": [
  { "price_column": "small_cap_price", "income_column": "small_cap_income", "asset_class": "Equity" },
  { "price_column": "money_market_price", "asset_class": "MoneyMarket" }
]
```

`income_column` is optional (omit it for a price-only total return). `asset_class`
is any RIPS `AssetClass`: `Equity`, `FixedIncome`, `Balanced`, `InternationalEquity`,
`RealEstate`, `MoneyMarket`, `Alternatives`.

## 5. What the loader produces (and doesn't)

Each procured row maps **verbatim** (no fitting, interpolation, or regeneration) to a
`GeneratedMonth`:

- `yield_curve` — the 33 spot tenors as `(tenor_months, rate)` pairs.
- `risk_free_rate` — the 1-month spot.
- `asset_class_returns` — `price + income` per the mapping.
- `factor_values` — `[0, 0, 0]` (GOES supplies realized yields, not CIR factor
  states; mirrors the AIRG reader). Recipes that re-calibrate against a CIR state
  should not be paired with a procured-GOES set.
- `credit_spread` — the configured flat value.

Scenarios are grouped by `scen` (ascending, 0-based `scenario_index`), months by
`time`. The result registers via `register_generated_set` and is consumed by the
inner-loop reserve dispatch with **no** change to the registry, dispatch, or
discounting.

## 6. Failure behaviour

If a recipe references a `clickhouse`-sourced set and the read fails — connection,
missing table, empty result, or an unknown asset column in a custom mapping — the run
fails **pre-projection** with a `validation_error` (exit 1) naming the set and cause.
A run that references no `clickhouse` source never connects to ClickHouse for
scenario loading; the default path is byte-identical (NFR-001).

## 7. Verifying against a live table

The gated integration test exercises the full path against a real procured table:

```bash
cargo test -p rips --bin rips-engine -- --ignored loads_real_goes_basic_data_set
```

It is `#[ignore]`d (no DB dependency in CI); it asserts 50 scenarios × 1201 months,
`scen 1 / month 0 / 10y = 0.043083`, the 33-tenor curve, the default 5-class mapping,
and registry resolution.
