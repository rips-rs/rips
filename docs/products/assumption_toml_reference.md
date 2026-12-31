# Assumption Bundle TOML Reference

Assumption bundles live in `data/assumptions/use-cases/*.toml` and supply the
actuarial inputs (discounting, mortality, lapse, company expenses, inflation,
and product-specific rates) for a projection or valuation basis.

RIPS uses a **three-file audit map** for UL products:

| File | Location | Role |
|---|---|---|
| Product TOML | `data/products/*.toml` | Contractual rules, charges, and `[[valuation_bases]]` wiring (`method` + `assumption_set`) |
| Method Library | `data/valuation-methods/library.toml` | Named reserve calculation recipes (the *function*) |
| Assumption Bundle | `data/assumptions/use-cases/*.toml` | Rate and experience inputs (the *data*, keyed by `bundle_id`) |

Non-UL products (`term_life`, `whole_life`, `iswl`, `par_wl`, `variable_annuity`,
`fixed_annuity`) bind their bundles from `[[products.<CODE>.valuation_bases]]`
in `config/product_mappings.toml`.

> **Legacy multi-basis files retired.** Earlier versions stored multiple
> `[statutory]` / `[best_estimate]` blocks in one file keyed by
> `valuation_group` at the root of `data/assumptions/`. All shipping assumption
> files are now single-purpose bundles under `data/assumptions/use-cases/`,
> selected by `bundle_id` via `assumption_set` (or `RunConfig.basis_overrides` /
> `outer_loop_assumption_bundle`).

For product rules, see [`product_toml_reference.md`](product_toml_reference.md).
For run-wide policyholder behavior overlays, see
[`projection_assumptions_reference.md`](projection_assumptions_reference.md).

---

## Root Fields

Parsed into `AssumptionBundle` (`flexible-engine/src/assumption_bundle.rs`).

| Field | Type | Required | Description |
|---|---|---|---|
| `bundle_id` | string | yes | Unique identifier matching `^[a-z][A-Za-z0-9_]*$` (e.g., `ul_standard_statutory_2025Q1`). Referenced by `assumption_set` in product/mapping configs and by `RunConfig`. |
| `effective_start` | date (`YYYY-MM-DD`) | yes | Inclusive start date. Policies issued on or after this date may resolve this bundle (latest `effective_start <= issue_date` wins). |
| `effective_end` | date (`YYYY-MM-DD`) | no | Inclusive end date. Omitted = open-ended. Must be `>= effective_start`. |
| `description` | string | no | Free-form audit / portal description. |

---

## Which Sections the Engine Consumes

The canonical source of truth is `assumption_bundle::section_statuses(bundle)`
(`flexible-engine/src/assumption_bundle.rs`), which drives both operator startup
warnings and the audit portal's `CONSUMED` / `SCHEMA-ONLY` chips:

| Section | Status | Notes |
|---|---|---|
| `[discount]` | **Consumed** | Scalar for formula/commutation reserves; curves & derived modes for cash-flow prospective reserves. |
| `[mortality]` | **Consumed** | Table, adjustment chain, `adjustment_order`, generational `improvement`, and `x_factor`. |
| `[behavior.lapse.base]` | **Consumed** | Optional. Omitting it applies zero lapse decrement (standard for statutory bases). |
| `[earned_rate]` | **Consumed** | Read when the bundle drives the outer loop, or when a reserve recipe declares `requires_earned_rate`. |
| `[expenses]` | **Consumed** | Booked on every projected month (outer loop) and discounted into cash-flow reserve `pv_expenses` unless the basis sets `company_expense = "exclude"`. Formula reserves (NPR, CRVM solve) read none. |
| `[inflation]` | **Consumed** *(when `[expenses]` has rows or categories)* | Inflates dollar-basis expense rows/columns. Schema-only if `[expenses]` is empty. |
| `[behavior.withdrawals]` | **Consumed** *(VA only)* | `utilization` is read by variable annuity elective withdrawals; unread by other products. |
| `[behavior.loans]` | **Consumed** *(WL loans only)* | `utilization` is read by whole-life products offering loans; `sizing` and `repayment` are unread. |
| `[index_returns.<index>]` | **Consumed** *(IUL current basis)* | Used by IUL index segments when no scenario equity path overrides it. Guaranteed basis credits floors. |
| `[dividend]` | **Consumed** *(par WL dividend basis)* | Spreads below earned rate for participating whole life; unread by other products. |
| `[behavior.lapse.shock]` | **Schema-only** | Validated and surfaced in the audit portal; not yet executed by the engine. |
| `[behavior.lapse.dynamic]` | **Schema-only** | Validated and surfaced in the audit portal; not yet executed by the engine. |
| `[behavior.premium_funding]` | **Schema-only** | Lapse prevention and premium strategy are controlled by [`projection_assumptions_reference.md`](projection_assumptions_reference.md), not this section. |
| `[commissions]` | **Categories bridged; rows schema-only** | `[[commissions.categories]]` are bridged onto the outer-march UL loop via `AssumptionBundle`; `[[commissions.items]]` are schema-only. |
| `[credited_rate]` | **Schema-only** | Parsed and validated for portal visibility; outer-loop crediting is configured via ALM credited-rate strategies in `RunConfig` (default `PriorMonthEarned`). |

