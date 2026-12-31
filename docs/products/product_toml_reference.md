# Product TOML Reference

This document defines the TOML format for Universal Life and Variable Universal
Life product definitions used by the Flexible Product Engine.

## Overview

A product TOML file defines **product rules** — charges, processing order,
guaranteed rates, constraints, and rate table mappings. It does **not** contain
policy-specific data (issue age, face amount, premium). Those are supplied at
build time via `PolicyInputs`.

```rust
let registry = RateTableRegistry::from_directory("data/")?;
let config = ProductConfigFile::from_file("data/products/ul_standard.toml")?;
let product = config.build_with_registry(PolicyInputs {
    issue_age: 35,
    face_amount: 500_000.0,
    target_premium: 5000.0,
    db_option: None,
    premium_mode: None,
    characteristics: HashMap::from([
        ("Gender".into(), "M".into()),
        ("Risk_Class".into(), "NS".into()),
    ]),
}, &registry)?;

// Resolve COI table for projection
let coi_name = product.resolved_table("coi", ProjectionBasis::Current).unwrap();
let coi_table = registry.resolve_with_characteristics(coi_name, &product.characteristics)?;
```

---

## Inline vs Reference: The Brightline Rule

> **If a value varies only by policy year, inline it. If it varies by any other
> dimension (age, duration, gender, risk class, etc.), use a table reference.**

| Item | Varies by | Format |
|---|---|---|
| Policy fee | nothing | `amount = 120.0` |
| Premium load | policy year | `schedule = [0.08, 0.06]` |
| Unit load | policy year | `schedule = [0.60, 0.55]` |
| Surrender charges | policy year | `charges = [0.10, 0.09, ...]` |
| COI rates | age x duration | `role = "coi"` (table reference) |
| Corridor factors | attained age | `corridor_factors_table = "..."` |
| Mortality | age x duration | via `FlexibleAssumptions` (not in TOML) |
| Lapse rates | age x duration | via `FlexibleAssumptions` (not in TOML) |

If a charge that was previously flat or policy-year-only **graduates** to a
multi-dimensional grid (e.g., unit loads that vary by age band), move it from
an inline `schedule` to a `[[rate_table_mappings]]` entry with a logical table
name.

---

## Current vs Guaranteed

UL contracts have both **current** (non-guaranteed) and **guaranteed** maximum
charges. The TOML supports both without duplication:

- **Charges**: Each `[[charges]]` entry carries `amount` (current) and
  optionally `guaranteed_amount`. If `guaranteed_amount` is omitted,
  guaranteed = current. Same for `schedule` / `guaranteed_schedule`.
- **Rate tables**: Each `[[rate_table_mappings]]` entry has a `basis` field
  (`"Both"`, `"Current"`, or `"Guaranteed"`). Default is `"Both"`.
- **Credited rate**: The current credited rate is an assumption (varies per
  projection run). The guaranteed minimum rate is `guaranteed_interest_rate`
  in `[product]`.

**Rule**: Only specify `guaranteed_*` fields where they differ from current.
Omission means "same on both bases."

---

## File Structure

```toml
# ── Root-level keys (must appear before any [section] header) ──

cycle_steps = [...]              # Optional: custom processing order
corridor_factors = [...]         # Optional: inline corridor factors by attained age
corridor_factors_table = "..."   # Optional: logical table name (alternative to inline)
maturity_age = 121               # Optional (default: 121): attained age at which the contract endows

# ── [product] ──────────────────────────────────────────────────

[product]
product_id = "UL_2025_Standard"              # Required
coi_rate_convention = "Compound"             # Optional (default: "SimpleDivide")
guaranteed_interest_rate = 0.04              # Optional (default: 0.04)

# ── [constraints] ─────────────────────────────────────────────

[constraints]
issue_age = [18, 80]                         # Optional (default: [0, 120])
face_amount = [25_000.0, 10_000_000.0]       # Optional (default: [0.0, MAX])
db_options = ["LevelA", "IncreasingB"]       # Optional (default: all three)
default_db_option = "LevelA"                 # Optional (default: "LevelA")
premium_modes = [1, 12]                      # Optional (default: [1, 2, 4, 12])
default_premium_mode = 12                    # Optional (default: 12)

# ── [[charges]] ───────────────────────────────────────────────

[[charges]]
name = "policy_fee"                          # Required: identifier
amount = 120.0                               # Required: current charge amount
guaranteed_amount = 120.0                    # Optional (default: same as amount)
frequency = "Annual"                         # Optional (default: "Monthly")
basis = "Flat"                               # Optional (default: "Flat")
schedule = [...]                             # Optional: current per-year schedule
guaranteed_schedule = [...]                  # Optional: guaranteed per-year schedule

# ── [surrender_schedule] ──────────────────────────────────────

[surrender_schedule]
is_percentage = true                         # Optional (default: true)
charges = [0.10, 0.09, 0.08, ...]           # Required: by policy year

# ── [[rate_table_mappings]] ───────────────────────────────────

[[rate_table_mappings]]
role = "coi"                                 # Required: what the table is for
table = "coi"                                # Required: registry key (CSV file stem)
basis = "Both"                               # Optional (default: "Both")
Gender = "M"                                 # Characteristic dimensions (match CSV headers)
Risk_Class = "NS"                            # matched against PolicyInputs.characteristics
```

