# Flexible Product Engine — Developer Guide

This guide maps the UL/IUL/VUL/GUL engine architecture so you can find
what you need and know what to touch when adding or modifying features.

The engine is the **`flexible-engine`** crate (ADR-004). Paths below are
crate-relative — `flexible-engine/src/engine.rs` was `actuarial-math/src/flexible/engine.rs`
before the split. Crate-level rules, including the two renaming traps the split
left behind, are in [`flexible-engine/AGENTS.md`](../../flexible-engine/AGENTS.md).

## Architecture Overview

The engine processes each policy month as a configurable sequence of
**cycle steps**. The product defines the step order; each step reads
from shared context, mutates policy state, and writes to the period
output.

```
TOML Config  →  ProductConfigFile::build()  →  UniversalLifeProduct (runtime)
                                                        │
Assumptions  →  FlexibleAssumptions ─────────────────────┤
                                                        │
              ┌─────────────────────────────────────────┘
              ▼
    FlexibleProductEngine::project_ul()
              │
              ├── for each month:
              │     ├── build_cycle_context()    ← rate lookups, Phase 1
              │     ├── for each CycleStep:
              │     │     └── execute_step()     ← mutate state, Phase 2
              │     ├── maturity check
              │     └── termination checks
              │
              └── finalize() → FlexibleProjection
```

## File Map

| File | Lines | Responsibility |
|------|-------|----------------|
| `flexible-engine/src/types.rs` | ~314 | Core enums: CycleStep, DeathBenefitOption, CoiRateConvention, PremiumStrategy |
| `flexible-engine/src/charges.rs` | ~363 | Charge, ExpenseCharges, SurrenderChargeSchedule, calculate_total_charges() |
| `flexible-engine/src/nlg.rs` | ~201 | NLG types: NlgType, ShadowAccountSpec/State, CgBucketSpec/State, NoLapseGuaranteeSpec |
| `flexible-engine/src/loans.rs` | ~72 | PolicyLoanSpec, LoanState, WithdrawalSpec, WithdrawalState |
| `flexible-engine/src/state.rs` | ~261 | PolicyState (all sub-states composed here) |
| `flexible-engine/src/product.rs` | ~278 | UniversalLifeProduct, VariableUniversalLifeProduct |
| `flexible-engine/src/engine_assumptions.rs` | ~170 | FlexibleAssumptions (mortality, lapse, COI, rates, all assumption inputs) |
| `flexible-engine/src/context.rs` | ~96 | CycleContext (per-month working data populated by build_cycle_context) |
| `flexible-engine/src/output.rs` | ~190 | MonthlyPeriod, FlexibleProjection |
| `flexible-engine/src/inner_loop.rs` | ~172 | InnerLoop types, FlexibleProductConfig |
| `flexible-engine/src/engine.rs` | ~1742 | FlexibleProductEngine: execute_step, build_cycle_context, all project_* methods |
| `flexible-engine/src/lib.rs` | ~92 + tests | Re-export hub + test module |
| `flexible-engine/src/product_config.rs` | ~3035 | TOML parsing: config structs, `build()` conversion, validation |
| `flexible-engine/src/fund_bucket.rs` | ~884 | IUL bucket mechanics (index segments, fixed holdings) |
| `flexible-engine/src/batch.rs` | ~647 | Batch processing with affinity grouping |
| `flexible-engine/src/inforce.rs` | ~850 | Inforce data loading |
| `flexible-engine/src/valuation_assumptions.rs` | ~1341 | Per-basis assumption resolution |

## Data Flow: TOML → Runtime

Every product feature follows the same pattern:

1. **TOML config struct** in `product_config.rs` — what the user writes
2. **Runtime spec struct** in `mod.rs` — pre-computed values (e.g., annual rates → monthly)
3. **Field on `UniversalLifeProduct`** — carried through the projection
4. **Wiring in `ProductConfigFile::build()`** — converts config → spec

Example: Policy Loans

```
PolicyLoanConfig (TOML)          PolicyLoanSpec (runtime)
  loan_interest_rate: 0.06   →     loan_interest_rate_monthly: 0.00487
  loan_credited_rate: 0.04   →     loan_credited_rate_monthly: 0.00327
  interest_convention: Advance →   interest_convention: Advance

  Wired in build() at product_config.rs, stored on UniversalLifeProduct.loan_spec
```

