# GOES Implied Credit Spread — Fixed-vs-Scenario Consistency Analysis

**Status:** Complete (analysis)
**Date:** 2026-06-03
**Spec:** [spec/derived-assumptions/](../../spec/derived-assumptions/)
**Data:** `projections.goes_basic_data_set_20260331` (ClickHouse, 10,000 × 1,201)
**Related:** [goes-scenario-source](../../spec/goes-scenario-source/design.md),
[GOES Verification Report](goes_verification_report.md),
[ADR-003](../design/adrs/003_nested_stochastic_scenario_persistence.md)

## Purpose

A fixed or graded credit-spread assumption (`ScenarioSourceKind::Clickhouse.
credit_spread`, or `insurance-core::alm::GradedCreditSpreads`) is **unconditional**
— it does not know which scenario it is in. The procured GOES set, by contrast,
carries per-scenario corporate **and** government asset-class returns, so each
scenario already implies its own credit spread. This note quantifies the gap
between a representative fixed/graded assumption and the spread the scenarios
themselves imply, and shows where that gap matters: the **adverse tail that CTE
reserving averages**.

This is the documented evidence behind the consistency caveat in
[spec/derived-assumptions](../../spec/derived-assumptions/design.md) §8 — i.e. *why*
the named-composite (decoupled) track is flagged, and *why* the GOES-derived modes
exist.

## Method

The GOES Basic Data Set has no OAS/spread column. The cleanest **spread-level
proxy** in the data is the annualized income differential between a corporate class
and a maturity-matched government class:

```
implied_spread(scen, t) = ( corp_income(scen, t) − govt_income(scen, t) ) × 12
```

- **Long IG:** `long_inv_corp_bonds_income − long_govt_bonds_income`.
- **High yield:** `high_yield_corp_bonds_income − int_govt_bonds_income`.

Income return is monthly book-yield carry; the differential is the carry attributable
to credit. `time = 0` is the seed month (all returns 0); returns begin at `time = 1`.

**Caveat (the proxy is conservative).** Income carry is *smoothed* — a newly-widened
market OAS takes time to roll into the income leg — so this proxy **lags** market
OAS and **understates** true dispersion. The real fixed-vs-scenario gap is wider
than shown here, not narrower. The price-return differential
(`corp_price − govt_price ≈ −spread_dur × Δspread`) carries the faster
mark-to-market signal and is the natural follow-up if a sharper measure is wanted.

## Result in one line

A fixed/graded spread tracks the scenario **median** well but sits at roughly
**half** the scenario-implied **tail** (CTE90) — and CTE-based reserving (VM-20 DR
at CTE70, capital at CTE90+) averages exactly that tail. The assumption is therefore
most wrong precisely where the reserve is set.

## Long investment-grade — the fan

Implied long-IG spread (bps) across 10,000 scenarios, by projection month. At
`t = 1` it is a single deterministic point (initial conditions identical across
scenarios); it fans open as scenarios diverge.

```
  bps:  100                                                    400
        |.........|.........|.........|.........|.........|.........
  t=   1     F (116, deterministic — every scenario identical)
  t=   6      F  [--o----]       *          F=119  med=150  p95=178  p99=218
  t=  12       F  [----o----------]      *  F=123  med=165  p95=223  p99=260
  t=  24        F [------o----------------]          *   F=130 med=176 p95=262 p99=317
  t=  60        [---F----o--------------------]            *  F=150 med=175 p95=285 p99=372
  t= 120     [------F-o---------------------]          *      F=150 med=162 p95=272 p99=347
  t= 240    [-------F---------------------]            *      F=150 med=153 p95=265 p99=348
  t= 360   [--------F--------------------]           *        F=150 med=151 p95=260 p99=337
  t=1200   [--------F--------------------]           *        F=150 med=150 p95=259 p99=340

  legend:  [ p05   o median   ] p95   * p99   F = fixed/graded assumption (116→150 / 60mo)
  (axis clipped at 400bps; single-scenario max runs ~580–680bps, off-scale)
```

### Long-IG percentiles (bps)

| month | p05 | p25 | p50 | p75 | p95 | p99 | min | max |
|------:|----:|----:|----:|----:|----:|----:|----:|----:|
| 1 | 116 | 116 | 116 | 116 | 116 | 116 | 116 | 116 |
| 6 | 136 | 143 | 150 | 158 | 178 | 218 | 126 | 299 |
| 12 | 143 | 154 | 165 | 182 | 223 | 260 | 128 | 365 |
| 24 | 141 | 157 | 176 | 203 | 262 | 317 | 120 | 440 |
| 60 | 129 | 151 | 175 | 209 | 285 | 372 | 103 | 579 |
| 120 | 117 | 138 | 162 | 197 | 272 | 347 | 84 | 678 |
| 240 | 108 | 130 | 153 | 188 | 265 | 348 | 80 | 605 |
| 360 | 105 | 127 | 151 | 186 | 260 | 337 | 70 | 615 |
| 600 | 105 | 126 | 149 | 185 | 263 | 342 | 69 | 595 |
| 1200 | 104 | 126 | 150 | 185 | 259 | 340 | 77 | 620 |