---

## Section Reference

### Root-level keys

| Field | Type | Default | Description |
|---|---|---|---|
| `maturity_age` | integer | `121` | Attained age (years) at which the contract **matures**: the projection ends and the maturity benefit `max(AV × inforce − loan balance, 0)` is paid. `121` is the 2001 CSO limiting age; the reserve engine treats every UL contract as endowing for its account value at this age (there is no separate "no maturity benefit" or "endow for face" kind). UL contracts should not mature before **95** — `ul_maturity_demo` uses `95` as the earliest sanctioned value. |
| `cycle_steps` | array | standard UL cycle | Custom processing order (see [`cycle_steps`](#cycle_steps)); also allowed under `[product]` |
| `corridor_factors` / `corridor_factors_table` | array / string | none | Corridor factors by attained age, inline or by logical table name (one or the other) |

`maturity_age` also drives the reserve side: the at-issue and reprojected reserve paths run to it (capped by the inner-loop horizon), the cash-flow-method prospective includes the endowment it books, and the terminal value the reserve-horizon-grading invariant asserts against is the account value at this age.

### `[product]`

| Field | Type | Default | Description |
|---|---|---|---|
| `product_id` | string | *required* | Unique product identifier |
| `product_code` | string | none | Accounting home: `[products.<CODE>]` section of `config/product_mappings.toml` (e.g., `"UL_BASIC"`). Falls back to global `[alm.accounts]` when omitted. |
| `coi_rate_convention` | enum | `"SimpleDivide"` | How annual COI rates convert to monthly |
| `guaranteed_interest_rate` | float | `0.04` | Guaranteed minimum credited rate (annual) |
| `cycle_steps` | array | standard UL cycle | Custom processing order (also allowed at root) |
| `vm20_reserving_category` | enum | inferred | Optional explicit VM-20 reserving category override (`"term"`, `"ulsg"`, `"all_other"`). |

### `[substandard_tapering]`

Optional product-level default for geometric tapering of substandard mortality
multiples (`> 1.0`) above a pivot age so adjusted rates converge back to
standard before terminal age:

```toml
[substandard_tapering]
pivot_age = 80       # attained age where extra mortality begins decaying
decay_ratio = 0.90   # geometric decay factor per year past pivot_age
```

#### `coi_rate_convention` Values

**All rates are per 1,000.** Input: annual per-1000; output: monthly per-1000.
Probability-based formulas (Compound, Unearned*) convert internally.

| Value | Formula | Notes |
|---|---|---|
| `"SimpleDivide"` | `annual / 12` | Most common in US UL products |
| `"Compound"` | `q = annual/1000; (1-(1-q)^(1/12)) * 1000` | Actuarially exact (survival complement) |
| `"UnearnedSimple"` | `q = annual/1000; (q/(1-q))/12 * 1000` | Unearned premium method, simple |
| `"UnearnedCompound"` | `q = annual/1000; u=q/(1-q); (1-(1-u)^(1/12)) * 1000` | Unearned premium method, compound |
| `"Monthly"` | no conversion | Table already stores monthly per-1000 rates |

### `[constraints]`

Defines allowable ranges and defaults for policy-level inputs. `build()`
validates inputs against these and fills defaults for omitted fields.

| Field | Type | Default | Description |
|---|---|---|---|
| `issue_age` | `[min, max]` | `[0, 120]` | Allowable issue age range |
| `face_amount` | `[min, max]` | `[0.0, MAX]` | Allowable face amount range |
| `db_options` | array | all three | Allowed death benefit options |
| `default_db_option` | enum | `"LevelA"` | Used when policy omits `db_option` |
| `premium_modes` | array | `[1, 2, 4, 12]` | Allowed premium payment modes |
| `default_premium_mode` | integer | `12` | Used when policy omits `premium_mode` |

#### `db_options` / `default_db_option` Values

| Value | Formula |
|---|---|
| `"LevelA"` | `max(face, AV * corridor_factor)` |
| `"IncreasingB"` | `face + AV` |
| `"ReturnOfPremiumC"` | `face + cumulative_premiums` |

### `[[charges]]`

Each entry defines one product charge. Charges that vary only by policy year
use an inline `schedule`. Charges that vary by other dimensions (age, gender)
should use a `[[rate_table_mappings]]` entry instead.

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | string | *required* | Charge identifier |
| `amount` | float | *required* | Current base charge amount |
| `guaranteed_amount` | float | `= amount` | Guaranteed maximum charge amount |
| `frequency` | enum | `"Monthly"` | When the charge fires |
| `basis` | enum | `"Flat"` | What the amount applies to |
| `schedule` | array | none | Current amounts by policy year (index 0 = year 1) |
| `guaranteed_schedule` | array | `= schedule` | Guaranteed amounts by policy year |

**Schedule fallback logic:**
- Current: `schedule[year-1]`, then `amount` for years beyond the schedule.
- Guaranteed: `guaranteed_schedule[year-1]`, then `schedule[year-1]` (if no
  guaranteed schedule), then `guaranteed_amount`.

#### `frequency` Values

| Value | Fires when |
|---|---|
| `"Monthly"` | Every month |
| `"Annual"` | First month of each policy year |
| `"PerPremium"` | Any month where premium > 0 |

#### `basis` Values

| Value | Charge formula |
|---|---|
| `"Flat"` | `amount` |
| `"PerThousand"` | `amount * face_amount / 1000` |
| `"PercentOfPremium"` | `amount * premium` |
| `"PercentOfAV"` | `amount * account_value` |

#### Common Charge Patterns

```toml
# Flat annual policy fee (same current and guaranteed)
[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"

# Premium load with guaranteed maximum
[[charges]]
name = "premium_load"
amount = 0.05
guaranteed_amount = 0.06
frequency = "PerPremium"
basis = "PercentOfPremium"

# Per-unit charge grading down over policy years
[[charges]]
name = "unit_load"
amount = 0.25
guaranteed_amount = 0.40
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.35, 0.30, 0.25]
guaranteed_schedule = [0.60, 0.55, 0.50, 0.45, 0.40]

# M&E risk charge (VUL) assessed on account value
[[charges]]
name = "m_and_e"
amount = 0.000625
frequency = "Monthly"
basis = "PercentOfAV"
```

### `[surrender_schedule]`

| Field | Type | Default | Description |
|---|---|---|---|
| `charges` | array | *required* | Charges by policy year (index 0 = year 1) |
| `is_percentage` | bool | `true` | `true` = percentage of AV, `false` = flat dollar |

Years beyond the schedule have zero surrender charge.

### `[[rate_table_mappings]]`

Maps categorical policy characteristics to logical table names. The engine
resolves tables at build time using first-match semantics.

| Field | Type | Default | Description |
|---|---|---|---|
| `role` | string | *required* | What the table is for (`"coi"`, `"unit_load"`, etc.) |
| `table` | string | *required* | Registry key (CSV file stem, e.g., `"coi"` for `coi.csv`) |
| `basis` | enum | `"Both"` | Which projection basis: `"Both"`, `"Current"`, `"Guaranteed"` |
| *(other keys)* | string | — | Characteristic dimensions to match |

**Table naming convention:** The `table` field should be a **registry key**.
For a standalone CSV that is its file stem (e.g., `"unit_load"` for
`unit_load.csv`); for a set directory it is the `name` in the directory's
`set.toml` manifest (e.g., `"coi"` for `data/tables/coi/`). Characteristic
dimensions (like `Gender`, `Risk_Class`) on the mapping entry select the
specific sub-table within the set.

**Set directories (`set.toml`):** A directory containing a `set.toml`
manifest loads as one logical `RateTableSet`. The manifest names the set,
declares its categorical dimensions, and maps each member CSV (a plain
numeric grid such as `Issue_Age,Policy_Year,Rate`) to one or more
categorical combinations — list-valued labels alias several combinations
onto the same physical table. This is the rate-manual layout: one file per
(sex, underwriting class), e.g. `data/tables/coi/m_ns.csv`. Because
selection happens at lookup from the policy's characteristics, a single
mapping with no characteristic keys covers every class:

```toml
[[rate_table_mappings]]
role = "coi"
table = "coi"      # set name from data/tables/coi/set.toml
```

**Characteristic key casing:** Dimension names must match the CSV column
headers exactly (e.g., `Gender`, `Risk_Class` — not `gender`, `risk_class`).
The same keys should be used in `PolicyInputs.characteristics`.

**Resolution rules:**
1. For each role, the engine scans mappings top-to-bottom.
2. A mapping matches if **all** its characteristic values match the policy's
   `characteristics` HashMap.
3. A mapping with no characteristics (only `role` and `table`) matches any
   policy — use this for tables that don't vary by characteristics.
4. First match per (role, basis) wins.
5. `"Both"` mappings populate both current and guaranteed maps.
6. Guaranteed roles without an explicit guaranteed mapping fall back to the
   current mapping.
7. If any role has no match, `build()` returns an error.

**The `"coi"` role is special**: it also populates `UniversalLifeProduct.coi_table_name`
for backward compatibility.

### `[indexed_crediting]`

Indexed crediting on the fund-bucket ladder (spec: `spec/iul-indexed-crediting/`).
Its presence makes the product an IUL: a new-business policy opens with a
fixed holding at zero and the declared strategies as its sweep targets; an
in-force policy keeps the extract's buckets and sweeps on the product's
strategies from then on.

```toml
[indexed_crediting]
holding_rate = 0.025           # annual declared rate on the fixed holding
buy_in_delay_months = 1        # months a premium waits before the sweep (default 1)
charge_deduction = "pro_rata"  # pro_rata | fixed_first | fifo
index_map = { SP500 = "equity" }   # strategy index id → scenario asset class (optional)

[[indexed_crediting.strategies]]
name = "sp500_cap"
index = "SP500"          # the id the return source is keyed by
term_months = 12         # the segment credits once, at the end of this term
cap = 0.085              # maximum credited return over the term
participation = 1.0      # multiplier on the index return (default 1)
floor = 0.0              # minimum credited return over the term (default 0)
allocation = 0.60        # this strategy's share of every sweep
eligible_value = "deposit"   # deposit | average_monthly (default deposit)

[[indexed_crediting.strategies]]
name = "sp500_par75"
index = "SP500"
term_months = 24
cap = 1.0e9
participation = 0.75
allocation = 0.40
```

**Mechanics.** The holding credits `max(declared, guaranteed)` every month.
A premium lands in the holding and, after `buy_in_delay_months`, sweeps into
one segment per strategy by `allocation` (the rounding residue goes to the
last strategy, so the sweep is exact). A segment credits nothing during its
term; at `deposit + term_months` it credits
`eligible × clamp(participation × R, floor, cap)` where `R` compounds the
index's monthly returns over the segment's own window. Matured value returns
to the holding and re-buys on the next sweep. Charges are deducted across the
buckets by `charge_deduction`.

**Index return sources**, in precedence order: the scenario's asset-class path
when the strategy's index maps to a class the scenario carries (`index_map`, or
the id itself when it names a class, case-insensitively); else the assumption
bundle's `[index_returns.<index>]` section (`monthly = [...]` by policy month or
`annual = x`). With neither, `R = 0`, the segment credits its floor, and the
run warns once per product per index. **Guaranteed basis:** no series; the
holding credits the guaranteed rate alone and segments credit their floor.