## Key Structs

### Product Side (what the product defines)

| Struct | Location | Purpose |
|--------|----------|---------|
| `UniversalLifeProduct` | mod.rs | Runtime product spec (charges, rates, cycle steps, NLG, loans, withdrawals) |
| `NoLapseGuaranteeSpec` | mod.rs | NLG mechanism (premium funding, shadow accounts, CG buckets) |
| `ShadowAccountSpec` | mod.rs | Per-shadow-account charges, COI, credited rates |
| `CgBucketSpec` | mod.rs | 3-bucket CG system (interest rates, charges, COI tables) |
| `PolicyLoanSpec` | mod.rs | Loan interest/credited rates, convention, preferred loan rules |
| `WithdrawalSpec` | mod.rs | Free withdrawal pct, fee, min face, available after year |

### State Side (what evolves during projection)

| Struct | Location | Purpose |
|--------|----------|---------|
| `PolicyState` | mod.rs | Account value, inforce, cumulative premiums, NLG state, loan state, withdrawal state, CG bucket state, shadow states |
| `LoanState` | mod.rs | Loan balance, loaned AV, accrued interest, overloan flag |
| `WithdrawalState` | mod.rs | Free remaining this year, cumulative withdrawals |
| `CgBucketState` | mod.rs | CG1/CG2/CG3 values, anniversary flag |
| `ShadowAccountState` | mod.rs | Shadow AV, consecutive negative months, passing flag |

### Context Side (per-month working data)

| Struct | Location | Purpose |
|--------|----------|---------|
| `CycleContext` | mod.rs | All rate lookups for the month: mortality, lapse, COI, credited rate, expense charges, corridor factor, NLG threshold, shadow COI rates, CG COI rate, loan utilization, withdrawal rate |

### Output Side

| Struct | Location | Purpose |
|--------|----------|---------|
| `MonthlyPeriod` | mod.rs | Per-month output: AV, premium, charges, claims, surrenders, reserves, NLG status, loan transactions, withdrawal amounts, shadow values, maturity benefit |
| `FlexibleProjection` | mod.rs | Complete projection: periods, PVs, NPV, termination reason |

### Assumption Side

| Struct | Location | Purpose |
|--------|----------|---------|
| `FlexibleAssumptions` | mod.rs | Mortality, lapse, COI tables, credited rate, discount rate, projection basis, NLG schedule, shadow COI tables, CG COI tables, loan utilization rate, withdrawal rate, premium strategy |
| `PremiumStrategy` | mod.rs | Level / NlgMinimum / SolveToMaturity |

## Cycle Steps

The engine processes these steps in the order defined by the product's
`cycle_steps` vector. Each step is a variant of the `CycleStep` enum.

| Step | Reads from | Writes to | Key interaction |
|------|-----------|-----------|-----------------|
| `ApplyPremium` | `context.premium_amount` | `state.account_value`, `period.premium` | Adds premium to AV |
| `EvaluateNoLapseGuarantee` | NLG spec, context thresholds/COI | `state.nlg_active`, `period.nlg_active` | Branches: premium funding / shadow / CG buckets |
| `CalculateDeathBenefit` | `state.account_value`, corridor factor | `context.death_benefit` | DB option A/B/C |
| `CalculateNAAR` | `context.death_benefit` | `context.net_amount_at_risk` | Must follow CalculateDeathBenefit |
| `DeductCOI` | `context.net_amount_at_risk`, COI rate | `state.account_value`, `period.coi_charge` | Must follow CalculateNAAR |
| `DeductExpenseCharges` | charge schedule | `state.account_value`, `period.expense_charges` | |
| `DeductSurrenderCharges` | | | Placeholder (partial surrender future) |
| `CreditInterest` | `context.credited_rate` | `state.account_value`, `period.interest_credited` | IUL bucket path when buckets present |
| `ApplyMortality` | `context.mortality_rate` | `state.inforce`, `period.death_claims` | |
| `ApplyLapse` | `context.lapse_rate` | `state.inforce`, `period.surrender_benefits` | **NLG override**: lapse rate = 0 when `state.nlg_active` |
| `ApplyOtherDecrements` | | | Placeholder |
| `MaintainPolicyLoan` | loan spec, utilization rate | `state.loan_state`, `period.loan_*` | Two-pool interest, overloan check |
| `ProcessWithdrawal` | withdrawal spec, rate | `state.account_value`, `period.withdrawal_*` | Free limit, surrender charge on excess |
| `CalculateSurrenderValue` | surrender schedule, loan balance | `state.surrender_value`, `period.surrender_value` | CSV = AV - surrender charge - loans |
| `RecordEndOfPeriod` | | `period.eom_*`, `state.advance_month()` | IUL maturities, bucket processing |