---

## `[discount]`

Parsed into `DiscountSpec` (`flexible-engine/src/discount_spec.rs`). Required on
every bundle. Omitting `mode` defaults to `"flat"`.

| `mode` | Required Fields | Optional Fields (Defaults) | Behavior |
|---|---|---|---|
| `"flat"` *(default)* | `rate` | — | Constant annual discount rate in `[0, 1]`. Works on all formula and cash-flow reserves. |
| `"constant_curve"` | `curve` **or** `curve_file` | — | Inline `[[tenor_months, spot_rate], ...]` or two-column CSV (`tenor_months,spot_rate`). Re-anchored at every valuation step. |
| `"curves_per_step"` | `curves_file` | — | Three-column CSV (`valuation_month,tenor_months,spot_rate`), one spot curve per valuation month. |
| `"derive_from_yield"` | `rating` | `asset_class` (`"Corporate"`), `spread_bps` (`0.0`), `coupon_frequency` (`2`) | Bootstraps spot rates from each scenario's par yield curve plus per-tenor `CreditSpreadTable` lookup (`spread_bps` fallback). |
| `"smith_wilson"` | `curve_file`, `ufr`, `last_liquid_point_months`, `convergence_period_months` | `alpha` (`None` = EIOPA bisection) | Smith-Wilson extrapolation to Ultimate Forward Rate (`ufr`, may be negative) past the LLP. Resolved to a `SpotCurve` at load. |
| `"nelson_siegel"` | `curve_file` | — | Parametric Nelson-Siegel fit (deterministic Nelder-Mead) of observed `(tenor_months, spot_rate)` nodes. |
| `"nelson_siegel_svensson"` | `curve_file` | — | 6-parameter Nelson-Siegel-Svensson fit seeded from Nelson-Siegel. |
| `"scenario_blend"` | `blend` (`GoesBlend`) | — | Scenario-derived rate from a weighted blend of procured GOES asset classes. |
| `"scenario_composite"` | `curve_tenor_months`, `spread_leg` (`GoesBlend`) | — | Exact-tenor scenario risk-free leg plus a `GoesBlend` spread leg. |
| `"modulated_path"` | `current`, `ultimate`, `grading_months`, `signal` (`GoesBlend`) | — | Linearly graded judgment spread (`current -> ultimate`) modulated additively by `signal(t) - signal(0)` (`ExcessOverGovt`). |
| `"named_composite"` | `curve_tenor_months`, `rating` | `asset_class` (`"Corporate"`), `spread_bps` (`0.0`) | Decoupled judgment construct: scenario risk-free leg at `curve_tenor_months` plus named `CreditSpreadTable` spread. Emits a decoupling warning at load. |

### `GoesBlend` Sub-table

Used by `scenario_blend`, `scenario_composite` (`spread_leg`), `modulated_path`
(`signal`), and `[earned_rate]` `scenario_blend` (`flexible-engine/src/derived.rs`).