**Validation:** allocations must sum to one; `floor ≤ cap`; `participation > 0`;
`term_months > 0`; the section cannot appear beside `[[investment_option]]`
(a VUL separate account).

**Scope.** This is the crediting mechanics of the contract as issued. AG 49-A
is an illustration-actuary constraint on illustrated rates and is out of
scope; nothing here illustrates.

### `[basic_no_lapse_guarantee]` and `[enhanced_no_lapse_guarantee]`

Two sections, both named after the policy-form wording. A product may carry either one or both.

**`[basic_no_lapse_guarantee]`** is the standard-UL Minimum Monthly Premium provision.

```toml
[basic_no_lapse_guarantee]
period_months = 60                                  # required, 1..=60
minimum_monthly_premium_table = "ul_standard_mmp"   # optional: per $1,000 by Issue_Age
```

- **Period:** a period over 60 months fails to load, because a longer guarantee is a secondary guarantee and belongs in the enhanced section.
- **The test:** premiums paid, less partial surrenders and their surrender charges and any loan increase, must be at least the sum of Minimum Monthly Premiums through the current month. While it holds, a negative account value does not lapse the policy. Nothing else changes: voluntary lapse still applies.
- **The amount is policy data:** it comes from the `minimum_monthly_premium` inforce column (contract CSV / `inforce_policies`). The table, applied to the policy's own face, is only the fallback. A policy with neither has no basic guarantee, and an amount of zero or less refuses.
- **Inforce policies:** a policy that opens inside its period is taken to have met the test to date.
- **Reserves honour it** (and the enhanced guarantee). A VM-20 recipe states the premium its valuation-date projections pay for a guaranteed policy (`guaranteed_policy_premium`: `"keep_in_force"`, which the library uses, or `"gmp"`). See the recipe-requirement note at the top of `data/valuation-methods/library.toml`.

