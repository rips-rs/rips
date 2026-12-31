# Fixed Life Products (Term Life and Plain Whole Life)

Term life and plain (non-participating, fixed-schedule) whole life are the
**schedule-based family** on the shared policy-month driver
(`actuarial-math/src/policy_month/schedule.rs`, [ADR-005](../design/adrs/005_policy_month_driver.md),
[`spec/fixed-products-in-blocks/`](../../spec/fixed-products-in-blocks/)).

Neither product has a file under `data/products/`. Both are declared in
`config/product_mappings.toml` and stepped in ALM blocks through
`BlockProduct::Fixed(FixedBlockProduct)` (`insurance-core/src/alm/block_product.rs`).
For interest-sensitive whole life, participating whole life, and whole-life
policy loans, see [`iswl.md`](iswl.md), [`par_wl.md`](par_wl.md), and
[`policy_loans.md`](policy_loans.md).

---

## Declaring a Product (`config/product_mappings.toml`)

The mapping section code (`TERM_20`, `WL_20PAY`, etc.) is also the inforce
`product_id`.

### Term Life (`kind = "term_life"`)

```toml
[products.TERM_20]
kind = "term_life"
inforce_types = ["TermLife"]

[products.TERM_20.params]
term_years = 20          # coverage period in years
# optional:
# premium_term = 15      # defaults to term_years
# is_decreasing = false  # linear decreasing face: face * (1 - policy_year / term)

[[products.TERM_20.valuation_bases]]
name = "best_estimate"
assumption_set = "ul_standard_best_estimate_2025Q1"

[[products.TERM_20.valuation_bases]]
name = "statutory"
assumption_set = "fixed_statutory_1980cso_4pct"
```

Shipping instances: `TERM_10`, `TERM_20`, `TERM_30`.

### Plain Whole Life (`kind = "whole_life"`)

```toml
[products.WL_20PAY]
kind = "whole_life"
inforce_types = ["WholeLife"]

[products.WL_20PAY.params]
premium_years = 20       # 100 = life-pay (pay to age 100)
# optional: loan_rate = 0.06  (enables policy loans via Loaned<FixedProductSpec>)
# Cash value per $1 of face by policy year (1-based, flat within year; 0 beyond end)
cash_value_factors = [0.00, 0.03, 0.06, ...]

[[products.WL_20PAY.valuation_bases]]
name = "best_estimate"
assumption_set = "ul_standard_best_estimate_2025Q1"

[[products.WL_20PAY.valuation_bases]]
name = "statutory"
assumption_set = "fixed_statutory_1980cso_4pct"
```

Shipping instances: `WL_20PAY`, `WL_20PAY_LOAN` (with `loan_rate = 0.06`),
`WL_LIFE` (`premium_years = 100`).

---

## Monthly Contract Mechanics (`policy_month/schedule.rs`)

Both products carry no internal fund state (`State = ()`, `Inputs = ()`) and
receive no ALM credited rate. Each month is driven by `policy_month::step_month`:

- **Default premium mode:** Annual (`1`) unless overridden by the policy's
  inforce `premium_mode`. Premiums are payable while `policy_year <= premium_term`
  (term) or `policy_year <= premium_years` (whole life).
- **Decrements:** Monthly mortality and lapse rates come from the `best_estimate`
  assumption bundle via `policy_month::conventions` (including generational
  mortality improvement when declared) and the shared `decrement(inforce, rate)`
  primitive.
- **Term life:**
  - `death_benefit` = `face_amount` (or `face_amount * (1 - policy_year / term)`
    when `is_decreasing = true`).
  - `surrender_value` = `0.0` (no cash value).
  - Expires at the end of policy month `12 * term_years` (`Ending::Expires`)
    with no maturity payment; months beyond expiry return `None`.
- **Whole life:**
  - `death_benefit` = `face_amount`.
  - `surrender_value` = `face_amount * cash_value_factors[policy_year - 1]`
    (flat within the policy year; `0.0` beyond the schedule or if omitted).
  - Endows when `attained_age_months + 1 >= 120 * 12` (`LIMITING_AGE = 120`),
    paying `Ending::Matures { benefit: face_amount }` to surviving lives.
- **Policy loans (whole life only):** When `loan_rate` is declared on a
  `whole_life` product, the block wraps `FixedProductSpec` in the `Loaned<F>`
  adaptor secured by the guaranteed cash value. See [`policy_loans.md`](policy_loans.md).

---

## Reserves

- **ALM Block Path (`FixedReserveSchedule`, `alm/block_product.rs`):**
  Precomputes a per-unit **Net Level Premium** reserve schedule from the
  product's `statutory` valuation basis (e.g., `fixed_statutory_1980cso_4pct`:
  1980 CSO Male ALB at 4%, zero lapse, zero expense), keyed by
  `(product_code, issue_age, characteristics)` — and `@<issue_year>` when the
  statutory mortality bundle declares generational improvement. Reported on
  `block_reserve_monthly` as `struck`.
- **Standalone Annual Engine (`actuarial-math/src/fixed/`):**
  `FixedProductEngine` also provides standalone annual projections (reserves
  are computed via `net_level_premium_reserves` / `FixedReserveSchedule` on
  the ALM block path).

---

## Ledger Accounts

Declared explicitly on each `[products.<CODE>.accounts]` section in
`config/product_mappings.toml` (term uses the `AA = 10` family; plain whole
life uses `AA = 20`, alongside shared `00*` settlement accounts):

| Item | Term Life (`TERM_*`) | Plain Whole Life (`WL_*`) |
|---|---|---|
| First-year / renewal premium | `10411001` / `10411002` | `20411001` / `20411002` |
| Cash / reserve / reserve expense | `00110100` / `00214000` / `00514050` | `00110100` / `00214000` / `00514050` |
| Death claim / surrender / maturity | `00516020` / `00516530` / — | `00516020` / `00516530` / `00516532` |
| Memo: face / lives / CSV | `10616020` / `10619500` / — | `20616025` / `20619505` / `20616534` |
| Policy loan asset / interest / opening / memo *(loaned WL)* | — | `20112500` / `20412540` / `20412500` / `20612500` |

Golden ledger baselines: `tests/golden/alm_ledger_baseline_term.tsv`,
`alm_ledger_baseline_whole_life.tsv`, and `alm_ledger_baseline_policy_loans.tsv`.