## Standard Cycle Orders

```
UL:   Lapse → Premium → Expenses → DB → NAAR → COI → Interest → Mortality → SV → Record
IUL:  (same as UL; bucket mechanics are in step implementations)
VUL:  Lapse → Premium → Expenses → Interest → DB → NAAR → COI → Mortality → SV → Record
GUL:  Premium → NLG → Expenses → DB → NAAR → COI → Interest → Lapse → Mortality → SV → Record
```

Note: GUL moves Lapse after Interest because the NLG test must run after
premium is applied, and the lapse override depends on the NLG result.

## How To: Add a New Feature

### 1. Add a new charge type or product parameter

**Files to touch:**
1. `product_config.rs` — Add config struct (TOML schema)
2. `product_config.rs` → `ProductConfigFile` — Add optional field
3. `mod.rs` — Add runtime spec struct (pre-computed values)
4. `mod.rs` → `UniversalLifeProduct` — Add field
5. `product_config.rs` → `build()` — Convert config → spec
6. Test: parse TOML, build product, verify spec values

### 2. Add a new cycle step

**Files to touch:**
1. `mod.rs` → `CycleStep` enum — Add variant
2. `product_config.rs` → `CycleStepName` enum — Add variant
3. `product_config.rs` → `From<CycleStepName>` impl — Add mapping
4. `mod.rs` → `execute_step()` — Add match arm with implementation
5. `mod.rs` → `CycleStep::standard_*_cycle()` — Add to relevant cycle orders
6. Test: create product with step in cycle, verify behavior

### 3. Add a new per-month assumption

**Files to touch:**
1. `mod.rs` → `FlexibleAssumptions` — Add field
2. `mod.rs` → `FlexibleAssumptions::new()` — Initialize default
3. `mod.rs` → builder method (e.g., `with_new_assumption()`)
4. `mod.rs` → `CycleContext` — Add field (if needed during step execution)
5. `mod.rs` → `build_cycle_context_impl()` — Populate context field from assumptions
6. `mod.rs` → VUL assumptions copy — Add new field to the struct literal
7. `mod.rs` → `CycleContext` initializer (the `Ok(CycleContext { ... })` block) — Include new field

### 4. Add persistent state (tracked across months)

**Files to touch:**
1. `mod.rs` — Add state struct (e.g., `NewFeatureState`)
2. `mod.rs` → `PolicyState` — Add `Option<NewFeatureState>` field
3. `mod.rs` → `PolicyState::new_ul()` / `with_buckets()` — Initialize to `None`
4. `mod.rs` → `PolicyState::for_inner_loop()` — Clone state
5. `mod.rs` → projection init blocks (search for `enable_nlg` pattern) — Initialize when feature is enabled
6. Test: verify state persists across months

### 5. Add output fields

**Files to touch:**
1. `mod.rs` → `MonthlyPeriod` — Add field with `#[serde(default)]`
2. `mod.rs` → relevant `execute_step` arm — Write to `period.new_field`
3. `mod.rs` → `FlexibleProjection` — Add field if aggregation needed

## Feature Interaction Map

Understanding which features affect each other is critical when modifying
the engine. An arrow (→) means "affects."