**`[enhanced_no_lapse_guarantee]`** is the secondary guarantee: the premium-accumulation, shadow-account and CG-bucket tests.

```toml
[enhanced_no_lapse_guarantee]
enabled = true
nlg_type = "PremiumFunding"                  # or ShadowAccount / Hybrid
schedule_table = "nlg_required_premium_gul_2025"
guarantee_period = "to_maturity"             # required: or { months = N }
```

- **Period:** `guarantee_period` is required, because a long guarantee is not necessarily a lifetime one. After the period the guarantee stops protecting the policy.
- **Schedule table:** a table that stops inside the period refuses at setup. A named table that is missing only warns, and the guarantee then holds unconditionally until the data lands.
- **Other fields on `[enhanced_no_lapse_guarantee]`:** `catch_up_allowed` (bool, default `false`), `test_frequency` (`"Monthly"` default \| `"PremiumDate"`), `accumulate_with_interest` (bool, default `false`), `accumulation_rate` (float, default `0.0`), `hybrid_early_years` (optional u32, for `nlg_type = "Hybrid"`).
- **Shadow accounts (`[[enhanced_no_lapse_guarantee.shadow_accounts]]`):** Up to 4 parallel shadow accounts (`MAX_SHADOW_ACCOUNTS = 4`), each with `name`, `coi_table_role`, optional `coi_rate_convention`, `credited_rate_schedule` (by policy year, hold-last), `grace_period_months` (default `0`), and `[[enhanced_no_lapse_guarantee.shadow_accounts.charges]]` (same schema as `[[charges]]`).
- **3-Bucket CG system (`[enhanced_no_lapse_guarantee.cg_buckets]`):** Alternative to flat shadow accounts: `cg1_interest_rate`, `cg2_interest_rate`, `cg3_interest_rate`, `monthly_admin_fee`, `monthly_expense_charge`, `expense_charge_duration_years` (default `10`), `premium_expense_pct_to_target`, `premium_expense_pct_over_target`, `db_discount_factor` (default `1.0`), `annual_charge` (default `0.0`), `annual_charge_month` (`1..=12`, default `1`), `coi_table_a_role`, `coi_table_b_role`.
- **Old name:** the section was called `[no_lapse_guarantee]`, and that name now refuses to load.

