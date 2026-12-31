# Projection Assumptions Reference

Projection-assumptions files live in `data/projection-assumptions/` and
configure *policyholder behavior* fields that are uniform across the entire
run. They are distinct from assumption TOML files (`data/assumptions/*.toml`),
which configure per-basis reserve rates (mortality, lapse, discount rate).

For assumption TOML fields (mortality, lapse, discount rate, VM-20 margins),
see [`assumption_toml_reference.md`](assumption_toml_reference.md).
For product TOML fields (charges, COI tables, cycle steps),
see [`product_toml_reference.md`](product_toml_reference.md).

---

## Why a separate file type?

These four fields describe *how the policyholder behaves during the projection*,
not which reserve basis or valuation formula applies. They are:

- **Projection-uniform** — there are no per-basis or per-product-class variants.
  The same policyholder behavior is applied across the entire run.
- **Not rate-table data** — they are behavioral scalars or structural choices,
  not numeric tables that vary by issue age or policy year.
- **Orthogonal to `AssumptionBundle`** — adding them to the per-basis assumption
  block would couple valuation methodology to behavioral assumptions in a way
  that obscures which inputs drive which results.

---

## File location and run-config reference

Files live in:

```
data/projection-assumptions/<name>.toml
```

Reference a file from the run config JSON:

```json
{
  "projection_date": "2026-01-01",
  "projection_assumptions": "projection-assumptions/example_conservative_ph.toml"
}
```

