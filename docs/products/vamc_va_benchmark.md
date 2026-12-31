# Variable Annuity 19-Archetype Benchmark (VAMC Comparison Suite)

This document describes RIPS's clean-room MIT 19-archetype Variable Annuity (VA)
benchmark catalog and synthetic CI fixtures (`scripts/generate_clean_va_fixtures.py`).
The 19 rider combinations (`GMDB`, `GMWB`, `GMAB`, `GMMB`, `GMIB` and combined
`DB*` riders) are configured to match the published product archetypes of
Gan & Valdez (2017) / VAMC strictly as an **external comparison point** — zero
third-party VAMC source code, synthetic portfolio rows, or scenario files are
redistributed in this MIT-licensed repository.

Companion specification: [`docs/specs/va_rider_extensions.md`](../specs/va_rider_extensions.md)
and [`spec/va-rider-extensions/`](../../spec/va-rider-extensions/).

---

## 1. Product Catalog (All 19 `VAMC_*` Products)

All 19 products share the VAMC base chassis (`me_rate = 0.0200`, `admin_rate = 0.0`,
`rebalancing = "never"`, four pure separate-account classes `Equity`,
`InternationalEquity`, `FixedIncome`, `MoneyMarket`, annual AV-based rider fees,
1996 IAM annuitant mortality, and zero lapse in `vamc_va_best_estimate_2014`).

| Product Code | Contracts | Riders Attached | Benefit-Base Growth | Annual Rider Fee (AV) | Settlement / Notes |
|---|---:|---|---|---:|---|
| `VAMC_DBRP` | 2,000 | GMDB | Return of Premium | 0.25% | Death floor $\max(\text{AV}, B)$ |
| `VAMC_DBRU` | 2,000 | GMDB | 5% Annual Roll-Up | 0.35% | Actuarially faithful DB (see §4) |
| `VAMC_DBSU` | 2,000 | GMDB | Annual Step-Up | 0.35% | Actuarially faithful DB (see §4) |
| `VAMC_WBRP` | 2,000 | GMWB (`finite_balance`) | Return of Premium | 0.65% | 5% annual draw + maturity lump sum |
| `VAMC_WBRU` | 2,000 | GMWB (`finite_balance`) | 5% Annual Roll-Up | 0.75% | Separate `gwb` vs `gmwb_balance` |
| `VAMC_WBSU` | 2,000 | GMWB (`finite_balance`) | Annual Step-Up | 0.75% | Separate `gwb` vs `gmwb_balance` |
| `VAMC_DBWB` | 2,000 | GMDB + GMWB | Annual Step-Up | 0.90% | 0.25% GMDB + 0.65% GMWB |
| `VAMC_ABRP` | 2,000 | GMAB | Return of Premium | 0.50% | ITM top-up; OTM auto-renew |
| `VAMC_ABRU` | 2,000 | GMAB | 5% Annual Roll-Up | 0.60% | ITM top-up; OTM auto-renew |
| `VAMC_ABSU` | 2,000 | GMAB | Annual Step-Up | 0.60% | ITM top-up; OTM auto-renew |
| `VAMC_DBAB` | 2,000 | GMDB + GMAB | Annual Step-Up | 0.75% | 0.25% GMDB + 0.50% GMAB |
| `VAMC_MBRP` | 2,000 | GMMB | Return of Premium | 0.50% | Maturity floor + AV release + exit |
| `VAMC_MBRU` | 2,000 | GMMB | 5% Annual Roll-Up | 0.60% | Maturity floor + AV release + exit |
| `VAMC_MBSU` | 2,000 | GMMB | Annual Step-Up | 0.60% | Maturity floor + AV release + exit |
| `VAMC_DBMB` | 2,000 | GMDB + GMMB | Annual Step-Up | 0.75% | 0.25% GMDB + 0.50% GMMB |
| `VAMC_IBRP` | 2,000 | GMIB | Return of Premium | 0.60% | `lump_sum_pv` (5% guar. rate) |
| `VAMC_IBRU` | 2,000 | GMIB | 5% Annual Roll-Up | 0.70% | `lump_sum_pv` (5% guar. rate) |
| `VAMC_IBSU` | 2,000 | GMIB | Annual Step-Up | 0.70% | `lump_sum_pv` (see §4) |
| `VAMC_DBIB` | 2,000 | GMDB + GMIB | Annual Step-Up | 0.85% | 0.25% GMDB + 0.60% GMIB |