### `[tiered_coi]` and `[banded_coi]`

Optional COI band structures. **Mutually exclusive** — setting both fails at
product build. Both require bands ordered low → high with an open-ended top
band (omit `upper_naar`).

- **`[tiered_coi]` (marginal-bracket slicing):** Slices NAAR across bands like
  tax brackets. Each `[[tiered_coi.bands]]` entry takes optional `upper_naar`,
  `rate_multiplier` (default `1.0`), and `kind`: `"MultiplyBaseRate"` (default)
  or `"AbsoluteMonthlyPer1000"` (requires `rate`).
- **`[banded_coi]` (select-one size band, max 8 bands):** Total NAAR falls into
  one half-open band $[L, U)$ and that band's rate applies to the full NAAR.
  Each `[[banded_coi.bands]]` entry takes optional `upper_naar`, `rate_multiplier`
  (default `1.0`), and `kind`: `"RateTable"` (requires `table_name`),
  `"MultiplyBaseRate"` (default), or `"AbsoluteMonthlyPer1000"` (requires `rate`).

```toml
[banded_coi]
[[banded_coi.bands]]
upper_naar = 100_000.0
kind = "MultiplyBaseRate"
rate_multiplier = 1.00

[[banded_coi.bands]]
# omit upper_naar for the open-ended top band
kind = "MultiplyBaseRate"
rate_multiplier = 0.85
```

