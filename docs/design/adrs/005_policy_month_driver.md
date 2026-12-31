# ADR-005: One policy-month driver, product families behind it

**Status:** Accepted (design; implemented by `spec/policy-month-driver`)
**Date:** 2026-10-08
**Supersedes:** `spec/fixed-products-in-blocks` D-1's reason for not sharing a
month ("four operations need no step vocabulary"). D-1's placement — the fixed
month lives in `actuarial-math` — stands.
**Related:** ADR-002 (purity invariants, which the driver inherits), ADR-004
(the placement rule, which puts the driver in `actuarial-math`). UL's place is
kept open by issue [#226](https://github.com/rips-rs/rips/issues/226), since
settled: UL shares the conventions as a kernel and keeps its own month loop
(see below; amended 2026-11-09).

## Context

Three engines step a policy one month: the UL `CycleStep` cycle
(`flexible-engine`), the fixed step for term and WL, and the deferred-annuity
step (both `actuarial-math`). The block joins them on the outside — one
`BlockProduct` enum, one `MonthlyPeriod` — but each wrote the inside of the
month again. The monthly decrement `1 − (1 − q)^(1/12)` is stated in five
places, the in-force floor in three, the mortality lookup in two. They agree
because each copy was written to match the others.

The next products are excess-interest ISWL, then par WL, then more annuities.
ISWL and par WL are a guaranteed cash-value schedule with an accumulation on
top (excess interest, dividends, paid-up additions, loans). They need parts of
the fixed step *and* parts only the UL cycle has. A fourth and fifth separate
month would multiply the duplication.

## Decision

**One driver owns the month every product has. A product family owns its
contract mechanics. Components are shared between families, not steps.**

- The **driver** (`actuarial-math/src/policy_month/`) owns the clock (policy
  month, attained age, anniversary, issue year), the premium-due rule, the
  monthly conversion, the decrement order (deaths on the start-of-month
  in-force, then lapses among the survivors of death), maturity and
  retirement, and the in-force floor. Each is stated once.
- A **family** implements a small trait with associated types: its own state,
  its own monthly inputs from the ALM, its own extra flows. It tells the driver
  the month's death benefit, surrender value, annual lapse rate and whether the
  contract ends. It cannot change the conversion or the decrement order.
  Families: schedule-based (term, WL, ISWL, par WL), account-based (deferred
  annuities), payout.
- **Components** (guaranteed cash-value schedule, accumulation fund,
  paid-up-additions layer, policy loans) are built in the phase that first
  needs them, and used by any family that needs them.
- Dispatch is **static** (generics, not `dyn`): each family compiles to its own
  step, and term and WL carry `()` for everything they do not have.

The block keeps its `BlockProduct` enum (`fixed-products-in-blocks` D-3). The
trait is the month's view of a contract; the enum is the block's view of a
product. Both are needed and they do not overlap.

### Order of adoption

1. The driver and the schedule-based family; term and WL move onto it,
   proven against the annual engine and bit-for-bit against the old step, which
   is then deleted.
2. Excess-interest ISWL. *Done 2026-11-03* (`spec/iswl`): the fund
   component, the ISWL family, its block arm and its accounts. The driver
   changed once, to pass the family the month's premium terms. A family's
   state lives on `PolicyStateEntry` as `ContractState`, as
   `spec/policy-month-driver` D-4 proposed.
3. Par WL. *Done 2026-11-06* (`spec/par-wl`): the dividend and deposit
   components, the par WL family, its block arm, the block's calendar-year
   scale book and its accounts. The driver changed once more, opt-in: a
   family with `SEES_MORTALITY` is passed the year's mortality rate.
   Policy loans, the gap below, followed. *Done 2026-11-06*
   (`spec/policy-loans`): the loan component and the `Loaned<F>` adaptor,
   which wraps any whole-life family through its `Collateral` hooks, with no
   driver change. An overloan ends the contract through the existing
   `Expires`.
4. The VA moves onto the driver; FA, FIA and RILA are built on its family.
   *Done 2026-11-10* (`spec/va-driver`): `VaFamily` in `policy_month/va.rs`,
   bit-identical to the old step, with no driver change. The consideration
   is the premium in mode 1, payable in policy year 1. Exhaustion is
   `Ending::Expires`. The block steps it, and its state is
   `ContractState::Va`. `DeferredAnnuityEngine`, its step and `VaCarry`
   are removed. The 100K-contract VA run is +1.4% on the reference Linux workstation.
   *FA done 2026-11-10* (`spec/fixed-annuity`). It is the first product built
   on the VA's family, which is renamed for it: `DeferredAnnuityFamily` in
   `policy_month/deferred_annuity.rs`, with its state in
   `ContractState::DeferredAnnuity`.
   - **Crediting is the one step that varies.** It is read from the
     declaration at run time, not from a type parameter or a flag:
     `Crediting::SeparateAccount` for the VA, `Crediting::Declared` (a rate
     locked for the guarantee period, then the block's, floored at the GMIR)
     for FA. The family's inputs are the block's monthly rate, which the VA
     ignores.
   - **The MGSV is an optional floor on the spec.** It floors the surrender
     value and the death benefit. An account emptied while the floor is above
     zero pays it through the existing `Ending::Matures`.
   - **No driver change**, and the VA is bit-identical.
   - **FIA and RILA** (amended 2026-12-04, audit item C12): RILA / NAIC ILVA
     (`spec/rila`) is built on `DeferredAnnuityFamily` (`Crediting::IndexLinked`
     and `CreditState::IndexLinked`) so blocks, `ContractState::DeferredAnnuity`,
     and the policy-month driver stay unified. However, RILA's index-term
     crediting, optional AG 54 Hypothetical Portfolio interim value, mid-term
     proportional scaling, and term-end accumulator resets differ in step order
     from monthly VA/FA crediting, so its contract-month body lives in its own
     dedicated submodule `actuarial-math/src/policy_month/rila.rs`
     (`DeferredAnnuityFamily::step_index_linked`) dispatched at the top of
     `contract_month`. VA and FA share the main `deferred_annuity.rs` body with
     factored rider-growth, rider-fee, and maturity-settlement helpers. FIA will
     follow the same submodule pattern if its segment mechanics diverge from
     monthly crediting.
5. Payout annuities.

Each phase after the first has its own spec.

### UL shares the conventions as a kernel (#226, amended 2026-11-09)

UL keeps its own month loop: `march()` for every path, and the block's
`run_cycle_with_context`. What it shares with the driver is the **kernel**,
the conventions in `policy_month::conventions`:

- `monthly_rate` and `annual_lapse`, the rate conversion and lookup;
- `INFORCE_FLOOR`;
- `decrement(inforce, rate) -> (count, survivors)`, the arithmetic of every
  decrement. The driver's `step_month` and UL's `ApplyLapse` /
  `ApplyMortality` both take their counts from it.

UL's order is fixed too. A product's `cycle_steps` must be one of four
**named cycles** (`flexible_engine::cycle::NamedCycle`), each with two
options, or the load refuses it. So the order of operations is not left to a
TOML, the concern in reason 3 below.

[`spec/ul-driver`](../../../spec/ul-driver/) first moved UL onto the driver
as a family (S-0 … S-4), proven bit-identical to the cycle on every path.
That showed what the driver owned for UL:
- **Owned:** the decrement order and counts.
- **Handed back to UL:** its rates (`ContractMonth.mortality_rate`,
  `STATES_LAPSE`), its in-force floor (`RETIRES_AT_FLOOR`), its premium and
  its clock.

That layer cost +4.4% on the stress run, and the trait was gaining a flag for
each thing handed back. Amendment A (D-15) replaced it with the kernel. The
UL family and those flags were removed. The driver is its pre-#226 self plus
the rate memo (spec/ul-driver D-5) and the decrement primitive.

The work kept from the family stages:
- the named cycles;
- one body per step (`flexible-engine/src/steps.rs`);
- an overloan surrender fix found on the way (#275).

The VA moved in phase 4 above, as a family with no VA-only flag, and FA is
built on it with none either.

## Why not one configurable step list for every product

This is the obvious generalisation — the UL cycle's design, extended — and it
was rejected for four reasons:

1. **The state becomes the union of every product.** UL's `PolicyState` already
   has 59 public fields. Adding schedules, PUA layers, dividend accumulations,
   annuity riders and payout schedules makes every step responsible for being
   correct in the presence of every other product's fields.
2. **A change for one product can move another's numbers silently.** With
   separate families, a par WL fix cannot change a UL result. With shared steps,
   nothing fails when it does.
3. **The order of operations is actuarial content.** UL is premium → COI →
   credit; the VA is withdrawal → growth → fee → death benefit; par WL declares
   the dividend at the anniversary and then applies the option. A step list in a
   TOML file lets someone configure an order that runs and is wrong.
4. **The cycle is on the hot path.** Inner-loop reserves re-run it for every
   firing. A general pipeline that asks "does this product have X?" at every
   step charges that cost to every product.

## Consequences

- **The conventions have one home.** After phase 1 each is stated once in
  `actuarial-math`; the VA imports them in phase 1 with byte-identical output.
  UL uses them as the kernel (#226, above), the decrement primitive included.
- **A family's state needs a home in the block.** The VA's precedent —
  `va: Option<VaCarry>` on UL's `PolicyState` — was the union problem one
  field at a time. Phase 2 put each family's state in `ContractState` on
  `PolicyStateEntry`, and phase 4 moved the VA's there and removed `VaCarry`.
- **Gaps found on paper.** ISWL and par WL need a net single premium per unit
  to buy additions, and par WL needs policy loans; neither existed in
  `actuarial-math`. Both now do: the dividend and deposit components
  (phase 3) and the loan component (`spec/policy-loans`). A payout certain period pays whether or not the annuitant
  lives, which the family must express through its own state or its death
  benefit. Each is a decision for its phase.

## What this ADR does not do

- It does not change any convention. DEC-1 … DEC-5 of
  `spec/fixed-products-in-blocks` are moved, not altered.
- It does not touch reserves, the GPU kernels or the asset side's interest
  conversions.
- It does not add a product, a TOML format or an account.

## Cross-references

- `spec/policy-month-driver/` — scope, requirements, design, tasks
- `spec/fixed-products-in-blocks/design.md` — D-1 … D-5, DEC-1 … DEC-5
- ADR-002, ADR-004
- `spec/ul-driver/` — UL: the family stages and Amendment A, the kernel
- `spec/va-driver/` — the VA as a family (phase 4)
- `spec/fixed-annuity/` — FA on the generalised deferred-annuity family (phase 4)
- Issue #226 — revisiting UL (closed by `spec/ul-driver`)