| Field | Type | Default | Description |
|---|---|---|---|
| `measure` | `"total_return"` \| `"income"` \| `"excess_over_govt"` | required | Quantity read from the 14 procured-GOES asset classes. |
| `annualize` | bool | `false` | Multiply monthly value by 12 (set `true` for income/spread levels; `false` for compounded total returns). |
| `terms` | array of `{ class, govt?, weight }` | required | Weighted GOES asset-class base names (e.g., `"short_inv_corp_bonds"`). `govt` (e.g., `"short_govt_bonds"`) is **required** iff `measure = "excess_over_govt"` and forbidden otherwise. |

```toml
[discount]
mode               = "scenario_composite"
curve_tenor_months = 120

[discount.spread_leg]
measure   = "excess_over_govt"
annualize = true
terms     = [
  { class = "med_inv_corp_bonds", govt = "med_govt_bonds", weight = 1.0 },
]
```

---

## `[earned_rate]`

Optional. Parsed into `EarnedRateSpec` (`flexible-engine/src/earned_rate_spec.rs`).
When omitted, the outer loop uses the asset portfolio's earned rate.

| `mode` | Required Fields | Optional Fields (Defaults) | Behavior |
|---|---|---|---|
| `"from_assets"` *(default if empty)* | — | — | Uses the ALM asset-portfolio earned rate (loan-excluded book yield). |
| `"flat"` | `flat` | — | Constant annual earned rate (also selected implicitly if `mode` is omitted and `flat` is set). |
| `"vector"` | `vector` | `vector_frequency` (`"Annual"` \| `"Monthly"`, default `"Annual"`) | Explicit earned-rate path (also implicit if `vector` is set without `mode`). |
| `"naer"` | `gross_yield`, `[earned_rate.new_money]`, `[earned_rate.runoff]` | `default_charge` (`0.0`), `expense_charge` (`0.0`) | VM-20 Net Asset Earned Rate rollover (`TenorMatchedRollover`). `gross_yield` is either a decimal scalar or `"from_portfolio"`. `new_money` takes `{ rating, tenor_months, spread_bps }`; `runoff` takes `{ horizon_months }` (`> 0`). |
| `"scenario_blend"` | `[earned_rate.blend]` (`GoesBlend`) | — | Scenario-derived earned rate from procured GOES columns. |

```toml
[earned_rate]
mode           = "naer"
gross_yield    = "from_portfolio"
default_charge = 0.0020
expense_charge = 0.0015

[earned_rate.new_money]
rating       = "A"
tenor_months = 120
spread_bps   = 110.0

[earned_rate.runoff]
horizon_months = 120
```

---

## `[mortality]`

Required on every bundle. May be authored **inline** or by referencing a named
component (`component = "..."`), never both.