### `[policy_loan]`

Optional. Declares UL loan terms (the loan utilization rate comes from
`data/projection-assumptions/*.toml`). When present, `cycle_steps` **must**
include `MaintainPolicyLoan` immediately after `CreditInterest`.

| Field | Type | Default | Description |
|---|---|---|---|
| `loan_interest_rate` | float | *required* | Annual interest rate charged on standard loans |
| `loan_credited_rate` | float | *required* | Annual interest rate credited to loaned AV |
| `interest_convention` | `"Advance"` \| `"Arrears"` | `"Advance"` | Whether loan interest capitalises monthly (`Advance`) or accrues simply and capitalises at anniversary (`Arrears`) |
| `preferred_loan_after_year` | integer | `0` (never) | Policy year after which preferred loan rates apply |
| `preferred_loan_interest_rate` | float | `0.0` | Annual interest rate charged on preferred loans |
| `preferred_loan_credited_rate` | float | `0.0` | Annual credited rate on AV backing preferred loans |

### `[withdrawal]`

Optional. Product-level partial surrender rules (withdrawal rate comes from
`data/projection-assumptions/*.toml`):

| Field | Type | Default | Description |
|---|---|---|---|
| `free_withdrawal_pct` | float | `0.10` | Annual free withdrawal percentage of `(AV - loans)` |
| `fee_per_withdrawal` | float | `0.0` | Flat dollar fee per withdrawal |
| `available_after_year` | integer | `1` | Policy year after which withdrawals are allowed (`0` = immediate) |
| `min_remaining_face` | float | `0.0` | Minimum face amount required after proportional reduction |

### `[tax_qualification]`

Optional IRC §7702 compliance configuration:

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | *required* | Activates `EnforceTaxLimits` and `Evaluate7702` |
| `test` | `"GPT"` \| `"CVAT"` | *required* | Guideline Premium Test or Cash Value Accumulation Test |
| `cvat_nsp_table` | string | none | Per-\$1,000 NSP table by attained age (CVAT) |
| `gpt_gsp_table` | string | none | Per-\$1,000 Guideline Single Premium table by issue age (GPT) |
| `gpt_glp_table` | string | none | Per-\$1,000 Guideline Level Premium table by issue age (GPT) |
| `statutory_interest_rate` | float | `0.04` | Informational rate baked into the tables |
| `mortality_basis` | string | `"2001_CSO"` | Informational mortality basis label |

### `[separate_account]` and `[[investment_option]]` (VUL)

Declares a VUL product's separate-account lineup (mutually exclusive with
`[indexed_crediting]`):

```toml
[separate_account]
proxy_tenor_months = 120   # required: default risk-free tenor for rate-derived proxy
proxy_spread = 0.025       # required: default annual spread over proxy tenor

[[investment_option]]
class = "Equity"           # AssetClass name (Equity, FixedIncome, MoneyMarket, ...)
expense = 0.0125           # annual M&E + fund fee
return = 0.08              # deterministic annual gross return
proxy_tenor_months = 120   # optional per-option override (pairs with proxy_spread)
proxy_spread = 0.045
```

Per-policy allocations come from inforce `SeparateAccount` buckets, not the
product TOML.

### `[[valuation_bases]]`

