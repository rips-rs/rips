# GAAP (ASC 944) Findings for the Projection Ledger

Reference findings from the FASB codification, read against what the
projection computes. This is a record of what GAAP requires and where RIPS
stands against it, not a conformance record like
[statutory_accounting.md](statutory_accounting.md) and not a work item. The
design rule these findings motivated — the projection emits primitives, the
rules construct the presentation — and the pipeline that now implements it are
in [projection_to_ledger.md](projection_to_ledger.md). Read that first if you
are about to change how a value reaches the ledger.

Paragraph references are to ASC 944 as amended by ASU 2018-12 (LDTI).

## Worked example: the GAAP universal-life income statement

This is the cleanest test of the principle, because GAAP needs almost exactly
the values statutory discards.

Revenue, **ASC 944-605-25-5**: premiums collected on universal life-type
contracts "shall not be reported as revenue"; revenue is "amounts assessed
against policyholders … in the period that the amounts are assessed."

Expenses, **ASC 944-20-45-2**, with **944-20-45-1** first excluding returns of
policyholder balances from expense altogether:

> a. Benefit claims in excess of the related policyholder balances
> b. Expenses of contract administration
> c. Interest accrued to policyholders
> d. Amortization of capitalized acquisition costs

Five lines. Against them, as of 2026-09-14:

| GAAP line | Projection computes | Reaches the ledger |
|---|---|---|
| Revenue — COI assessed | `coi_charge` | yes, `30417541` |
| Revenue — expense charges assessed | `expense_charges` | yes, `30417542` |
| Revenue — uncollectable charges collected by a later premium | `uncollectable_charges_collected` | yes, `30417545` |
| Revenue — surrender charges | `withdrawal_surrender_charge` | suspense (`unassigned`) |
| Deferral of front-end/service fees (605-25-6, 605-25-7) | `premium_load`, carried as a subset of `expense_charges` | no — only inside the charge |
| (a) claims in excess of policyholder balance | `death_claims` and `av_released_at_death` | both, separately: `30516020` and `30514050` (`sub_account = av_death`), so (a) is derivable by subtraction |
| (b) contract administration expense | block overhead and `maintenance_expense` | yes, `00518500` and `30518500` |
| (c) interest accrued to policyholders | `interest_credited` | yes, `30517540` |
| (d) DAC amortization | — | no; `00513000` exists, nothing computes an amortization |

Two observations from the original reading still hold.

**The decompositions were already computed and then discarded.** The engine
computed the account-value release beside the claim and the premium load inside
the charge; the ledger took totals. The first split now reaches the ledger. The
second does not.

**One defect blocked both bases, in opposite directions.** `expenses_paid`
conflated per-policy deductions with company overhead. Statutory needs the
overhead alone — the deduction is neither revenue nor benefit (SSAP 51R). GAAP
needs both, as *different* items — the deduction is revenue under 944-605-25-5,
the overhead is expense (b) under 944-20-45-2. Splitting that aggregate was
statutory gap 2, closed 2026-09-12 and 2026-09-14; the history is in the
statutory change log.

## Worked example: expenses

Expenses are the messiest item in the ledger, because the split that matters is
not the one the ledger originally made, and the two bases want the same money
divided along different lines.

### The taxonomy

Take a company spending **100**, of which **10** is overhead not attributable to
insurance operations.

**Statutory** sees **100**, expensed as incurred (SSAP 71 ¶2), and mostly does
not care about the split — statutory reporting is a legal-entity view.

**GAAP** divides the same 100 three ways:

| Portion | Treatment |
|---|---|
| The **10** of overhead | Period cost, recognised when incurred. Explicitly excluded from the liability for future policy benefits. |
| The capitalizable part of the **90** — acquisition costs meeting 944-30-25-1A | Capitalized to DAC, amortized on a constant level basis ([below](#deferred-acquisition-costs-under-ldti)) |
| The rest of the **90** — routine policy maintenance | Period cost, recognised when incurred |

Overhead can be *allocated* to blocks for management reporting, and often is,
but the allocation is analysis rather than accounting: in the end it is summed.

The **first-year versus renewal** split is carried in the GAAP ledger almost
without exception, because it is what separates the acquisition-cost population
(where the DAC question is asked) from the maintenance population (where it
is not).

### What goes in the liability, post-LDTI

The intuition that directly attributable expense can ride inside the reserve is
the FAS 60 position, and **ASU 2018-12 narrowed it**. Per **944-40-30-15**,
expense assumptions in the liability for future policy benefits are

> based on estimates of expected **nonlevel** costs, such as termination or
> settlement costs, and costs after the premium-paying period … However, expense
> assumptions **shall not include acquisition costs or any costs that are
> required to be charged to expense as incurred**, such as those relating to
> investments, general administration, policy maintenance costs, product
> development, market research, and general overhead.

So only *nonlevel* costs reach the liability. Level maintenance cost does not —
**944-30-25-8** names general administration, policy maintenance, product
development, market research and general overhead as "period costs that shall be
recognized when incurred." For universal life-type contracts the point is
sharper still. Under **944-40-30-16** the liability is the sum of the
policyholder balance, amounts assessed for services to be performed in future
periods (the unearned revenue of 944-605-25-6), amounts previously assessed that
are refundable on termination, and any premium deficiency. **No expense
assumption appears anywhere in it** — there is no expense loading in the UL
liability to argue about.

This is why DAC exists. Acquisition cost is incurred at issue, is genuinely
attributable, and cannot go into the liability — so without capitalization the
first year absorbs it whole.

### How it should project

Unit-cost the **90** and let it run off with the in-force census — say
0.50 per policy per month, inflating, with a first-year loading. The **10**
never enters that unit cost. It is a block- or entity-level amount that rides
alongside the per-policy projection and is summed, not attributed.

The distinction is structural, not presentational: a per-policy cost falls as
policies terminate, and overhead does not.

### Drivers, inflation, and the overhead schedule

Expense modelling is a subject in its own right, with a substantial actuarial
literature behind it. The mechanics systems converge on are narrow enough to
state, though.

**Attributable expense runs off observable values.** A row is an amount, a
driver and a duration band: per policy, per thousand of face, percent of account
value, percent of cash value, percent of premium, per claim, per surrender, a
percent of prior-period reserve. The driver is what makes the expense project —
it falls as the census falls, without a separate run-off assumption.

**Inflation applies to the dollar-quantity rows only.** A per-policy cost
inflates; a percent-of-account-value cost does not, because its driver already
grows. Inflating both double-counts.

**The first-year / renewal bifurcation is what makes DAC computable.** It is not
presentation. A new-business DAC assumption needs the acquisition-year cost
separated from the maintenance cost, because only the former is a candidate for
capitalization. Systems generally carry it as a duration band on the row rather
than as two separate assumption sets.

**Overhead is the one thing that must *not* have a driver.** That is the test
for whether a cost is really overhead: if it can be tied to an aggregate policy
value, it belongs at the policy level and is not overhead. What overhead does
need is a **time profile** — a company that intends to take its overhead down
over five years has to be able to say so, and a single static amount cannot
express it.

### What RIPS has

| Piece | State |
|---|---|
| The **10** (overhead) | **Modelled, but static.** `BlockAdjustments::expense_adjustments` — documented as covering costs "that cannot be meaningfully attributed to individual policies," which is exactly the right concept and correctly driver-free. It is a flat monthly amount with no time profile. Posts to `00518500`. |
| The **90** (attributable) | **Projected since 2026-09-12** (`spec/projected-company-expenses`), split acquisition/maintenance on `MonthlyPeriod` and `BlockCashFlows`, persisted to ClickHouse, and **spent** since 2026-09-14 (`net_cash_flow` subtracts it). `maintenance_expense` posts to `30518500`; `acquisition_expense` is `unassigned` — capitalise to DAC or expense is a treatment decision not yet made. |
| `MonthlyPeriod.expense_charges` | **Not an expense.** It is the charge *deducted from the account value* — GAAP revenue under 944-605-25-5, and neither revenue nor benefit under statutory. Posts to `30417542` against the account value. |

The two unconsumed models are worth naming, because the shape is nearly right
and the gap is wiring rather than design:

- **`ExpensesConfig` / `ExpenseItem`** (assumption bundles) already carries
  `basis` across fourteen variants including `PerPolicy`, `PerThousand` and
  `PercentOfFirstYearPremium`; `timing` including `AtIssue`; a `deferrable` flag
  for DAC eligibility; `inflates`; and a `year_range` for duration banding.
  That is the first-year/renewal split and the DAC-eligible subset, already
  designed.
- **`ResolvedExpenses`** (valuation assumptions) resolves those rows onto
  `ResolvedAssumptions.expenses`. A four-scalar `ProjectedExpensesConfig` once
  sat beside it with no downstream reader; `spec/reserve-expenses` deleted it
  and gave the rows the reserve as their second reader.

Against the mechanics above, the bundle model is closer than its unused status
suggests:

- **Drivers** — present for policy count (`PerPolicy`), face (`PerThousand`),
  account value (`PercentOfAV`), net amount at risk (`PerNAR`,
  `PercentOfNAR`), premium in five variants, claims and surrenders. **Absent:
  cash value and prior-period reserve.** Those are the two standard drivers with
  no representation.
- **Inflation** — `InflationConfig` supports `Flat`, `Vector` (with a frequency)
  and `Scenario`, the last resolving an index from the scenario generator and
  defaulting to CPI. Validation rule V-07 restricts `inflates` to dollar-basis
  rows, so percent-basis rows cannot double-count against their own driver.
  This is the most complete part of the model.
- **First-year / renewal** — `year_range` bands a row by duration,
  `ExpenseTiming::AtIssue` marks issue-time costs, and
  `PercentOfFirstYearPremium` exists as its own basis. The bifurcation is
  expressible.
- **Overhead time profile** — not expressible. `ExpenseAdjustment` is
  `{ name, amount }`. Note that `ReserveAdjustment`, declared immediately
  below it in the same file, already carries
  `schedule: Vec<ScheduleEntry>` — `(month, amount)` pairs, linearly
  interpolated between entries, held flat beyond the last. The mechanism for a
  declining overhead profile exists nine lines below it, applied to reserves.

### What was measured when the 90 arrived

On a 500k / 5,000-premium UL contract over ten years with the shipped
`standard_expenses` component, the policy charges that had been draining the
portfolio were **37.4% of premium** (18,515.60) against a projected company
expense of **7.7%** (3,807.27) — the proxy was **4.9× the thing it stood for**.
Some of that gap is real: a premium load and a per-unit charge recover expense
*and* margin *and* profit, so charges above cost are expected. The magnitude is
why swapping the march from the charge to the expense was not a rounding
change.

The acquisition half measured **zero**, and that is a finding rather than a
defect: the shipped component uses the scalar shape, which cannot express
`deferrable`, so it has no acquisition row. **A company expense assumption that
cannot spike at issue has nothing for DAC to defer** — which is why the row
shape exists and why a product wanting a DAC answer has to state its rows.

## Deferred acquisition costs under LDTI

DAC is the one GAAP line needing a model rather than an emission, and ASU
2018-12 made that model far simpler than the estimated-gross-profits machinery
it replaced. **944-30-35-4 through -35-10 are superseded in full.**

**944-30-35-3A** — capitalized acquisition costs are charged to expense "on a
constant level basis — either on an individual contract basis or on a grouped
contract basis — over the expected term of the related contract(s)": individual
contracts straight-line; grouped contracts "on a constant-level basis that
approximates straight-line amortization on an individual contract basis," with
contracts "grouped consistent with the grouping used in estimating the liability
for future policy benefits." And decisively:

> The resulting amortization amount shall not be a function of revenue or profit
> emergence.

**944-30-35-3B** — the balance is reduced for actual experience in excess of
expected (unexpected terminations); changes in future estimates are recognised
over the remaining term as a revision of future amortization.

**944-30-35-3C** — **no interest accrues** on the unamortized balance.

### The basis to use, when it is built

Amortize in proportion to **face amount in force**, on the affinity block as the
group. Face in force is a constant-level driver in the sense 35-3A(b) intends —
for a group homogeneous in face it approximates per-contract straight-line — and
it is a census quantity, not a revenue or profit one, which is what 35-3A
requires.

Three properties fall out that are worth noting because they remove work:

- **35-3B is satisfied structurally.** Amortizing on face *in force* means the
  balance already tracks actual decrements; there is no separate true-up for
  unexpected terminations, because the driver is the surviving census.
- **35-3C is satisfied by omission** — no interest accrual to build.
- The driver is `bom_inforce × face_amount`, both of which the projection
  already carries per policy-month — and face in force now posts as the memo
  account `30616020`, so the driver is visible in the ledger.

What is genuinely absent is the **capitalization** side: which costs are
deferrable. `CommissionsConfig` in the assumption bundles already carries a
`deferrable` flag per row, and nothing acts on it — `rips-engine inspect`
surfaces it to the data catalog for display, and no calculation consumes it. No
path emits a commission cash flow at all, on either basis — statutory needs it
expensed as incurred (SSAP 71 ¶2) and GAAP needs the deferrable subset
capitalized. `00515500` Commission Expense and `00513000` DAC Amortization
exist in the chart and receive nothing. A second case of one missing emission
blocking two bases.