| Field | Type | Default | Description |
|---|---|---|---|
| `component` | string | none | Reference to a file in `data/assumption-components/mortality/`. Mutually exclusive with inline `table` / `adjustments` / `adjustment_order` / `improvement`. |
| `table` | string | required *(inline)* | Logical table name resolved from `RateTableRegistry` (see [Rate Table Names](#rate-table-names)). |
| `adjustment_order` | `"multiplicative_first"` \| `"additive_first"` \| `"sequential"` | `"multiplicative_first"` | How multiplicative and additive rows in `[[mortality.adjustments]]` combine (`(base * mult) + add`, `(base + add) * mult`, or exact declaration order). Travels with named components. |
| `improvement` | `{ scale, base_year }` | none | Generational mortality improvement. `scale` names a scale set under `data/tables/improvement/<scale>/`; `base_year` is the table's base year. Applied at lookup by attained age and calendar year. |
| `adjustments` | array (`[[mortality.adjustments]]`) | `[]` | Ordered adjustments and VM-20 §9 mortality margins. |
| `x_factor` | `[mortality.x_factor]` | none | Regulation XXX X-factors for deficiency-basis bundles. |

### `[[mortality.adjustments]]`

| Field | Type | Used By | Description |
|---|---|---|---|
| `name` | string | all | Descriptive label recorded in table lineage (e.g., `"VM-20 §9 Mortality Margin"`). |
| `type` | enum | all | `"overall_factor"`, `"additive_constant"`, `"age_group_factors"`, `"policy_year_offsets"`, or `"policy_year_factors"`. |
| `value` | float | `overall_factor`, `additive_constant` | Constant multiplier or constant additive rate. |
| `ranges` | `[[min_age, max_age, factor], ...]` | `age_group_factors` | Non-overlapping attained-age bands with multipliers. |
| `offsets` | `[[policy_year, amount], ...]` | `policy_year_offsets` | Duration-graded additive extras (unlisted years = `0.0`). |
| `factors` | `[[policy_year, factor], ...]` | `policy_year_factors` | Duration-graded multipliers (unlisted years revert to `1.0`, not hold-last). |

> **VM-20 §9 margins on bundles.** Bundles do **not** have a `[vm20_margins]`
> block. Margins are authored directly as named `[[mortality.adjustments]]`,
> `[[behavior.lapse.base.adjustments]]`, `[[expenses.adjustments]]` (or
> per-category adjustments), and `[inflation] margin`, so central estimates and
> prudent margins sit together in one auditable chain.

### `[mortality.x_factor]`

First-class Regulation XXX X-factor block (`flexible-engine/src/assumption_bundle.rs`),
synthesized as a trailing `"Regulation XXX X-Factor"` adjustment row on both
mortality bridges:

| Field | Type | Description |
|---|---|---|
| `factors` | `[[policy_year, factor], ...]` | Duration-varying X-factors (standard actuarial form; unlisted years revert to `1.0`). |
| `scalar` | float | Flat X-factor across all durations (wins if both `scalar` and `factors` are set). |

Governance (Model 830 floors, credibility, ASOP documentation) is out-of-engine
workflow; resolving an X-factored bundle as a primary valuation basis logs a
warning.

---

## `[behavior]`

Optional. Forward-looking policyholder behavior assumptions.

### `[behavior.lapse]`

| Sub-section | Fields | Status | Description |
|---|---|---|---|
| `[behavior.lapse.base]` | `component` *or* (`table`, `[[behavior.lapse.base.adjustments]]`) | **Consumed** | Base lapse table + declaration-order adjustments (prebaked into the resolved `LapseTable`; e.g., VM-20 §9.D lapse margin). Omitting `[behavior.lapse.base]` applies zero lapse. Past the table's last policy year, the last year's rate holds constant, and the run logs a warning the first time it uses the held rate (#742). |
| `[behavior.lapse.shock]` | `policy_year` (u16), `multiplier` (f64 ≥ 0) | Schema-only | End-of-surrender-charge lapse spike. |
| `[behavior.lapse.dynamic]` | `type` (string), `formula` (string) | Schema-only | Dynamic ITM-sensitive lapse formula placeholder. |

### Other `[behavior]` Sub-sections

| Sub-section | Fields | Status |
|---|---|---|
| `[behavior.withdrawals]` | `utilization` (f64), `amount = { kind, value }` (`PercentOfAV` \| `FixedAnnual` \| `RMD`), `start_age` (optional u32) | **`utilization` consumed by VA**; unread by other products. |
| `[behavior.loans]` | `utilization` (f64), optional `sizing`, optional `repayment` (`InterestOnly` \| `PrincipalAndInterest` \| `Balloon`) | **`utilization` consumed by loaned WL/ISWL/par WL**; `sizing` & `repayment` unread. |
| `[behavior.premium_funding]` | `pattern` (`Single` \| `Scheduled` \| `PayToTarget` \| `MaintainNLG` \| `StopAtYear`), optional `persistency = { table }`, `lapse_prevention_top_up` (bool) | **Schema-only** — use [`projection_assumptions_reference.md`](projection_assumptions_reference.md) for active premium strategies and lapse prevention. |

---

## `[expenses]` and `[inflation]`

A bundle states company expenses **once** under `[expenses]`. Both the outer
loop (booked on each `MonthlyPeriod`) and cash-flow prospective reserves
(discounted into `pv_expenses`, unless `company_expense = "exclude"` on the
product's `[[valuation_bases]]` entry) read the same definition.

> **Retired:** The old four-scalar `[<basis>.projected_expenses]` block and
> `vm20_margins.expense` are deleted and refused at load. Maintenance and
> acquisition margins are separate material risks under VM-20 §9.B.1 / §9.E.2.

An `[expenses]` section may be authored in **one** of three mutually exclusive
ways (mixing shapes is rejected at load):

1. **Component reference:** `component = "standard_expenses"` (from `data/assumption-components/expenses/`).
2. **Category shape (`[[expenses.categories]]` — preferred for expense studies):**
   One table per accounting treatment (`acquisition`, `maintenance`, etc.), with
   duration rows down and fixed expense columns across.
3. **Row shape (`[[expenses.items]]`):** Explicit rows with `basis`, `timing`,
   `deferrable`, `inflates`, and optional `year_range`.

### Category Shape (`[[expenses.categories]]`)

Defined in `flexible-engine/src/expense_category.rs`.

| Field | Type | Description |
|---|---|---|
| `name` | string | Category name (e.g., `"acquisition"`, `"maintenance"`). |
| `deferrable` | bool | `true` routes to `acquisition_expense` (GAAP DAC eligible); `false` routes to `maintenance_expense`. |
| `columns.<col>` | `{ inflate, anchor, stated? }` | Per-column metadata. `anchor` is `"calendar"` (default) or `"issue"` (**inflating** columns anchored at `"issue"` are refused at load). `stated` (e.g., `"CY(2025)"`) is audit documentation only — never auto-trended. |
| `durations` | `[[expenses.categories.durations]]` | Ascending by `from` (must start at `from = 1`; last row holds forward). Supported columns: `per_policy`, `fy_extra`, `at_issue`, `per_thousand`, `per_death`, `per_surrender`, `per_maturity`, `pct_paid_premium`, `pct_account_value`, `pct_nar`, `pct_first_year_premium`. Percent columns cannot set `inflate = true`. |
| `adjustments` | `[[expenses.categories.adjustments]]` | Per-category multiplicative margins (`type = "overall_factor"`, `applies_to` must be `"all"`). Section-level `[[expenses.adjustments]]` is refused when categories are used (V-12). |

### Row Shape (`[[expenses.items]]`) and `[[expenses.adjustments]]`

| Field | Type | Description |
|---|---|---|
| `name` | string | Row label. |
| `amount` | float | Finite dollar amount or decimal rate. |
| `basis` | enum | Dollar bases (inflation-eligible): `Flat`, `PerPolicy`, `PerThousand`, `PerNAR`, `PerClaim`, `PerSurrender`, `PerPremium`. Percent bases (`inflates = true` refused, V-07): `PercentOfPremium`, `PercentOfFirstYearPremium`, `PercentOfTargetPremium`, `PercentOfPremiumUpToTarget`, `PercentOfPremiumOverTarget`, `PercentOfAV`, `PercentOfNAR`. |
| `timing` | enum | `AtIssue`, `Monthly`, `Annual`, `AtDeath`, `AtSurrender`, `PerPremium`. |
| `deferrable` | bool | Splits `acquisition_expense` (`true`) vs `maintenance_expense` (`false`). |
| `inflates` | bool | Whether `[inflation]` applies (dollar bases only). |
| `year_range` | `[start, end]` | Optional inclusive policy-year range (omitted = all years). |

Section-level `[[expenses.adjustments]]` (for row-authored `[expenses]` only):

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | string | required | Descriptive name (appears in VM-31 §3.4 margin report). |
| `type` | `"overall_factor"` | required | Only `"overall_factor"` is valid; rate-shaped variants are refused. |
| `value` | float | required | Multiplicative factor. |
| `applies_to` | `"all"` \| `"maintenance"` \| `"acquisition"` | `"all"` | Selects on each row's `deferrable` flag. |
| `rationale` | string | `""` | Audit memo reference carried into VM-31 reports. |

### `[inflation]`

Required on every bundle (set `mode = "Flat"`, `rate = 0.0` when unused).
Inflation runs on the calendar clock (`BeginningOfMonth.calendar_month`): block
clock on the outer march, months since valuation date on reserve reprojections.

| Field | Type | Default | Description |
|---|---|---|---|
| `mode` | `"Flat"` \| `"Vector"` \| `"Scenario"` | required | Inflation source. |
| `rate` | float | — | Required for `Flat`; refused otherwise. Annual decimal. |
| `vector` | array of float | — | Required non-empty for `Vector`; refused otherwise. Last entry holds past end. |
| `vector_frequency` | `"Annual"` \| `"Monthly"` | `"Annual"` | Frequency of `vector` entries. |
| `base_date` | date (`YYYY-MM-DD`) | `effective_start` | Reference date of dollar amounts. |
| `real_rate` | float | — | **Required for `Scenario`; refused otherwise.** Scenario CPI path is `risk_free_rate(t) - real_rate` (procured GOES carries no CPI column). |
| `scenario_index` | string | `"CPI"` | Optional scenario index label for `Scenario` mode. |
| `margin` | float | none | VM-20 §9.B.1 inflation margin (non-negative). **Additive** to the annual rate before compounding; applies to all three modes. |
| `rationale` | string | `""` | Audit memo reference for `margin`. |

---

## `[commissions]`

Optional. Authored either as **categories** (`[[commissions.categories]]`,
bridged and booked on UL outer-march loops) or **rows** (`[[commissions.items]]`,
schema-only), never both.

- **Categories (`flexible-engine/src/commission_category.rs`):** `name`,
  optional `account` (Chart of Accounts code or `"unassigned"`), `deferrable`,
  `[[commissions.categories.durations]]` (starting at `from = 1`, columns
  `pct_premium_up_to_target`, `pct_premium_over_target`, `pct_paid_premium`,
  `pct_target_premium_once`), and optional `adjustments`.
- **Rows (`[[commissions.items]]`):** `name`, `rate`, `basis` (must be a
  percent basis, V-08), `year_range = [lo, hi]`, `deferrable`.

---

## Product-Specific Sections

### `[index_returns.<index>]` (IUL)

Supplies deterministic index returns for an IUL product's strategies on the
current basis when no scenario asset-class path is active. State **exactly one**
of:
- `monthly = [r_1, r_2, ...]` — non-empty monthly return series by policy month.
- `annual = 0.07` — constant annual return.

### `[dividend]` (Participating Whole Life)

Required on the bundle a par WL product names as its `dividend` basis (see
[`par_wl.md`](par_wl.md)); ignored on all other bundles:
- `interest_spread` (f64 in `[-1, 1]`): dividend interest rate = earned rate − `interest_spread`.
- `accumulation_spread` (f64 in `[-1, 1]`): dividend deposit rate = earned rate − `accumulation_spread` (floored at product minimum).

### `[credited_rate]` (Schema-Only)

Parsed and validated for audit-portal visibility (`component`, `strategy` in
`Static | SpreadOffEarned | SpreadOffNewMoney | Portfolio | Indexed`, `spread`,
`cap`, `smoothing_lag_months`, `[credited_rate.indexed]`,
`[[credited_rate.inducements]]`). Outer-loop crediting is currently driven by
ALM `CreditedRateStrategySpec` in `RunConfig`.

---

## Reusable Assumption Components

Named, reusable section bodies live under `data/assumption-components/`:

```text
data/assumption-components/
├── mortality/   # e.g., standard_mortality_2024, conservative_mortality_2024
├── lapse/       # e.g., ul_lapse_2024, ul_lapse_base
└── expenses/    # e.g., standard_expenses
```

A component file is a normal bundle section plus `name = "..."`. A bundle
references it instead of authoring the section inline:

```toml
[mortality]
component = "standard_mortality_2024"
```

- Components are resolved at bundle load and **consumed**: downstream code sees
  the exact same resolved struct as an inline bundle.
- `adjustment_order` and `improvement` travel with mortality components.
- Combining `component = "..."` with inline fields in the same section, naming
  an unknown component, or resolving without a component registry are all hard
  load errors.
- *(Retired 2026-09-12: `data/assumption-recipes/` was removed; reusable
  definitions live solely in `data/assumption-components/`.)*

---

## Rate Table Names and CSV Formats

> **Past the end of a mortality table:** stated rates are honoured through
> attained age 120 and then grade linearly to 1.0 over five years (nobody
> survives 125). See [the mortality tail](../reference/mortality_tail.md).

Table names in `[mortality] table` and `[behavior.lapse.base] table` are
**logical names** resolved by `RateTableRegistry` scanning `data/tables/`
recursively:
- Standalone CSVs are keyed by file stem (e.g., `lapse_base.csv` → `"lapse_base"`).
- Directories with a `set.toml` manifest load as a categorical `RateTableSet`
  keyed by the manifest's `name` (e.g., `data/tables/mortality/2024_cso/` → `"2024_cso"`).

### Mortality CSV Format

```csv
Issue_Age,Duration,Rate
18,1,0.0006726320
18,2,0.0006892872
```

`Rate` is the annual probability of death ($q_x$).

### Lapse CSV Format

```csv
Issue_Age,Policy_Year,Rate
18,1,149.5
18,2,126.5
```

`Rate` is per 1,000 persisting per year (divided by 1,000 internally to obtain
annual probability, then converted to monthly via `policy_month::conventions`).

---

## Complete Bundle Example

```toml
# data/assumptions/use-cases/ul_standard_vm20_example.toml

bundle_id       = "ul_standard_vm20_2025Q1"
effective_start = "2025-01-01"
description     = "VM-20 prudent-estimate statutory bundle for UL Standard."

[discount]
rate = 0.0425

[inflation]
mode      = "Scenario"
base_date = "2025-01-01"
real_rate = 0.02
margin    = 0.0025
rationale = "VM-31 3.4.4b - 25 bp additive margin per VM-20 §9.B.1"

[mortality]
table            = "2024_cso"
adjustment_order = "multiplicative_first"
improvement      = { scale = "scale_g2", base_year = 2012 }

[[mortality.adjustments]]
name  = "Company Experience"
type  = "overall_factor"
value = 0.92

[[mortality.adjustments]]
name  = "VM-20 §9 Mortality Margin"
type  = "overall_factor"
value = 1.05

[behavior.lapse.base]
table = "lapse_base"

[[behavior.lapse.base.adjustments]]
name  = "VM-20 §9 Lapse Margin"
type  = "overall_factor"
value = 0.85

[[expenses.categories]]
name       = "maintenance"
deferrable = false

[expenses.categories.columns.per_policy]
inflate = true
anchor  = "calendar"
stated  = "CY(2025)"

[[expenses.categories.durations]]
from             = 1
per_policy       = 90.0
pct_paid_premium = 0.02
per_death        = 450.0
per_surrender    = 75.0

[[expenses.categories.adjustments]]
name  = "VM-20 §9.E Maintenance Margin"
type  = "overall_factor"
value = 1.05
```

---

## What Is Not in an Assumption Bundle

- **Run-wide UL policyholder behavior overlays** (`premium_strategy`,
  `withdrawal_rate`, `loan_utilization_rate`, `[lapse_prevention]`,
  `premium_suspension`) live in `data/projection-assumptions/*.toml` — see
  [`projection_assumptions_reference.md`](projection_assumptions_reference.md).
- **Contractual product rules** (policyholder `[[charges]]`, COI tables,
  surrender schedules, `[basic_no_lapse_guarantee]`,
  `[enhanced_no_lapse_guarantee]`, `[indexed_crediting]`, `[[investment_option]]`,
  `[tax_qualification]`) live in `data/products/*.toml` — see
  [`product_toml_reference.md`](product_toml_reference.md).
- **Asset reinvestment & credited-rate strategies** live in `RunConfig` — see
  [`reinvestment_config_reference.md`](reinvestment_config_reference.md).
