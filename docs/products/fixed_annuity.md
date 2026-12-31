# Fixed deferred annuity

## What it is

A single-premium fixed deferred annuity: a multi-year guaranteed annuity
(MYGA). The premium goes to a general-account fund. The fund is credited a
rate locked at issue for a guarantee period, then the company's current rate,
never below a guaranteed minimum.

- **Withdrawals:** a free allowance each year, with a surrender charge on
  anything above it.
- **The floor:** the Model #805 minimum guaranteed surrender value (MGSV)
  floors the surrender value and the death benefit.
- **Spec:** `spec/fixed-annuity` (#287–#290), ADR-005 phase 4.
- **Reference cell:** lifelib's `MYGA_US_S`
  ([lifelib_myga_us_s.md](lifelib_myga_us_s.md)).

It is **accumulation only**:
- no MVA;
- no rollover into a new guarantee period;
- no flexible premium;
- no riders;
- no reserve beyond the account value.

## Where it lives

- **The family.** `DeferredAnnuityFamily` in
  `actuarial-math/src/policy_month/deferred_annuity.rs`, the variable
  annuity's family generalised ([variable_annuity.md](variable_annuity.md)).
  - One month body serves both products. Crediting is the one step that
    differs, and the declaration chooses it at run time.
  - The VA's is `Crediting::SeparateAccount`. The fixed annuity's is
    `Crediting::Declared`.
  - No driver change, and the VA is bit-identical.
- **The declaration.**
  - `[products.<CODE>]` with `kind = "fixed_annuity"`, read by
    `actuarial-math/src/annuity/fixed_template.rs` (`FixedAnnuityTemplate`).
  - The refusals run when the mapping file loads, because the driver's
    month-1 validation never fires for an in-force contract.
- **The block.**
  - The product is `BlockProduct::DeferredAnnuity`, holding a
    `DeferredAnnuityTemplate::Fixed`, and its state is
    `ContractState::DeferredAnnuity`.
  - `credits_interest()` is true, so the product is given the block's
    credited rate.
  - The liability is reported as `Σ account value × in force` under
    `account_value`, as the VA's is.

## The month, in order

1. **The consideration** arrives in month 1. It opens the account and the
   MGSV, which opens at 87.5% of it (`MGSV_PREMIUM_SHARE`).
2. **The free-withdrawal counters** reset at month 1 and each anniversary:
   - the base is the account value;
   - the year's allowance is `free_withdrawal_pct × base`.
3. **The elective withdrawal** is `utilization × allowance remaining`, capped at
   the account value.
   - The year's surrender charge applies to the excess over the allowance.
   - The withdrawal comes off the MGSV gross, and the MGSV never goes below
     zero.
4. **Crediting.**
   - **Through the guarantee period** (to month `12 × guarantee_years`), the
     rate locked at issue applies.
   - **After it**, the block's credited rate for the product applies, from its
     credited-rate strategy.
   - Either way the rate is floored at the GMIR, and both are monthly
     equivalents of annual rates.
5. **The MGSV rolls** at the nonforfeiture rate.
6. **Benefits:**
   - the death benefit is `max(AV, MGSV)` (DQ-2);
   - the surrender value is `max(AV − charge × (AV − allowance remaining),
     MGSV)`;
   - then mortality and lapse decrement the month, as for every family on
     the driver.
7. **Exhaustion.** An account emptied by withdrawals while the MGSV is above
   zero pays the MGSV to the month's survivors and retires the contract
   (`Ending::Matures`, posted as the period's `maturity_benefit`). With
   nothing owed, it expires.

Every flow is an expected amount: in force × the contractual amount.

## Declaration

```toml
[products.MYGA_US_S]
kind = "fixed_annuity"
inforce_types = ["FixedAnnuity"]

[products.MYGA_US_S.params]
declared_rate = 0.0445           # locked at issue for the guarantee period
gmir = 0.0025                    # the guaranteed minimum interest rate
guarantee_years = 5
nonforfeiture_rate = 0.028       # the MGSV's rate
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05]   # by policy year; 0 beyond
free_withdrawal_pct = 0.10       # default 0.10

[products.MYGA_US_S.accounts]    # the fixed annuity's own, AA = 40
policy_liability = "40214011"
# ...

[[products.MYGA_US_S.valuation_bases]]
name = "best_estimate"
assumption_set = "myga_us_s_best_estimate"
```

**Refused at load, naming the product and the term:**
- a negative or non-finite rate, GMIR or nonforfeiture rate;
- a zero or fractional guarantee period;
- a surrender charge outside `[0, 1)`, or a free-withdrawal percentage outside
  `[0, 1]`;
- a missing term;
- any of the VA's keys (`me_rate`, `admin_rate`, `gmdb`, `glwb`,
  `investment_option`, `allocation`, `rebalancing`). A fixed annuity declares
  no contract charge, rider or separate account.

## The rate after the guarantee period

The block's credited-rate strategy sets the rate, as it does for UL and ISWL.
Configure it under `credited_rate_strategies`, keyed by the product's block.

**It must be stated** (T-303, ruled 2026-11-12). A block holding a fixed
annuity with neither a `credited_rate_strategies` entry nor the global
`credited_rate_override` is refused at load, naming the block and the product.
Other blocks still fall back to `PriorMonthEarned`. The shipped ledger case and
the stress run state `prior_month_earned` for each fixed-annuity block.

## New business and in force

**New business.** The account opens empty on the product's terms, and the
consideration (`annual_premium`, which must be stated) arrives in month 1.

**In force** (D-6, D-7, D-8):
- **The account value** is the policy's `FixedAccount` buckets in
  `buckets_file`. A `SeparateAccount` bucket on a fixed annuity is refused.
- **The locked rate and the guarantee's end** are the row's
  (`fa_locked_rate`, `fa_guarantee_end`), stated together, or the product's.
  So is the nonforfeiture rate (`nonforfeiture_rate`).
- **The MGSV is built by the model, not read from the extract.**
  `mgsv_after` takes the premium and each withdrawal in its own policy month,
  from `withdrawals_file` (`policy_id, date, amount`, opt-in). It uses the
  month's own three steps, so the floor in force is the floor the month would
  have built.
  - A withdrawal dated before issue or after the valuation date is refused.
  - So is one for a policy that is not a fixed annuity in the run.
- **The counters** open on the account value, as the VA's do.
- **The admin check.** `admin_mgsv` and `admin_csv` are optional columns, read
  only to check the model.
  - The tolerance is a cent per year since issue, at least a cent (DQ-3).
  - A difference beyond it is an `AdminValueMismatch` warning, a loading event
    and a log line, each naming the policy, the column and both values. The
    model's value stands.
  - The CSV check opens the free allowance on the account value, which the
    extract does not carry, so a CSV mismatch can point at the counters as
    well as the floor.
- **The clock** is the in-force clock UL, the VA and ISWL use
  (`initial_aging`, T-311). A valuation date on a monthiversary opens the
  projection on that month's index, and the MGSV is built over the months
  before it. Kept as is by ruling (2026-11-12): it is shared, and changing it
  would move every in-force ledger case.

## Ledger

Every item that moves the fund has its own account in `AA = 40`, none shared
with the VA (DQ-1):

| Item | Account |
|---|---|
| the account value (`policy_liability`) | `40214011` |
| the single consideration | `40411011` |
| interest credited | `40517546` |
| partial withdrawals | `40516535` |
| the surrender charge on a withdrawal's excess | `40417546` |
| the account value released at death and surrender | `40514051` |
| death benefits | `40516026` |
| surrender benefits, and the MGSV paid at exhaustion | `40516536` |
| memo: account value in force | `40614011` |
| memo: insurance, surrender value, lives in force | `40616021`, `40616531`, `40619501` |

**The floor in the ledger.** Where the floor binds, the benefit exceeds the
account value released, and the difference is P&L through the same pair.

**The memos** are the fixed annuity's own (2026-11-12), as every product's
are, none on UL's `30616020` / `30616530` / `30619500`.

**The migrations.** `20261110000000` (the accounts) and `20261112000000` (the
memos) are applied to the books of record.

**The ledger-gate case** is `data/sample_runs/golden_fa_run.json`, the
thirteenth.

## Speed

On the reference Linux workstation, 100K new-business `MYGA_US_S` contracts over 360 months
(`data/sample_runs/fa_stress_run.json`) run in 36.4 s median, at 490–497 MB
peak. This is recorded as a baseline for FIA, not a gate.

## Out, by decision

- **The MVA** (Q-4). It needs the scenario's reference rate at the residual
  term, and is a follow-up shared with FIA.
- **Rollover and a new guarantee period** (Q-3). The rate renews at the
  block's, floored at the GMIR.
- **Flexible premium** (Q-2).
- **Riders.** They are refused until a product needs one.
- **CARVM** (Q-8). It is its own spec.
- **The nonforfeiture rate's redetermination** under the Model law. The rate
  is a contract term.
