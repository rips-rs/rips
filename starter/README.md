# RIPS Clean-Room Synthetic Starter Kit

Minimal, self-contained sample run root (`starter/data/` + sibling `starter/config/product_mappings.toml`) licensed under `MIT OR Apache-2.0`. Zero third-party actuarial tables or proprietary inputs are included.

## Contents

- `config/product_mappings.toml` — Minimal valid product mappings (`TERM_20`, `UL_BASIC`), `[alm.accounts]`, total `[[items]]` inventory, and `[[presentation]]` rules.
- `data/valuation-methods/library.toml` — Three core valuation methods (`stat_pv_paid_up_guaranteed_floored`, `best_estimate_pv_continue_current`, `gpv_guaranteed_continue_premiums_floored`).
- `data/assumptions/use-cases/` — Three synthetic assumption bundles (`starter_fixed_statutory`, `starter_ul_best_estimate`, `starter_ul_guaranteed_gpv`).
- `data/products/ul_starter.toml` — Minimal Universal Life product definition.
- `data/inforce/` — 4 synthetic policies (`starter_policies.csv`, ages 35–36) and 3 synthetic bonds (`starter_holdings.csv`).
- `data/sample_runs/starter_smoke.json` — 12-month `bond_portfolio` ALM smoke run.
- `data/tables/` — Generated deterministically by `scripts/generate_starter_kit.py`:
  - `mortality/synth_mort/table.csv`: `q(x) = 1.0` for `x >= 120`, else `min(0.0005 + 0.00003 * x^2 / 10, 1.0)`
  - `coi/table.csv`: `min(0.60 + 0.002 * x^2 / 10, 500.0)` (annual COI per \$1,000 NAAR)
  - `lapse/lapse_starter.csv`: `(11 - year) * 10` for years 1–10, `20` for year 11
  - `expense/unit_load.csv`: flat `1.200000` (years 1–5)
  - `corridor/corridor_factors.csv`: illustrative monotone schedule `2.50` through age 40, linear decline `-0.04/yr` floored at `1.05`

## Quickstart

```bash
# Run the 12-month dry-run smoke projection (writes local manifest + monthly JSON)
RIPS_DATA_DIR=starter/data cargo run --bin rips-engine -- \
  run --config starter/data/sample_runs/starter_smoke.json \
  --output-dir output --dry-run --write-monthly-json

# Or pass --data-dir explicitly
cargo run --bin rips-engine -- inspect --data-dir starter/data --output-dir output
```

## Regenerating / Checking Tables

```bash
python3 -B scripts/generate_starter_kit.py --check
python3 -B scripts/generate_starter_kit.py --write
```
