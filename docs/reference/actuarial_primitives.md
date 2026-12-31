# Core Actuarial Primitives

This document is the consolidated model reference for the pure calculation
primitives in `actuarial-math`: mortality tables and adjustments, generational
mortality improvement, underwriting and substandard tapering, multi-decrement
and monthly conventions, interest/annuity utilities, assumption attribution,
and reinsurance treaty math.

For the mortality tail rule past the end of a table, see
[`mortality_tail.md`](mortality_tail.md). For reserve methodologies and ESG
models built atop these primitives, see
[`reserve_and_valuation.md`](reserve_and_valuation.md) and
[`esg_and_curves.md`](esg_and_curves.md).

---

## 1. Mortality Tables and Two-Tier Storage (`actuarial-math/src/mortality/`)

- **Storage tiers (`base_table.rs`):**
  1. *Construction tier:* HashMap-based parsing and transformation
     (`RateTableRegistry` for normalized CSV tables under `data/tables/`).
     standalone CSVs and categorical `set.toml` rate-manual directories).
  2. *Production tier (`PrecomputedMortalityTable`):* Dense contiguous
     `Vec<f64>` grid indexed by
     `(issue_age - min_age) * max_policy_year + (policy_year - 1)` for
     cache-friendly, Rayon-safe read-only sharing across policies and blocks
     (`Arc<PrecomputedMortalityTable>` via `CachedAssumptionProvider`).
- **Tail policy (`mortality_tail.md`):** Stated rates are honoured through
  attained age 120, then grade linearly to 1.0 over five years (certainty by
  age 125). Products do not override the limiting mortality age.
- **Lineage (`common/lineage.rs`):** `TableLineage` / `TableLineageBuilder`
  records the base table, every adjustment layer, and the adjustment order,
  producing a tamper-evident SHA-256 `fingerprint()` for regulatory audit
  trails.

---

## 2. Two-Tier Mortality Adjustments and Ordering (`adjustments.rs`, `adjustment_order.rs`)

Mortality adjustments split into two tiers:

1. **Company adjustments (pre-computed into `PrecomputedMortalityTable`):**
   Experience studies, credibility adjustments, VM-20 §9 margins, and
   Regulation XXX X-factors. Supported adjustment types:
   - `OverallFactor` — constant scalar multiplier across all cells.
   - `AdditiveConstant` — constant additive flat extra across all cells.
   - `AgeGroupFactors` — non-overlapping attained-age band multipliers.
   - `PolicyYearOffsets` — duration-varying additive extras (unlisted years = `0.0`).
   - `PolicyYearFactors` — duration-varying multipliers (unlisted years revert
     to `1.0`, not hold-last; used by Regulation XXX X-factors).
   - `TrendProjection` — cohort-agnostic policy-year trend sensitivity knob
     (distinct from generational mortality improvement below).
2. **Policy adjustments (applied on the fly at lookup, `underwriting.rs`):**
   - `UnderwritingAdjustments`: `substandard_multiple` (table rating, e.g.,
     `1.50` = Table B / 150%) and duration-limited `FlatExtra` entries
     (`amount_per_thousand` over `duration_years`, adding `amount / 1000` per
     applicable policy year).
   - **`SubstandardTapering`:** Geometric decay of the extra mortality above
     `pivot_age` by `decay_ratio` per attained-age year so substandard rates
     converge toward standard before terminal age:
     $m_{\text{eff}}(x) = 1 + (m - 1) \cdot d^{\max(0, x - x_{\text{pivot}})}$.

### `AdjustmentOrder`

Controls how multiplicative and additive layers combine (`adjustment_order.rs`):
- `MultiplicativeFirst` *(default)*: `(base * mult) + add`
- `AdditiveFirst`: `(base + add) * mult`
- `Sequential`: applied in exact declaration order without grouping.

---

## 3. Generational Mortality Improvement (`improvement.rs`, `spec/generational-mortality-improvement/`)

`ImprovementScale` represents annual mortality improvement rates $s(x, y)$ by
attained age $x$ and calendar year $y$ from a table base year $B$:
- **1D age scales** (`one_dimensional`, e.g., Scale G2, AA, BB) and **2D
  age-by-year grids** (`two_dimensional`, e.g., MP-2014).
- Pre-computes cumulative factors:
  $$F(x, y) = \prod_{j=B}^{y-1} \bigl(1 - s(x, j)\bigr)$$
  with $F = 1$ for $y \le B$, held at boundary ages/years past published limits
  (`HORIZON = 150` years).
- **Applied at lookup, never baked into the precomputed grid:** Each policy
  carries its `issue_year`, so `get_effective_mortality_rate` multiplies by
  $F(\text{attained age}, \text{issue year} + \text{policy year} - 1)$ before
  underwriting adjustments. This allows cohorts issued in different calendar
  years to share one `PrecomputedMortalityTable` while receiving distinct
  calendar-year improvement factors.