One entry per reserve basis the product computes, binds or derives.

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | string | required | The basis name, and the key of `MonthlyPeriod.reserves`. |
| `method` | string | none | A method in `data/valuation-methods/library.toml`. Required unless the basis is derived or binding-only. |
| `assumption_set` | string | none | The bundle id under `data/assumptions/use-cases/` the basis resolves against. |
| `tax_multiplier` | float | none | Derives the basis from `derived_from` by this factor; no inner loop runs. |
| `derived_from` | string | none | The basis a derived basis multiplies. |
| `company_expense` | `"include"` \| `"exclude"` | `"include"` | Whether the reserve takes the bundle's company expense (`[expenses]` rows). Exclude strips the rows for this basis. On an identity method (PV benefits − PV premiums) include adds the PV of booked expense; a cash-flow method (VM-20 DR/SR) reads it as `pv_expenses`. Formula reserves (NPR, CRVM) read none either way. Refused on a derived or binding-only basis. |

```toml
[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "ul_standard_best_estimate_2025Q1"
# company_expense = "exclude"   # benefits minus premiums only
```

### Not in a product TOML: non-UL products

Term life, plain whole life, ISWL, participating whole life, variable annuities,
and fixed annuities have no file under `data/products/`. They are declared by
`[products.<CODE>]` sections in `config/product_mappings.toml` with a `kind`
(`term_life`, `whole_life`, `iswl`, `par_wl`, `variable_annuity`,
`fixed_annuity`) and that kind's `params`, and the inforce `product_id` **is**
the code. See [`fixed_life.md`](fixed_life.md), [`iswl.md`](iswl.md),
[`par_wl.md`](par_wl.md), [`variable_annuity.md`](variable_annuity.md), and
[`fixed_annuity.md`](fixed_annuity.md).

### `cycle_steps`

Processing order. Can appear at root level or under `[product]` (product-level
takes priority). If omitted, uses the standard UL cycle.

At load, `cycle_steps` (after stripping no-op steps) must resolve to one of
four **named cycles** (`Ul`, `Vul`, `Gul`, or `DeathFirst`), each optionally
including `EvaluateNoLapseGuarantee` immediately after `ApplyPremium` and/or
`MaintainPolicyLoan` immediately after `CreditInterest`. Any other step order
is refused at load (`flexible-engine/src/cycle.rs`, `spec/ul-driver` REQ-203).

**Standard UL cycle (`Ul`, default):**
```toml
cycle_steps = [
    "ApplyLapse",              # Lapse first — wouldn't pay premium then surrender
    "EnforceTaxLimits",        # Cap premium (GPT) or bump DB (CVAT) before premium flows
    "ApplyPremium",
    "DeductExpenseCharges",
    "CalculateDeathBenefit",
    "CalculateNAAR",
    "DeductCOI",
    "CreditInterest",
    "ApplyMortality",          # Death at end of month — unplanned event
    "CalculateSurrenderValue",
    "Evaluate7702",            # Post-facto diagnostic (should always pass after enforcement)
    "RecordEndOfPeriod",
]
```

**VUL cycle (`Vul`, interest before COI):**
```toml
cycle_steps = [
    "ApplyLapse",              # Lapse first
    "EnforceTaxLimits",        # Cap premium (GPT) or bump DB (CVAT) before premium flows
    "ApplyPremium",
    "DeductExpenseCharges",
    "CreditInterest",          # Interest before COI for VUL
    "CalculateDeathBenefit",
    "CalculateNAAR",
    "DeductCOI",
    "ApplyMortality",          # Death at end
    "CalculateSurrenderValue",
    "Evaluate7702",            # Post-facto diagnostic (should always pass after enforcement)
    "RecordEndOfPeriod",
]
```

#### Available Steps