```
NLG → ApplyLapse        NLG active overrides lapse rate to 0
NLG → Termination       NLG active suppresses negative-AV lapse
Loans → CreditInterest  Loaned AV earns different rate (adjustment in MaintainPolicyLoan)
Loans → SurrenderValue  CSV reduced by loan balance
Loans → Termination     Overloan triggers lapse
Loans → NLG (CG)        CG bucket NAAR uses total AV including loaned portion
Withdrawals → AV        Reduces account value
Withdrawals → Face      Reduces face proportionally
Withdrawals → Surrender Excess over free amount triggers surrender charge
Maturity → Termination  Stops projection, pays maturity benefit (AV - loans)
PremiumStrategy → Premium  Determines premium amount per period
IUL Buckets → Interest   Bucket-level crediting replaces flat interest
IUL Buckets → Charges    Bucket-level charge deduction (pro-rata or ordered)
```

## Termination Conditions

Checked at the top of each projection loop iteration, in this order:

1. **Negative AV** — `state.account_value < 0.0 && !state.nlg_active`
2. **Overloan** — `state.loan_state.overloan`
3. **Decrements** — `!state.is_inforce()` (inforce dropped below threshold)
4. **Maturity** — `state.attained_age_months >= product.maturity_age * 12` (checked after cycle)

## Projection Methods

| Method | Use case |
|--------|----------|
| `project_ul` | Standard single-policy projection |
| `project_ul_with_reserves` | + inner loop reserves per valuation basis |
| `project_ul_with_overrides` | + per-policy overrides (face, premium) |
| `project_ul_with_reserves_and_overrides` | Both reserves and overrides |
| `project_inner_loop` | Reserve calculation (PV accumulation, no period detail) |
| `project_inner_loop_with_face_amount_recipe_aware` | Reserve with face override (batch/ALM); identity recipes take the fast path |
| `project_vul` | VUL with separate account expense adjustment |

## Quick Reference: Line Numbers

These are approximate — they shift as code is added, but the relative
ordering is stable.

### mod.rs structure (top to bottom)

```
   ~106  CycleStep enum (15 variants)
   ~147  standard_*_cycle() methods (UL, IUL, VUL, GUL)
   ~230  DeathBenefitOption enum
   ~300  CoiRateConvention enum
   ~450  Charge, ChargeBasis, ChargeFrequency
   ~530  calculate_total_charges()
   ~640  SurrenderChargeSchedule
   ~710  PolicyState (AV, inforce, NLG state, loan state, withdrawal state, etc.)
   ~920  NlgType, ShadowAccountSpec, ShadowAccountState
  ~1030  CgBucketSpec, CgBucketState
  ~1103  WithdrawalSpec, WithdrawalState
  ~1125  PolicyLoanSpec, LoanState
  ~1160  NoLapseGuaranteeSpec
  ~1215  UniversalLifeProduct
  ~1350  VariableUniversalLifeProduct
  ~1480  PremiumStrategy enum
  ~1520  FlexibleAssumptions
  ~1700  CycleContext
  ~1780  MonthlyPeriod
  ~1878  FlexibleProjection
  ~2000  FlexibleProductEngine + config
  ~2235  build_cycle_context_impl()
  ~2444  execute_step() — all 15 match arms
  ~2960  project_ul()
  ~3155  project_inner_loop()
  ~3340  project_ul_with_reserves()
  ~3475  project_ul_with_overrides()
  ~3595  project_ul_with_reserves_and_overrides()
  ~3730  project_vul()
  ~3900  #[cfg(test)] mod tests
```

### product_config.rs structure (top to bottom)

```
   ~107  ProductConfigFile (top-level TOML document)
   ~170  NlgTestFrequency, NlgTypeConfig, ShadowAccountConfig, CgBucketConfig
   ~347  NoLapseGuaranteeConfig
   ~400  LoanInterestConvention, PolicyLoanConfig
   ~450  WithdrawalConfig
   ~480  ProductConfig (core product fields)
   ~550  RateTableMapping, TableBasis
   ~620  ConstraintsConfig
   ~700  ChargeConfig, SurrenderScheduleConfig
   ~780  ValuationBasisConfig, ReserveFormula, PremiumTreatment
   ~882  CycleStepName enum + From impl
  ~1000  ProductConfigFile::build() — main conversion method
  ~1250  ProductConfigFile::build_with_registry()
```
