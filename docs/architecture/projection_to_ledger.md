# From Projection to Ledger

How a value the projection computes becomes a posting in the ledger, and the
design rule that shapes the path: **the projection emits primitives; the rules
construct the presentation.** This is the functional description of the
pipeline built under `spec/transaction-account-mapping/` and refined through
2026-09-14. The accounts themselves are in
[chart_of_accounts.md](chart_of_accounts.md); what the statutory basis requires
of each posting is in [statutory_accounting.md](statutory_accounting.md); the
GAAP findings that motivated several of the items are in
[value_capture.md](value_capture.md).

## The principle

An accounting basis is a set of rules for classifying and combining values. It
is not a different projection. The same contract-month produces one set of
facts — a premium was paid, a cost of insurance was deducted, interest was
credited, a death benefit was paid against an account value — and statutory,
GAAP and tax each read those facts differently. Statutory calls the premium
revenue; GAAP calls it a deposit. Neither is a different model of the contract.

So the engine does not decide what a value *means*. It emits the value, with
enough provenance that a downstream rule can decide. An engine that emits only
what one basis needs has hard-coded that basis, and a second basis becomes an
engine change instead of a rule change.

Three properties follow, in the order they are most often missed:

1. **Decomposable, not just total.** A rule can sum components; it can never
   recover them from a total. Where the engine already computes a split —
   `av_released_at_death` beside `death_claims`, first-year beside renewal
   premium — the ledger receives the parts.
2. **Provenanced.** Each posting carries who produced it and what kind of thing
   it is, on separate axes.
3. **Addressable.** A stable name, so an item can be referenced by a mapping, a
   test, or a report.

## The pipeline

```
MonthlyPeriod (per policy-month, ~40 money-bearing fields)
  │  every field is a ProjectionItem or is in EXCLUDED_FIELDS with a reason
  ▼
ProjectionItem  — name, direction, source field, default counterpart
  │  aggregated per block-month onto BlockCashFlows (every item survives)
  ▼
config/product_mappings.toml
  │  [[items]] default account → [products.<CODE>.accounts] override
  │  counterpart: stated on the mapping → the item's own → cash
  ▼
GeneratedTransaction / GeneratedJournalEntry
  │  account, debit/credit, sub_account, emitter_kind, emitter_id
  ▼
ClickHouse projection_transactions  →  v_run_account_monthly roll-up
  │
  ▼
Portal: /runs/{id}/ledger (trial balance), /runs/{id}/ledger/{account}
```

### The item inventory is total

`ProjectionItem` (`actuarial-math/src/product/projection_item.rs`) is the
vocabulary of money-bearing quantities. It is **total over `MonthlyPeriod`**:
every field is either an item or listed in `EXCLUDED_FIELDS` with the reason it
is not a flow (a rate, a balance, an exposure, a count). A field added without
that decision fails `every_monthly_period_field_is_classified` rather than
vanishing at the ledger boundary.

Two items may **partition** one field. `first_year_premium` and
`renewal_premium` both read `premium`, split on policy month, and
`items_sharing_a_field_partition_it` checks that the parts sum to the field
exactly. That is a stricter guarantee than one item per field, not a weaker
one. Partitions exist for the case where the account depends on something a
static mapping cannot see — duration is the example — and the split has to
happen before policies of different durations are summed.

### The mapping decides the account; the item decides the counterpart

**Which account an item posts to is data.** It lives in
`config/product_mappings.toml`:

- `[[items]]` holds each item's product-neutral default. Since 2026-09-14 this
  section **drives posting**; before that it was validated at load and never
  read, so two declarations of the same fact diverged in silence.
- `[products.<CODE>.accounts]` overrides an item for one product. A product
  section keys by *category* (`DeathClaim`) while `[[items]]` keys by *item*
  (`death_claims`); both resolve to the same `CashFlowCategory`.
- `[alm.accounts]` keeps only what is not an item: the counterparts (`cash`,
  `reserve_expense`, `policy_liability`, `policy_loan`), `suspense`, block
  overhead, realized gains, and the memo keys.
- `account = "unassigned"` is a legitimate answer. It means *inventoried,
  decided, no ledger home*, and the amount posts to suspense.

**What an item settles against is code.** `ProjectionItem::default_counterpart`
returns `Cash`, `PolicyLiability`, or `PolicyLoan`, because the counterpart is a
property of the quantity: a COI charge reduces what the company owes whatever
revenue account it is booked to. Resolution is *stated on the mapping → the
item's own → cash*, and an undeclared non-cash counterpart resolves to none,
never to cash. That middle step once shipped missing: pointing `coi_charge` at
a revenue account made it mapped, a mapped category took cash, and booking the
charge also recorded a payment that never happened — cash inflated by exactly
COI plus expense charges. Balanced, and wrong.

Reserve movements follow the same rule from the other side. `ReserveChange`
posts against `reserve_expense`, never cash, and the generator refuses to post
one without that key. On the block path a product books a reserve by declaring
`ReserveChange` with a counterpart: the term and whole-life sections do, and
the reserve is the monthly change in the block's statutory basis; the UL
sections do not, because under FAS 97 their liability is the account value and
its releases are the reserve change.