> [!TIP]
> Any GMIB product can be switched from `settlement = "lump_sum_pv"` (VAMC PV
> valuation) to `settlement = "life_annuity_stream"` (for-life periodic annual
> income stream after ITM maturity) via one TOML key under `[params.gmib]`.

---

## 2. Running the Benchmark

### Offline All-19 CI Sample (190 contracts, no database required)

```bash
cargo run --bin rips-engine -- run \
  --config data/sample_runs/vamc_va_all19_sample_run.json \
  --data-dir data \
  --output-dir /tmp/vamc-all19-sample \
  --dry-run
```

Uses clean-room MIT synthetic fixtures (`scripts/generate_clean_va_fixtures.py`):
`data/inforce/va_benchmark_all19_policies.csv` (10 synthetic contracts
per product archetype, including near-term maturities) and
`data/inforce/va_benchmark_all19_buckets.csv`.

### Full 38,000-Contract Live PostgreSQL Run (`load_id = 2`)

```bash
set -a && source .env && set +a
cargo run --release --bin rips-engine -- run \
  --config data/sample_runs/vamc_va_all19_db_run.json \
  --data-dir data \
  --output-dir /tmp/vamc-all19-db \
  --dry-run
```

### Real-World AIRG Stochastic Scenarios

Clean-room synthetic real-world return paths live in `data/scenarios/va-rw-sample/`
and can be run with `rips-engine run-scenarios`.

---

## 3. Parity Verification

Automated unit & parity coverage lives in
[`actuarial-math/tests/vamc_rider_parity.rs`](../../actuarial-math/tests/vamc_rider_parity.rs):

```bash
cargo test -p actuarial-math --test vamc_rider_parity
```

It validates:
1. All 19 `VAMC_*` sections in `config/product_mappings.toml` parse, validate,
   and sum to VAMC's exact rider fee rates.
2. GMDB (`DBRP/RU/SU`), GMWB (`WBRP/RU/SU`, `DBWB`), GMAB (`ABRP/RU/SU`, `DBAB`),
   GMMB (`MBRP/RU/SU`, `DBMB`), and GMIB (`IBRP/RU/SU`, `DBIB`) mechanics match
   VAMC's Java `Pricer*` equations.

External analytical and published benchmark parity lives in
[`actuarial-math/tests/va_external_benchmarks.rs`](../../actuarial-math/tests/va_external_benchmarks.rs):

```bash
cargo test -p actuarial-math --test va_external_benchmarks
```

It validates absolute dollar fair values independently of RIPS's own equations:
1. **Clean-room commercial-safe analytical benchmarks**: Hardy (2003),
   *Investment Guarantees* closed-form Black–Scholes GMMB, non-renewing GMAB +
   exact fee martingale, GMDB (ROP & 5% roll-up), fair rider fee equilibrium
   $c^*$, and GMIB `LumpSumPv` annuity-factor puts, plus Milevsky & Salisbury
   (2006) deterministic/stochastic GMWB & GLWB bounds.
2. **Clean-room 19-archetype VA dominance + optional external VAMC harness**: 19-product
   risk-neutral no-arbitrage dominance on MIT clean-room scenarios, plus an
   optional `#[ignore]` external reference harness (`VAMC_REFERENCE_FMV_CSV`)
   for comparing against an externally obtained Gan & Valdez (2017) / CRAN
   `vamc` FMV table without redistributing CC BY-NC-ND 4.0 / GPL-2 tables in
   this repository.

---

## 4. Documented Divergences from VAMC 2018 Java Source

1. **`PricerDBRU.java` / `PricerDBSU.java` `DA = 0.0` overwrite**: Both 2018
   Java files compute `DA = Math.max(0, p.gbAmt - dAV)` and immediately zero it
   out (`DA = 0.0`) on the following line. RIPS implements the actuarially
   faithful $\text{DB} = \max(\text{AV}, \text{gmdb base})$.
2. **`PricerIBSU.java` missing `* dT` on fund expense**: `PricerIBSU.java`
   applies `(1 - p.vFundFee[k])` monthly instead of `(1 - p.vFundFee[k] * dT)`.
   RIPS applies the consistent monthly fund expense across all 19 products.
3. **Blended fund decomposition**: VAMC funds `Fund6..Fund10` are decomposed
   through `FundMap.csv` into RIPS's four pure `AssetClass` buckets with exact
   cent reconciliation (`max_av_bucket_diff = 0.00` across all 38,000 rows).