The path is resolved relative to `data_dir` (the engine's `--data-dir` argument).
Absolute paths are also accepted.

When the field is absent, the engine uses its programmatic defaults for all
four fields — existing run configs are fully backward-compatible.

---

## Schema overview

All four fields are optional. An empty file (or a file with only some fields)
is valid; absent fields leave the corresponding value at its programmatic
default. `deny_unknown_fields` is enforced at parse time — a misspelling like
`withdrawl_rate` is a hard error, not a silent no-op.

| Field | Type | Default | Description |
|---|---|---|---|
| `lapse_prevention` | inline table | `None` (feature off) | Lapse-prevention premium top-up configuration. When set, enables the backward-walk linear solve that computes an additional monthly premium to prevent policy lapse. |
| `premium_strategy` | tagged inline table | `None` (keep existing) | How the premium amount is determined each period. When absent, leaves the strategy set programmatically by the ALM layer (typically `Level`). |
| `withdrawal_rate` | float (0.0–1.0) | `None` → `0.0` | Annual fraction of eligible AV to withdraw. 0.0 = no withdrawals modeled. |
| `loan_utilization_rate` | float (0.0–1.0) | `None` → `0.0` | Fraction of AV assumed outstanding as policy loans. 0.0 = no loans modeled. |
| `premium_suspension` | inline table | `None` (feature off) | Per-policy-year incremental fractions of the still-paying cohort that suspend premium remittance. Scales premium remitted (not inforce); "save from lapsing" comes from `lapse_prevention` when configured. |

---

## `lapse_prevention`

Enables the lapse-prevention premium top-up feature. When set, the engine
computes each month the additional premium needed to keep account value above
zero (backward-walk linear solve). The top-up is additive to the stated
premium from `premium_strategy`; the strategy's ratchet is unaffected.

| Sub-field | Type | Required | Description |
|---|---|---|---|
| `max_annual_top_up` | float | no | Maximum top-up premium per policy per year ($). Absent or omitted = uncapped (full gap always applied). |

### Examples

```toml
# Uncapped: full gap always applied
[lapse_prevention]

# Capped at $5,000 per year
[lapse_prevention]
max_annual_top_up = 5000.0

# Capped at $10,000 per year
[lapse_prevention]
max_annual_top_up = 10000.0
```

When the cap binds, the engine emits a `DiagnosticCategory::LapsePreventionCapBinding`
event so operators can identify budget-constrained policies.

To disable lapse prevention entirely (the default), omit the `[lapse_prevention]`
section or remove the file reference from the run config.

---

## `premium_strategy`

Controls how the premium amount is determined each period. Uses a tagged-enum
shape with a `kind` discriminator.

| Kind | Fields | Description |
|---|---|---|
| `"level"` | none | Fixed premium throughout the projection. The amount comes from inforce data or the product's target premium. This is the engine default when no file is loaded. |
| `"nlg_minimum"` | none | Pay the minimum premium required to keep the NLG active each year. Ratchet-only (never decreases). Standard US statutory practice for asset adequacy / cash flow testing. Falls back to Level for shadow-account and CG-bucket products. |
| `"solve_to_maturity"` | none | Bisection-solve for the smallest level annual premium at which CV ≥ DB at the policy maturity age (planned-premium-wins: if the inforce record carries a non-zero planned premium, the solver is skipped and that premium is used directly). Upper bracket = IRC §7702 GPT/CVAT cap. On failure, emits `DiagnosticCategory::EndowmentNotAchievable` and uses the cap premium. |

### Planned-premium-wins semantics ()

The solver only fires when the effective annual premium is zero. If the inforce
record already carries a non-zero planned premium (from the product's
 or ), the solver is skipped
and the projection uses that premium as a level amount. This lets the solver
co-exist with scenario overrides without interfering with them.

### Bracket selection ()

- **Lower bound**:  — ensures the solved premium
  does not deactivate the NLG when one is present.
- **Upper bound**: IRC §7702 GPT Guideline Single Premium for GPT products, or
  CVAT Net Single Premium for CVAT products. For products with no §7702
  specification, falls back to  as a conservative ceiling.

Callers with exact GSP/NSP rate-table lookups can pass tighter bounds via
 in the Rust API.

### Failure fallback ()

When  — endowment impossible within the §7702 cap — the
solver sets  and uses the
cap premium as a best-effort Level premium. The run continues; a
 warning appears in the run
diagnostics.

### Examples

```toml
# Standard default — level premium
premium_strategy = { kind = "level" }

# Statutory adverse-policyholder assumption
premium_strategy = { kind = "nlg_minimum" }

# Bisection solve for endowment premium (§7702-capped)
premium_strategy = { kind = "solve_to_maturity" }
```

---

## `withdrawal_rate`

Annual fraction of eligible account value assumed to be withdrawn each year.
Eligible AV = account value minus outstanding loan balance.

```toml
withdrawal_rate = 0.03   # 3% of eligible AV per year
```

| Value | Interpretation |
|---|---|
| `0.0` | No withdrawals (default) |
| `0.01` | 1% per year — conservative statutory |
| `0.03` | 3% per year — typical adverse-case assumption |
| `0.05` | 5% per year — upper end of industry range |

---

## `loan_utilization_rate`

Fraction of account value assumed to be outstanding as policy loans at any
point in the projection. **UL only.** It is applied as a block-level
behavioural assumption: each month a UL loan is reset to this share of the
account value. Inforce `loan_balance` and `loan_accrued_interest` open the
loan on the block path, the only path that projects inforce; the standalone
projections start from issue with no loan. At `0.0` an inforce loan still
accrues interest and can overloan; it is only not reset
([universal_life.md](universal_life.md#policy-loans)).

The whole-life families (plain WL, ISWL, par WL) do not read this key. Their
utilization is the best-estimate bundle's `[behavior.loans] utilization`.
Their inforce `loan_balance` and `loan_accrued_interest` open the loan on the
block path, which is the only path they project on. See
[policy_loans.md](policy_loans.md).

```toml
loan_utilization_rate = 0.08   # 8% of AV modeled as loaned
```

| Value | Interpretation |
|---|---|
| `0.0` | No policy loans modeled (default) |
| `0.03` | 3% — minimal loan usage |
| `0.08` | 8% — typical statutory assumption for loan-prone cohorts |
| `0.15` | 15% — adverse assumption for universal life with mature loan books |

---

## `premium_suspension`

A per-policy-year vector of **incremental** suspension fractions — the share of
the *still-paying* cohort that stops remitting premium at each duration. It is a
**"non-decrementing decrement"**: the rates compound into a surviving full-pay
share `paying_fraction(year) = ∏(1 − rate)` exactly like a lapse rate, but scale
the **premium remitted**, never the **inforce count**. The policy stays fully in
force; only its funding shrinks (`remitted = scheduled × paying_fraction`).

```toml
premium_suspension = { rates = [0.0, 0.02, 0.03, 0.03, 0.02] }   # by policy year 1..5
```

| Sub-field | Type | Required | Description |
|---|---|---|---|
| `rates` | array of float (0.0–1.0) | yes | Incremental suspension fraction by policy year; index 0 = policy year 1. Beyond the vector the rate is 0 (the paying share is **frozen**, not eroded by the last rate). |

**"Resume only to save from lapsing."** Suspension does not, by itself, resume
premium. When `[lapse_prevention]` is *also* configured, its minimum-to-survive
top-up runs against the reduced premium, so a suspended policy is kept in force
with the smallest premium that avoids lapse (`remitted = max(suspended_scheduled,
minimum_to_survive)`). The two settings are **independent**: with
`lapse_prevention` omitted (the default), a suspended policy simply lapses when
its account value goes negative — the **UL-as-term** case. Reduced premium can
likewise fail an NLG funding test, all with no special-case handling.

Applies to the deterministic UL projection march; not to the premium-solve trial
(which targets the full-pay premium) or the stochastic reserve inner loop. See
`spec/premium-suspension/`.

| Example | Interpretation |
|---|---|
| `rates = [0.0]` | No suspension (equivalent to omitting the field) |
| `rates = [0.0, 0.05, 0.05]` | 5% of payers suspend in year 2, another 5% of the remainder in year 3, level thereafter |
| `rates = [1.0]` | All contracts suspend immediately (paid-up unless saved by lapse-prevention) |

---

## Complete example

The full sample file is at
`data/projection-assumptions/example_conservative_ph.toml`. It exercises the
behavior fields with realistic statutory asset adequacy values:

```toml
# Projection Assumptions — Conservative Policyholder Behavior
#
# Statutory asset adequacy / adverse-policyholder assumption set.
# Reference from run config:
#   { "projection_assumptions": "projection-assumptions/example_conservative_ph.toml" }

# NLG minimum — adverse policyholders exercise the guarantee
premium_strategy = { kind = "nlg_minimum" }

# 3% partial-surrender rate per year
withdrawal_rate = 0.03

# 8% of AV continuously outstanding as policy loans
loan_utilization_rate = 0.08

# Premium suspension — share of payers that stop funding by duration
premium_suspension = { rates = [0.0, 0.02, 0.03, 0.03, 0.02] }

# Lapse-prevention top-up, capped at $5,000/year
# (also the "save from lapsing" floor for the suspended share above)
[lapse_prevention]
max_annual_top_up = 5000.0
```

---

## Cross-references

- [`assumption_toml_reference.md`](assumption_toml_reference.md) — per-basis
  reserve rates (mortality, lapse table, discount rate, VM-20 margins). Those
  four fields are **not** in this file.
- [`product_toml_reference.md`](product_toml_reference.md) — product structure
  (charges, COI tables, NLG mechanics, cycle steps).
- `spec/premium-solve/requirements.md` — `lapse_prevention` closes REQ-005
  from that spec (TOML-configurable flag, previously programmatic-only).