### Suspense is the alarm

An item with no account posts to `00110190` Suspense. It is a **control
account**: it is supposed to read zero, and a non-zero balance in a trial
balance is both the alert and the amount, decomposable by `entry_description`.
It is an asset so that an unexplained amount cannot move reported earnings
while it is unexplained. This replaced the older behaviour, where an unmapped
category posted nothing and the amount was simply lost.

The consequence for anyone changing a mapping: **"the tests pass" does not mean
"the item is mapped".** Check the suspense balance, not the test output. It
reads zero on the per-product path as of 2026-09-14; the fallback path keeps a
balance, correctly, because it declares no product mappings.

### Two axes on every posting

`GeneratedJournalEntry` carries two tags besides the account:

- **`emitter_kind` / `emitter_id`** say *who produced* the posting: an ALM
  block, one policy, block overhead, the asset model, a reinsurance treaty, an
  expense or commission category. Provenance. This replaced block identity
  formatted into `source` and parsed back out.
- **`sub_account`** says *what kind of thing it is within its account*: `coi`
  under charge income, `av_death` / `av_lapse` under the reserve change. A
  dimension, not a code — it needs no chart row, and roll-up is inherited:
  `v_run_account_monthly` keys on the account and does not know the tag exists.

The rule for choosing between a sub-account and an account: **must a statement
show it separately?** If yes, it is an account. If it is drill-down only, it is
a tag.

### One posting, read per basis

`[[presentation]]` in the mapping file gives an account its statement line and
class **per basis**. A UL premium posts once to `30411001`; statutory reads it
as premium income and GAAP as a policyholder deposit. This is why the accounts
carry no basis letter — the letter baked one basis's answer into the identifier
— and why `AccountType` on the chart row is only the statutory fallback for an
account with no entry. Filling the section in is incremental and never a
prerequisite for posting.

### Memo accounts carry levels through a ledger that accumulates

Exposure quantities — account value in force, lives, face, surrender value,
loan balance — belong in reporting and must never reach the trial balance as
economics. They post to the `BB = 61` series as the **monthly change** against
a statistical offset, so the running balance equals the level and the balance
check needs no exception. Opt-in through `memo_offset`.

## Seeing what is booked and what is not

- **`rips-engine inspect`** reports the item inventory split into **booked**
  and **unbooked**, resolved the way the engine resolves it: an item whose
  default is `unassigned` but which a product claims is booked. This is the
  answer to "what do we compute that we do not book?".
- **`RunManifest.account_mapping_hash`** fingerprints the mapping file and the
  chart, because the mapping file lives outside `data_dir` and a run was once
  reproducible in its numbers but not in its accounts.
- **`make ledger-gate`** runs six configurations against per-account golden
  baselines in `tests/golden/`. The first two are not interchangeable: a run
  with no `product_mappings` uses the fallback table and is **blind** to any
  `[products.<CODE>.accounts]` change, which is how per-product resolution once
  shipped green while an item moved. Run ids and per-run findings are logged in
  `tests/golden/README-alm-mappings.md`.
- **The portal** renders a trial balance with the balance check as its
  headline at `/runs/{id}/ledger`, and per-account monthly movement with the
  `sub_account` split at `/runs/{id}/ledger/{account}`.

## What would close the door

Four things one might do without noticing, and must not:

1. **Emitting a total where the projection already computed the split.** The
   only genuine one-way door. Recovering parts afterwards means allocation,
   which is the operation whose absence makes a decomposition checkable.
2. **Turning a basis into a code path.** If a basis becomes an `if gaap` in the
   engine, values stop being emitted once and classified by rule.
3. **Closing the item set** — replacing `CashFlowCategory::Custom(String)` with
   a fixed enum, or hard-coding the categories a path happens to emit today.
4. **Dropping the calculation trace's natural key or per-record `basis`** in
   the course of making it cheaper. `CalculationRecord` already carries
   `(policy_id | block_id | holding_id, month, field, basis)`, and
   `TableLookup` reserves the slot for which table row produced a leaf. That
   slot has no production caller yet; leave it in place.

## Beyond the ledger: component capture

Multi-basis reporting is the modest case. The demanding one is that components
of insurance earnings are increasingly transacted separately — reinsured,
collateralised, securitised. A structure may attach to the mortality margin
alone, or to the spread between credited and earned rates. Pricing and
administering it requires the component to exist as a measured quantity at the
granularity the structure attaches to, with its derivation intact. There is a
control argument as well as a capability one: where components cannot be
separated cleanly, they are separated by allocation, and allocation is where
two parties can each book a gain from the same experience. Clean capture is
what makes such a claim falsifiable.

RIPS has three partial substrates for this that do not talk to each other:
the calculation trace (`actuarial-math/src/trace/`, natural-keyed and
provenanced, audit-scoped, not connected to the ledger); the attribution
module (`actuarial-math/src/attribution/`, proper decomposition over mortality
and lapse for term and whole life, structurally unable to see UL because of the
one-way crate dependency in ADR-004); and run-sets, which decompose by
re-running and give differences rather than derivations. **Nothing here is
scheduled.** The section above exists so the work that is scheduled does not
foreclose it.