- Configured via `[mortality] improvement = { scale = "...", base_year = N }`
  (see [`assumption_toml_reference.md`](../products/assumption_toml_reference.md#mortality)).

---

## 4. Multi-Decrement and Shared Monthly Conventions (`decrement/`, `policy_month/conventions.rs`)

*(Note: the unwired `joint.rs` Frazierization and `soa_parser.rs` prototypes were
retired to Planned Future Functionality — see
[`deferred_decisions.md`](../planning/deferred_decisions.md), recoverable from
commit `e7985d4e`.)*

### Monthly Conversion & Decrement Kernel (`policy_month/conventions.rs`)

Every product family — fixed life, ISWL, par WL, VA, FA, and UL — imports the
same arithmetic kernel ([ADR-005](../design/adrs/005_policy_month_driver.md)):

- **Annual-to-monthly rate (constant force within the year):**
  $$q^{(m)} = 1 - (1 - q)^{1/12}$$
  (`monthly_rate` and bit-keyed `monthly_rate_memo` via `RateMemo`; twelve
  monthly steps compound to $1 - q$ exactly).
- **Single decrement step (`decrement(inforce, rate)`):** Returns
  `(count, survivors) = (inforce * rate, inforce * (1 - rate))`.
- **In-force floor:** `INFORCE_FLOOR = 1e-12` — policies below this
  survivorship fraction exit the books (`spec/inforce-threshold/`).
- **Modal due dates (`is_modal_due_month`):** Evaluates payment-mode timing
  (`1`, `2`, `4`, or `12` payments/year).

### Lapse Tables (`decrement/lapse.rs`)

`LapseTable` supports simple duration-based tables and multi-dimensional
(`Gender`, `Risk_Class`, `Issue_Age`, `Policy_Year`) categorical tables.
Adjustment layers attached to a lapse table are pre-baked before projection via
`prebake_lapse_adjustments()`.

---

## 6. Interest, Annuity, and Day-Count Primitives (`interest/`)

- **`interest/core.rs` & `interest/annuity.rs`:** Present value, accumulation
  and discount factors ($v^t$, $(1+i)^t$), level/certain/life annuities
  ($\ddot{a}_n$, $a_n$, $\ddot{a}_x$).
- **`interest/day_count.rs` (`DayCountConvention`):** Year-fraction
  calculations (`year_fraction(start, end)`) across standard financial
  day-count bases.
- **`interest/curve.rs`, `smith_wilson.rs`, `nelson_siegel.rs`:** Covered in
  [`esg_and_curves.md`](esg_and_curves.md).

---

## 7. Assumption Attribution (`attribution/`)

Waterfall decomposition quantifying the marginal NPV / cash-flow impact of each
mortality and lapse adjustment layer (`run_attribution`, `AttributionInput`,
`AttributionConfig`):

- **`DecompositionStrategy::Cumulative`** *(default)*: `base`, `base + adj1`,
  `base + adj1 + adj2`, ...
- **`DecompositionStrategy::Marginal`:** each adjustment evaluated solo against
  `base`.
- Runs two independent waterfalls (mortality varied with lapse held at final;
  lapse varied with mortality held at final); the terminal step of both
  waterfalls must match as a built-in consistency check.

Full details: [05_attribution_decomposition.md](../implementation/05_attribution_decomposition.md).

---

## 8. Reinsurance Treaty Math (`reinsurance/`)

Pure-math reinsurance treaty evaluation over gross `PeriodCashFlows`, returning
ceded cash flows tagged with `CashFlowDirection` for double-entry posting:

- **`CoinsuranceTreaty` (`apply_coinsurance`):** Cedes a fixed
  `ceded_percentage` of premiums, claims, surrenders, and reserves during the
  treaty's active window (`effective_date..=expiry_date`), plus an optional
  ceding commission (`commission_rate * ceded_premium`).
- **`YrtTreaty` (`apply_yrt`):** Retains a fixed dollar `retention` of NAAR
  and cedes the excess mortality risk. Computes ceded YRT premiums from the
  attained-age `yrt_rates` table (scaled for monthly periods) and cedes the
  proportional share of death claims during the active window.
- **Configuration (`reinsurance/config.rs`):** TOML treaty definitions with
  `TreatyAssignment` (`find_treaty_for(product_code)`).

> **Engine wiring status:** The treaty math, TOML loader, and
> `ProjectionEngine::with_reinsurance` hook are complete and unit-tested, but
> wiring `RunConfig.reinsurance_config` into the `rips-engine` ALM binaries is
> **deliberately deferred** ([`spec/reinsurance-engine-wiring/`](../../spec/reinsurance-engine-wiring/scope.md)).
> Passing `reinsurance_config` in a run config fails loudly at startup via
> `RunConfig::reject_unsupported`.