| Step | Description |
|---|---|
| `EnforceTaxLimits` | IRC §7702 pre-premium enforcement: GPT caps premium at `max(GSP, cumulative GLP)` with refund; CVAT bumps specified amount upward to keep the corridor. No-op without `[tax_qualification]`. |
| `ApplyPremium` | Repay any uncollectable-charge pot, then add net premium to account value (or fixed holding / new-money cohort). |
| `EvaluateNoLapseGuarantee` | Optional step (must immediately follow `ApplyPremium`). Runs enhanced NLG funding test, shadow-account mini-cycle, or CG-bucket waterfall. |
| `DeductExpenseCharges` | Deduct policyholder expense charges (policy fee, premium load, unit load, M&E). |
| `CalculateDeathBenefit` | Calculate DB from current AV and corridor factor (writes to context). |
| `CalculateNAAR` | Calculate net amount at risk from DB and AV (writes to context). |
| `DeductCOI` | Deduct cost of insurance — flat, tiered, or banded (reads NAAR from context). |
| `DeductSurrenderCharges` | No-op placeholder (surrender charges are applied in `CalculateSurrenderValue` and `ProcessWithdrawal`). |
| `CreditInterest` | Credit interest to account value (or bucketed/VUL funds). |
| `MaintainPolicyLoan` | Optional step (must immediately follow `CreditInterest`). Accrues loan interest, tests overloan, and applies utilization reset. |
| `ProcessWithdrawal` | Processes assumption-driven partial surrender with free-withdrawal limit and proportional face reduction. |
| `ApplyMortality` | Apply mortality decrement via shared `conventions::decrement`. |
| `ApplyLapse` | Apply lapse decrement via shared `conventions::decrement` (overridden to 0 while enhanced `nlg_active`). |
| `ApplyOtherDecrements` | No-op placeholder. |
| `CalculateSurrenderValue` | Calculate and record cash surrender value (`max(AV - surrender_charge - loan_owed, 0)`). |
| `Evaluate7702` | Post-facto IRC §7702 compliance diagnostic. No-op without `[tax_qualification]`. |
| `RecordEndOfPeriod` | Record end-of-period values, IUL segment readings/maturities, and optional `PeriodSnapshot`. |

---

## PolicyInputs (Not in TOML)

These fields are supplied at runtime via `PolicyInputs` when calling
`ProductConfigFile::build()`. They represent contract-specific data.

| Field | Type | Required | Description |
|---|---|---|---|
| `issue_age` | u32 | yes | Issue age of the insured |
| `face_amount` | f64 | yes | Initial face amount |
| `target_premium` | f64 | yes | Target premium (annual) |
| `db_option` | enum or None | no | Death benefit option (uses product default) |
| `premium_mode` | u32 or None | no | Premium payment mode (uses product default) |
| `characteristics` | HashMap | yes | Categorical traits for rate table resolution |

Common characteristics: `Gender` (`"M"`, `"F"`), `Risk_Class` (`"NS"`, `"SM"`).
The keys must match both the CSV column headers and the dimension names used in
`[[rate_table_mappings]]` (case-sensitive).

---

## TOML Placement Rules

TOML has scoping rules that affect where keys can appear:

1. **Root-level keys** (`cycle_steps`, `corridor_factors`, `corridor_factors_table`,
   `maturity_age`) must appear **before** any `[section]` header.
2. **Section keys** (e.g., `product_id`) appear after their `[section]` header
   and before the next header.
3. **Array-of-tables** (`[[charges]]`, `[[rate_table_mappings]]`) can appear
   anywhere, but bare keys after the last `[[...]]` entry belong to that entry.

This means `cycle_steps` should be placed at the top of the file (before
`[product]`) or inside `[product]`.

---


## Policyholder Behavior Overlays (Not in Product TOML)

Run-wide UL policyholder behavior toggles — `[lapse_prevention]`,
`premium_strategy`, `withdrawal_rate`, `loan_utilization_rate`, and
`premium_suspension` — do **not** live in product TOMLs or assumption bundles.
They live in `data/projection-assumptions/*.toml` and are referenced per run
via `RunConfig.projection_assumptions`. See
[`projection_assumptions_reference.md`](projection_assumptions_reference.md)
for the full schema and examples.

---

## Limitations

- **No conditional logic in TOML.** Product rules are static. Conditional
  behavior (e.g., "waive policy fee after year 10") requires engine-level
  support, not TOML configuration.
- **Schedules are policy-year-indexed only.** There is no support for
  schedules that vary by attained age or calendar year within the TOML.
  Use a table reference for multi-dimensional data.
- **Rate tables are logical names only.** The TOML maps characteristics to
  table names. Actual rate data is loaded separately and matched by name at
  runtime.
- **No inheritance or templates.** Each product TOML is self-contained.
  Shared values must be duplicated across files. (Consider a product family
  pattern if this becomes unwieldy.)
- **Corridor factors**: Either inline (`corridor_factors = [...]` at root)
  or by table reference (`corridor_factors_table = "..."`). Not both.
- **Single COI convention per product.** All COI rates for a product use the
  same annual-to-monthly conversion.