### Long-IG tail vs a fixed ult = 150 bps

`CTE90` = mean of the worst (highest) 10% of scenarios; `CTE70` = mean of the worst
30%; `P(impl > ult+100)` = fraction of scenarios whose implied spread exceeds the
fixed path by more than 100 bps.

| month | median | CTE70 | CTE90 | max | P(impl>250) | P(impl>350) |
|------:|-------:|------:|------:|----:|------------:|------------:|
| 60 | 175 | 248 | **300** | 579 | 10.5% | 1.4% |
| 120 | 162 | 236 | **289** | 678 | 8.1% | 1.0% |
| 240 | 153 | 227 | **281** | 605 | 7.0% | 1.0% |
| 360 | 151 | 225 | **277** | 615 | 6.6% | 0.8% |
| 600 | 149 | 225 | **277** | 595 | 6.5% | 0.8% |
| 1200 | 150 | 223 | **276** | 620 | 6.2% | 0.8% |

The fixed 150 hugs the median; the tail it is meant to protect against runs ~280
bps (CTE90) and as wide as ~620–680 bps in a single path — the assumption is ~½ the
reserve-relevant spread.

## High yield — far wider

Implied HY spread (bps), matched to `int_govt`. Representative fixed ≈ 400 bps.

| month | p05 | p50 | p95 | p99 | CTE70 | CTE90 | max | P(>500) | P(>700) |
|------:|----:|----:|----:|----:|------:|------:|----:|--------:|--------:|
| 1 | 395 | 395 | 395 | 395 | — | — | 395 | — | — |
| 60 | 338 | 475 | 870 | 1133 | 737 | **922** | 1968 | 43.4% | 14.3% |
| 120 | 296 | 438 | 829 | 1073 | 702 | **884** | 2166 | 35.9% | 11.6% |
| 240 | 263 | 403 | 816 | 1080 | 678 | **867** | 2076 | 29.8% | 10.1% |
| 360 | 255 | 397 | 811 | 1070 | 669 | **849** | 1774 | 29.1% | 9.6% |
| 1200 | 250 | 393 | 800 | 1030 | 666 | **849** | 1732 | 28.2% | 9.3% |

CTE90 ≈ 850–920 bps against a fixed ~400 — the same ~2× tail understatement,
and 28–43% of scenarios exceed 500 bps with ~10% above 700.

## Interpretation

- **Direction of the bias depends on the spread's use.** If the spread feeds an
  **asset earned rate**, a frozen-low tail spread is *optimistic* (you assume you
  keep earning a calm-market spread in a path the generator built by widening
  spreads) → understated reserve. If it feeds a **discount rate**, the sign flips.
  Either way it is an internal inconsistency, not a conservatism.
- **It is a feature only for genuinely decoupled assumptions** — a cost-of-capital
  hurdle the company holds as judgment and does *not* want jittering with scenario
  noise. That is the named-composite track, and its use is an explicit, logged
  opt-out of consistency.
- **For anything that flows through the CTE, the fix is structural:** express the
  assumption as a function of the scenario's own GOES outputs (the `scenario_blend`
  / `modulated_path` modes in `spec/derived-assumptions`), and the gap closes by
  construction.

## Appendix — reproduction

ClickHouse: configured `projections` database (query with the
`CLICKHOUSE_USER` / `CLICKHOUSE_PASSWORD` env vars). Read-only.

Percentile fan (long IG):

```sql
SELECT time,
  quantile(0.05)(s), quantile(0.25)(s), quantile(0.5)(s),
  quantile(0.75)(s), quantile(0.95)(s), quantile(0.99)(s), min(s), max(s)
FROM (
  SELECT time, 120000.0*(long_inv_corp_bonds_income - long_govt_bonds_income) AS s
  FROM projections.goes_basic_data_set_20260331
  WHERE time IN (1,6,12,24,60,120,240,360,600,1200)
) GROUP BY time ORDER BY time;
```

Tail (CTE) and exceedance:

```sql
WITH 150.0 AS fixed
SELECT time,
  100*avg(s > fixed+100)            AS p_gt100,
  avgIf(s, s >= q90)                AS cte90,
  avgIf(s, s >= q70)                AS cte70,
  max(s)                            AS maxbps
FROM (
  SELECT time, s,
    quantile(0.90)(s) OVER (PARTITION BY time) AS q90,
    quantile(0.70)(s) OVER (PARTITION BY time) AS q70
  FROM (SELECT time, 120000.0*(long_inv_corp_bonds_income - long_govt_bonds_income) AS s
        FROM projections.goes_basic_data_set_20260331
        WHERE time IN (60,120,240,360,600,1200))
) GROUP BY time ORDER BY time;
```

(HY: substitute `high_yield_corp_bonds_income − int_govt_bonds_income`. The
`120000.0` factor is `× 12` annualization `× 10000` bps.)
