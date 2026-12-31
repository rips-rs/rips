# ALM ledger baseline (G3)

Task 0 fixture for `spec/config-driven-account-mappings`, captured before any
change to `build_alm_account_mappings`.

## Why a per-account breakdown, not a total

The risk this gate exists for is a category silently changing which account it
posts to. A swap between two accounts leaves the transaction count and the
debit/credit totals identical, so only the per-account rows catch it. Do not
reduce this to a row count.

## Reproducing

```bash
make ledger-gate
```

Builds the engine, runs `data/configs/full_portfolio_test.json`, pulls the per-account
breakdown for that run and diffs it against the baseline. Non-zero exit on any
difference. Prefers `clickhouse-client` and falls back to an HTTP read; either way the
credentials never reach the command line. The manual form below is what the target
automates.

```bash
./target/release/rips-engine run \
  --config data/configs/full_portfolio_test.json \
  --data-dir data --output-dir output

# then, with RUN set to the run_id it reports:
curl -sS "$CLICKHOUSE_URL/?database=$CLICKHOUSE_DATABASE" \
  --user "$CLICKHOUSE_USERNAME:$CLICKHOUSE_PASSWORD" \
  --data-binary "SELECT account_code, account_type, count() AS entries,
      round(sum(debit),4) AS dr, round(sum(credit),4) AS cr
    FROM projection_transactions WHERE projection_run_id='$RUN'
    GROUP BY account_code, account_type ORDER BY account_code FORMAT TabSeparated" \
  | diff - tests/golden/alm_ledger_baseline.tsv
```

Verified deterministic: two independent runs produced byte-identical
breakdowns. That check was not skipped — the projection-demo fixture earlier in
this line of work was validated with two runs that happened to agree and turned
out to be order-dependent, so determinism here was demonstrated rather than
assumed.

## Verification log

| date | run_id | result |
|---|---|---|
| 2026-09-11 | `2286e5ce-3d42-4faf-af90-e8f8a9ffe487` | **identical** — all five account rows byte-for-byte, imbalance −9e-10 |
| 2026-09-11 | `452538d2-8d21-4453-acb7-8bc50bc25fe1` | **identical** — first run through `make ledger-gate` |
| 2026-09-12 | `d333d438-e83a-41c8-9257-83cde92e02a8` | **FAIL, intended** — X5040 gone, A1010 credits −573,726.02, entries −2,928 (see below) |
| 2026-09-12 | `1298ce59-33ee-4122-b746-7692497e1928` | **identical** to the re-baselined file — a second, independent run, so the new baseline is reproducible rather than a transcript |
| 2026-09-12 | `9e40220c-e9f2-4ab4-a1c8-a5b36498c541` | **identical** — run after retiring `data/assumption-recipes/` and the resolver's recipe branch, confirming that a directory which had never resolved for anything was indeed carrying nothing |
| 2026-09-12 | `5d253739-8d5c-4f03-9d13-31df99bc5319` | **identical** — run after adding the projection-item inventory (`spec/transaction-account-mapping` PR-1). The inventory names things; it posts nothing, and the per-account breakdown says so |
| 2026-09-12 | `4d139146-83ce-4b24-b8be-c545806afca7` | **identical** — run after capturing the four uncaptured `MonthlyPeriod` fields and giving `ExpenseAdjustment` a schedule. Capture writes to `policy_monthly_period`, not the ledger; an adjustment with no schedule is the flat amount it always was |
| 2026-09-13 | `a380c285-c63a-4923-bd07-177dbe2ddfc0` | **identical** — run after adding the expense-category format. The format parses and resolves; nothing calls it yet, and `maturity_count` is a new driver field reading 0 |
| 2026-09-13 | `76f06cdc-5e04-4d62-9e02-844a646923ac` | **identical** — run after wiring expense categories into the cycle. No shipped bundle states one, so the row-model branch is the only one taken and it is untouched |
| 2026-09-13 | `f24e468a-7332-4e98-bb34-fd54f97ab290` | **identical** — run after renaming worksheet to expense category. A rename should move nothing, and this is the check that says so |
| 2026-09-13 | `b41abbcf-9eb0-450b-b2e9-7aa5e36e2b32` | **identical** — run after migration 21 (`expenses_by_category` Map column) and closing the totality-test blind spot. Capture writes to `policy_monthly_period`, never the ledger |
| 2026-09-13 | `4a69b5ef-d487-4108-b266-ea28c0cdb68a` | **identical** — run after migrating the three shipped bundles from expense rows to expense categories. Projected company expense does not post to the ledger, so the per-account breakdown cannot move; recorded because that is a claim worth a check rather than an argument |
| 2026-09-13 | `d3e34e8d-3fc2-4cb5-8824-2fa8b47e99ea` | **identical** — run after giving commissions a calculator and migrating them to categories. Commissions reach `MonthlyPeriod` but post to no account yet, so the breakdown cannot move |
| 2026-09-13 | `97717496-4838-4371-9d40-31017528ee6b` | **identical** — run after giving `ul_standard_best_estimate_2025Q1` an expense and commission assumption. Neither posts to the ledger yet, so the per-account breakdown cannot move; the numbers land in `policy_monthly_period` instead |
| 2026-09-13 | `7afe3c23-ed57-41f6-b54c-1a363d185811` | **identical** — run after moving the counterpart onto each mapping and retiring `reserve_expense_account`. Every posting decision moved; none of the postings did, and this is the check that distinguishes those |

Recorded because the gate is only worth having if it is actually run. The 2026-09-11
check followed roughly ten PRs into the ALM engine (the duration suite) that had been
gated on `projection_demo`'s digest alone — and that digest checks policy counts,
transaction totals and per-block splits, which are exactly the aggregates an
account-mapping swap leaves untouched. The gate this file describes is the one that
would catch such a swap, so running it was the point of the exercise. Nothing moved.

Note for whoever runs it next: `clickhouse-client` is installed as of 2026-09-12
and reads `~/.clickhouse-client/config.xml`, so the native path is the one that
runs. If you are on a machine without it, the `curl` form below is fine for a
read — `AGENTS.md`'s no-curl rule covers writes, DDL and sample data — but pass
the credentials through `curl --config -` on stdin rather than `--user` on the
command line, or they end up visible in `ps`.

## What it pins

135 policies, 122 blocks, 24 months. Debits equal credits exactly (3,700,643.70
each side, imbalance 0), so the double-entry invariant is part of what this
fixture protects.

Transaction and entry counts fell on 2026-09-12 when the UL policy charges
stopped posting: the config has no `block_adjustments`, so the expense category
now produces nothing at all here.

| Account | Type | Category it carries |
|---|---|---|
| `A1010` | Asset | cash — the other side of every entry |
| `R4010` | Revenue | `PremiumReceived` |
| `X5010` | Expense | `DeathClaim` |
| `X5060` | Expense | `SurrenderBenefit` — was `X5020` ("Commission Expense") until 2026-09-07; the row's figures are unchanged, only the code moved (see `spec/config-driven-account-mappings/design.md`) |
| `X5040` | Expense | `Custom("expense_charge")` — **no longer posted by this config** since 2026-09-12; see below |

## Refreshed 2026-09-09: VUL inforce moved to separate-account buckets

The ten `vul_custom` policies in `data/inforce/policies.csv` (ids 126–135)
carried a single `FixedAccount` bucket each, so they projected as plain UL at
the fixed-account credited rate. They now carry `SeparateAccount` buckets
(Equity / FixedIncome / MoneyMarket, age-tilted allocations, same total value
per policy), which routes them through `vul_alloc_map` and credits each at its
weighted net separate-account return. The VUL blocks' month-24 account values
rose 4–5%, and with them the M&E charges, surrender values and death-claim
amounts that flow to the ledger:

| Account | Before | After | Δ |
|---|---|---|---|
| `X5010` death claims | 1,342,062.54 | 1,342,209.32 | +146.78 |
| `X5040` expense charges | 573,570.97 | 573,726.02 | +155.05 |
| `X5060` surrender benefits | 424,518.00 | 425,806.32 | +1,288.32 |
| `A1010` cash credits | 2,340,151.51 | 2,341,741.66 | +1,590.15 |

Entry counts and premiums are unchanged (2,928 transactions, 19,620 entries),
so this is an amount shift from a data change, not a category move. Re-verified
deterministic: runs `536d2cb7…` and `09f799d9…` produced byte-identical
breakdowns. The file is now in the query's `ORDER BY account_code` order (the
hand-edited X5060 row had been left in X5020's old position).

## Re-baselined 2026-09-12: UL policy charges left the expense line

`expenses_paid` carried block overhead **and** the per-policy UL charges deducted
from account value, and posted the total to `X5040`. A deduction is not a company
expense on either basis — statutory sees neither revenue nor benefit (SSAP 51R),
GAAP sees revenue (ASC 944-605-25-5) — so the charges now travel in
`policy_charges_deducted` and post nowhere. See
`docs/migrations/policy-charges-out-of-expenses.md`.

This config declares no `block_adjustments`, so **its entire X5040 line was
misclassified charges** — 573,726.02 against 1,932,628.06 of premium, 29.7%, with
no real overhead in it at all. The account now posts nothing and the row is gone.

| Account | Before | After | Δ |
|---|---|---|---|
| `X5040` expense charges | 573,726.02 | *(no row)* | −573,726.02 |
| `A1010` cash credits | 2,341,741.66 | 1,768,015.64 | −573,726.02 |
| `A1010` entries | 9,810 | 6,882 | −2,928 |

`A1010` debits (1,932,628.06), `R4010`, `X5010` and `X5060` are **unchanged** —
this is a category ceasing to post, not a category moving, and nothing else was
touched. Debits still equal credits exactly.

**Nothing was lost.** The charges are persisted to the new
`block_liability_monthly.total_policy_charges` column (ClickHouse migration 18).
Verified on run `def32ead-a3c3-4977-85a7-e2d0933c2bb6` — the same config with
`write_block_liability_monthly` on — which wrote 3,050 rows carrying
`total_expenses = 0` and `total_policy_charges = 573,726.02`: exactly the amount
that left `X5040`.

**What this baseline no longer covers.** With X5040 unposted, the
`Custom("expense_charge")` mapping is exercised by nothing here. A config with
`block_adjustments` would restore that coverage, and `tests/golden/run_config_full.json`
already declares 1,000/month of overhead — but it also needs a PostgreSQL inforce
load, so it is not a drop-in replacement for this CSV-driven fixture. Recorded
rather than papered over: this baseline now covers three of the five ALM
categories, not four.

## Known gap: R4030

`RealizedCapitalGainLoss` → `R4030` is the fifth ALM mapping and **is not
exercised here**. All 3,050 block-month results in this config report
`realized_gains = 0.0`, because nothing forces an asset sale. Realized gains
require `RunConfig.reinvestment` to drive liquidation.

So this baseline covers four of the five ALM categories. R4030 is the one with
the missing-account history — it sat in `standard_accounts()` from 2026-06-12
until it was seeded on 2026-09-03 — so it is the mapping most worth covering, and
the least covered. Extending the config to force liquidation is deliberately a
separate step: the parameters are an actuarial choice, not something to invent
while capturing a baseline.

Until then R4030 is protected by load-time chart validation rather than by a run
diff.

## Re-verified 2026-09-13 — A1090 suspense

`make ledger-gate` PASS, run_id `a192ba67-53e7-43c1-97d1-89d4af1ecdb9`, after
adding the `suspense = "A1090"` mapping. The breakdown is identical, which is
the result to want: every ALM category is mapped, so the suspense account is
live and posts nothing. It is an alarm, not a route.

## Re-baselined 2026-09-14 — items reach the ledger

`make ledger-gate` re-baselined on run `048da589-f458-455a-b948-c77e5eac208e`.
Two accounts appear and one moves; nothing that posted before changed account.

| Account | Before | After |
|---|---|---|
| `A1010` Cash | DR 1,932,628.06 / CR 1,768,015.64 | DR 1,932,628.06 / CR 1,799,354.24 |
| `A1090` Suspense | — | DR 469,796.97 / CR 2,015,405.27 |
| `L2060` Policyholder AV | — | DR 2,015,405.27 / CR 438,458.37 |
| `R4010` / `X5010` / `X5060` | | **unchanged** |

Debits equal credits at 6,185,845.94, difference exactly 0.

The suspense balance decomposes by item, which is the point of it:

| Item | DR | CR |
|---|---|---|
| `coi_charge` | | 864,626.91 |
| `expense_charges` | | 573,726.02 |
| `interest_credited` | 438,458.37 | |
| `av_released_at_lapse` | | 435,865.62 |
| `av_released_at_death` | | 141,186.72 |
| `maintenance_expense` | 31,338.60 | |

Cash moved by exactly 31,338.60 — `maintenance_expense`, the one newly-posting
item that really is paid in money.

**This baseline now covers five of the six ALM categories, not four.** It still
does not exercise `RealizedCapitalGainLoss` → `R4030`; that needs a config that
forces liquidation, and the parameters are an actuarial choice rather than
something to invent while capturing a baseline.

**`L2060`'s BALANCE is not yet meaningful, only its turnover.** It is drawn down
by charges and account-value releases and credited by interest, but nothing
builds it up: `premium` still posts DR cash / CR `R4010`, the statutory view, in
which `L2010` carries the obligation instead. Under FAS 97 the premium is a
deposit and would credit this account. That change needs per-product mapping on
the ALM ledger path — the treatment differs by accounting standard, and this
path resolves one global map for every block. Until then a debit balance here is
expected, not a defect.

## Re-verified 2026-09-14 — per-product mappings and the premium partition

`make ledger-gate` PASS, run `760144ee-b207-4d11-8a61-3503afcae1af`, breakdown
unchanged. Two changes that could have moved it did not:

- **`premium` became `first_year_premium` + `renewal_premium`.** Both map to
  `R4010`, so the split is invisible here — visible only in `entry_description`,
  where this config shows all-renewal, correct for an inforce file of policies
  issued 2015-2024.
- **Per-product account resolution.** This config names no `product_mappings`,
  so it takes the fallback and never exercises the new path.

That second point matters: **the gate cannot prove the per-product path.** It was
proved by a separate run against `config/product_mappings.toml`, which moves
`coi_charge` to `G44450` (864,626.91) and `expense_charges` to `G44470`
(573,726.02), leaves cash and `L2060` untouched, and balances to 0. Worth a
config of its own here rather than a scratch file — recorded, not done.

## 2026-09-14 — the gate covers both paths now

There are **two** baselines, because there are two account-resolution paths and
one of them was invisible here:

| Config | Baseline | Path |
|---|---|---|
| `full_portfolio_test.json` | `alm_ledger_baseline.tsv` | names no `product_mappings`, so `FALLBACK_ALM_ACCOUNTS` applies. Deprecated (R7), still what a payload predating the field does. |
| `full_portfolio_mapped.json` | `alm_ledger_baseline_mapped.tsv` | names the mapping file, so accounts resolve through each product's own `[products.<CODE>.accounts]`. **What a real run does.** |

The two configs differ by exactly that one field.

**Why this exists.** Per-product resolution shipped with `make ledger-gate`
green, and the gate was green because the config it ran could not reach the code
that changed. `coi_charge` moved from suspense to `G44450` — 864,626.91 — and
the gate reported "identical". A gate that cannot fail is not a gate.

**Mutation-checked, not assumed.** Pointing `coi_charge` at `X5040` instead of
`G44450` gives:

```
   PASS (full_portfolio_test.json)   — per-account breakdown identical
   FAIL (full_portfolio_mapped.json) — an account's postings moved.
   > G44450  Revenue  2928  0  864626.91
   < X5040   Expense  2928  0  864626.91
```

The fallback case passes through the change — which is the blind spot, stated
rather than inferred — and the mapped case names the movement and the amount.

Both PASS on the committed baselines.

## 2026-09-14 — premium onto its own accounts

The mapped baseline moved by exactly one line, and only the mapped one:

```
> 40200002   Revenue  1546  0  1932628.06
< R4010  Revenue  1546  0  1932628.06
```

Same entry count, same amount, balance 0. All renewal — `40100001`/`40200001` are zero,
correct for an inforce file of policies issued 2015-2024.

The **fallback** baseline is unchanged, because `[alm.accounts]` still sends
premium to `R4010`; only `[products.UL_BASIC.accounts]` names `40200001`/`40200002`.
That is the two-case gate doing exactly what it was added for: one path moved,
one did not, and both were checked.


## 2026-09-14 — insurance in force memo

Both baselines moved the same way, because memo posting lives in the ALM layer
and neither path overrides it:

```
> 30616020   Asset      3050   88999911.12   8436884.54
> 30616530   Asset      2923    7312361.39    942852.79
  00619590   Liability  12068  10366796.85  103754459.71   (was 6095 / 987059.52 / 7442187.2)
```

Nothing else moved. The offset grows by exactly what the two new accounts post
against it, which is what an offset is for.

Re-baselined from run `4dfef9f0-3080-4c3c-b96f-0e2f413030a1` (fallback) and
`1ec39cea-a5fe-4610-ba07-0df1df407d51` (mapped); re-run clean as
`3af36dbb-1dda-429a-907d-07cf304fbc4d` and `7a2072f5-666a-4de0-a4c4-bce2dc6e87d2`.

**The number that makes it real:** the running balance of `30616020` opens at
86,600,000.00 in month 0, which is `sum(face_amount)` over the 135 policies in
`data/inforce/policies.csv` to the cent. The memo is the in-force exhibit, not a
number that merely looks like one.

## 2026-09-14 — reinsurance bridge recoded

Both baselines **unchanged**, and that is the expected result rather than a
gap in the run: `reject_unsupported` refuses any run that sets
`reinsurance_config`, so no run produces a ceded transaction and no baseline has
ever contained a ceded account. The gate passing unchanged is the evidence that
the recode touched nothing on the live path.

Verified as unchanged by runs `a13dfac9-90a0-4227-b124-c34439ddccb8` (fallback)
and `412e063f-bbb1-486c-a0dc-712845c1b159` (mapped).

The gate for the ceded path is instead three unit tests in
`insurance-core/src/projection_engine.rs`, each mutation-checked:

| Mutation | Test that failed |
|---|---|
| `ceded_surrender` pointed at the death account | `ceded_recoveries_are_split_by_benefit_type` |
| `ceding_commission` code typo'd (builder DROPS it silently) | `every_ceded_category_resolves_to_its_recoded_account` |
| reserve counterpart set to `None` (would take cash) | `the_ceded_reserve_credit_moves_against_reserves_not_cash` |

Two passed and one failed on each mutation, so each test fails for its own
reason rather than all three tripping on the same thing.

## 2026-09-14 — default_account_mappings recoded

Both baselines **unchanged**, for a blunter reason than the reinsurance bridge
had. `rips-engine` never constructs a `BlockRegistry` at all — only the older
`rips` binary does — and the `blocks` table is EMPTY, so
`resolve_extensible_account_mappings` has no block to resolve against. Its one
production call site discards the result and checks `.is_none()` as a
precondition. The table controls nothing that runs today.

Verified unchanged by runs `0304173a-0a66-4a96-8401-1fba290cac1c` (fallback) and
`81606e24-83d5-42f5-9fa2-990c446cb3d7` (mapped).

The gate is in two places instead, because the runtime swallows the failure this
invites — `resolve_extensible_account_mappings` SILENTLY SKIPS any non-cash
mapping whose code is absent from the chart:

| Where | What it refuses |
|---|---|
| `every_default_account_mapping_target_is_in_the_chart` | a code the chart does not define; a transaction type with no default |
| the migration's own `DO` block | a row pointing at an absent or inactive account; a missing type; any row still on a letter code |

Mutation-checked: typing `00513001` for `dac_amort` fails the first assertion by
name, and deleting the `investment_income` pair fails the second.

## 2026-09-14 — block identity separated from the affinity key (#101 phase 1a)

Both baselines **identical**, and `blocks_processed` still **122**. That pair is
the whole point of the phase: it builds the machinery for many-affinity-groups
per block while `AffinityKey::block_id` still returns the affinity key, so every
block holds exactly one group and nothing can have moved.

Verified by runs `0e691dda-0ae5-4e46-ad56-156034c414cb` (fallback) and
`0dabc6e1-989b-48cc-87af-c5767ab9f346` (mapped).

The merge itself is exercised by `block_assembly_tests` in
`src/bin/rips-engine/alm_setup.rs`, which calls `add_group_to_block` directly —
the production path cannot reach it yet, and untested machinery that only wakes
up in a later change is how a neutral step stops being neutral.

## 2026-09-14 — deterministic runs

Both baselines **unchanged** (`22d6ef3f-8eeb-4ee3-8235-c6b284597535`,
`fb165d81-e881-46f5-9f30-ddc72b94a128`), which needs saying carefully: the gate
could not have caught what this fixes, because it rounds — `round(sum(debit),4)`
— and the defect lived below the fourth decimal.

Before: two identical runs of `full_portfolio_test.json` disagreed on **3,020 of
3,050** block-month results. After: four runs agree on all 3,050.

The divergence appeared at **month 0 in `asset_market_value`**, before a single
month was projected, which is what pointed at portfolio construction rather than
the projection.

**Emission order is still non-deterministic and that is correct.**
`full_portfolio_test.json` sets `"parallel": true`, so blocks are processed by
rayon and their events interleave by thread scheduling. Values no longer depend
on it. Every consumer sorts — this gate by `account_code`, the byte-identity
integration tests by `(block_id, month)`.

## 2026-09-14 — a block is a product (#101 phase 1b)

122 blocks become **5**, and with them 122 private asset portfolios become 5
shared ones. Both baselines re-based; the delta is the same on both paths, which
is the cross-check that matters — the mapped config resolves accounts through
`block_product_codes`, so if that map had broken the two paths would have
diverged from EACH OTHER, not merely from their baselines.

**Every net balance survives.** Largest change across all 12 accounts is **33
cents**, on `30616530` (surrender value in force, net 6,369,508):

```
account      entries 122→5        net before        net after   delta
00110100      7914 → 374          133,273.82       133,273.93    0.11
00110190     14106 → 600       -1,576,946.90    -1,576,946.95   -0.05
00411002      1546 → 110       -1,932,628.06    -1,932,628.04    0.02
00516020      2928 → 120        1,342,209.32     1,342,209.21   -0.11
00516530      2408 → 120          425,806.32       425,806.22   -0.10
00518500      1032 →  24           31,338.60        31,338.68    0.08
00619590     12068 → 495      -93,387,662.86   -93,387,662.82    0.04
30214010     14106 → 600        1,576,946.90     1,576,946.95    0.05
30614000      3045 → 125        6,455,005.68     6,455,005.73    0.05
30616020      3050 → 125       80,563,026.58    80,563,026.51   -0.07
30616530      2923 → 120        6,369,508.60     6,369,508.27   -0.33
30619500      3050 → 125              122.00           122.31    0.31
```

**Entries collapse 68,176 → 2,938**, and gross debits fall 120,307,102.50 →
117,120,920.26 while every net is preserved. Both facts have the same cause: a
block posts one entry per account per month, so a 24-fold drop in blocks is a
24-fold drop in postings — and same-month opposite movements that used to post
GROSS in two different cell-blocks now net inside one block before posting.
3.19M of gross-up was cell-splitting, not economics.

The residual cents are float summation over different groupings, and they are
stable: three consecutive runs of the 5-block config are byte-identical
(`02dfda7` made that true).

Verified by `c630446c-3562-440f-a4d7-c8487a204fb4` (fallback) and
`845d7ff3-c7c8-48eb-bc62-0189d270c2e0` (mapped).

## 2026-09-14 — credited rate resolves per product (#101 phase 2)

Both baselines identical, and this time that claim is made at FULL PRECISION
rather than at the gate's four decimals: the engine's `block_month_result`
JSONL is byte-identical to master's, all 125 lines. Runs
`3541eefe-a37c-4991-a720-8a61d943dc3d` and
`3d0f646a-61b5-4c7f-85b9-055c04ced47f`.

It was not identical at first. The block's summary rate is the per-product rates
weighted by account value, and with one product `(r * w) / w` is not exactly `r`
in floating point — 59 of 125 lines differed in the last bit of `credited_rate`
and nothing else. `weighted_credited_rate` now returns the single rate directly
when there is one, so the arithmetic identity holds in the arithmetic too.

The weighted path is still exercised, by
`the_block_summary_rate_is_weighted_by_account_value`: three parts at 8% and one
at 4% must give 7%, where the plain mean would give 6%.

## 2026-09-14 — cash flows carry their product (#101 phase 3a)

Both baselines identical, and `block_month_result` is byte-identical at full
precision. Runs `f0708f51-7eac-4c60-99ab-98fa7b54e4e4` and
`4cd86dfb-c3a7-44fd-8c4a-3b708c8a702c`.

Worth stating what the gate DID check here, because it is more than usual. The
posting path changed shape: one stream per block became one stream per PRODUCT
plus one block-level stream for what belongs to no product. Entry counts and
amounts per account are unchanged on both paths, so the regrouping cost nothing —
the journal lines are the same lines, in different transactions.

`block_product_codes` is gone, replaced by `product_codes_by_product`. That map
was the phase-3 blocker named in #129: keyed by block, it could not say which of
several products a code belonged to.

## 2026-09-14 — declared blocks (#101 phase 3b)

The gate gains TWO cases, not one: a declared multi-product block stated inline
in the run config, and the same composition stated in a TOML file. They share a
baseline, so the gate fails if the two surfaces ever disagree — a second way of
saying the same thing is only worth having if it cannot say something different.

`ul_standard` and `iul_accumulation` pool into `retail_life`: **5 blocks → 4**.

**Every liability, revenue and expense account is unchanged — entry counts AND
nets.** Only the memo series moved, and only in entry count (125 → 100, 120 →
96), because a memo posts per BLOCK and there is one block fewer. Largest net
change anywhere: **4 cents**.

That is what "a block is an asset-liability boundary" should look like: pooling
two products' assets changed nothing about either product's ledger.

**The unchanged entry counts are the proof that per-product posting survived.**
`30411002` holds 110 entries with 5 blocks and 110 with 4. Had the merge
collapsed the two products into one stream, `retail_life` would post one premium
entry per month where it previously posted two, and the count would have fallen
by roughly a fifth. It did not move at all.

**What this does NOT prove.** Every product in `data/products/` carries
`product_code = "UL_BASIC"`, so two products in one block resolve to the SAME
accounts and the ledger cannot tell them apart by code. Separation is visible
only in the entry counts above and in the unit tests
(`each_products_stream_carries_only_its_own_flows`).

**And that is correct, not a gap in the chart.** All five products are universal
life, and `AA` is a FAMILY segment rather than a product one, so they share
`AA = 30` by design. Giving `iul_accumulation` its own `[products.…]` section
would point it at the same `30411002` and change nothing. New accounts are only
needed when there is a new calculated value — not when an existing value is
attributed to a different product.

The accounts that WOULD show a difference already exist and are already mapped:

```
10411001  Premium - Term Life - First Year      [products.TERM_20.accounts]
10411002  Premium - Term Life - Renewal
20411001  Premium - Whole Life - First Year     [products.WL_*.accounts]
20411002  Premium - Whole Life - Renewal
```

What is missing is not accounts but a PATH. Term and whole life cannot be
projected through a block at all:

  - `AffinityGroup.product` is a `UniversalLifeProduct`, concretely. A term
    product cannot be built into a group.
  - The fixed engine is ANNUAL — `project_term_life` loops
    `for year in 1..=max_years` against `DiscountFactorCache::new_annual` —
    while `run_block_month` marches months. An annual step cannot join a
    monthly asset march without an allocation convention.

So the missing path is tracked as #133 — but a gate case pooling a term product
with a UL one is not the answer, because that is not a configuration anyone would
build. ALM blocks are kept consistent product-wise on purpose: you match asset
duration to liability duration, and term (short, mortality-driven) and UL (long,
savings-driven) do not look alike. Pool them and the blended duration matches
neither, which turns rebalancing into the repeatable chore the block structure
exists to avoid.

**Which means this is not a gap at all.** Within a family, products share
accounts by design. Across families you would not share a block. Two products in
one block diverging by account code is something that should essentially never
happen — so the entry-count evidence above is the appropriate proof that the
per-product streams stayed separate, permanently rather than as a stopgap.

Runs: `2d093979-0ab2-4532-a938-2912e9301b3a`, `e75d694f-6b8f-4c68-bb1f-48ec28d6c392`,
`9baf0389-2451-4957-9510-bfedbe56b41f`, `10ad4f65-1ded-47a4-8e10-e9dd39a39220`.

## Fixed products in blocks — 2026-09-14 (issue #133, PR-2)

The paragraph above is dated. `spec/fixed-products-in-blocks` gave the fixed
engine a monthly march (PR-1) and the block path a product enum (PR-2), and
the term and whole-life accounts received their first postings. Two new gate
cases, each a block of one fixed product through its own
`[products.<CODE>.accounts]` section:

| case | config | baseline |
|---|---|---|
| term | `data/configs/term_block.json` (5 policies, `TERM_20`) | `alm_ledger_baseline_term.tsv` |
| whole life | `data/configs/whole_life_block.json` (4 policies, `WL_20PAY`) | `alm_ledger_baseline_whole_life.tsv` |

Both name `ul_standard_best_estimate_2025Q1` as the outer-loop bundle: a fixed
product declares no `[[valuation_bases]]`, so until PR-3 gives it a home for
one, the run's explicit bundle is where its mortality and lapse come from.

**What the term baseline shows.** `10411001` Premium - Term Life - First Year
carries exactly the policy-year-one premium (2 entries: the two policies
issued on the projection date, at policy months 1 and 7); `10411002` Renewal
carries the rest (24 entries). Claims post to `00516020`; cash `00110100` moves
against both. The memo accounts — `30616020` Insurance In Force, `30619500`
Lives In Force, `00619590` Statistical Offset — post as they do for UL.
**`00110190` Suspense is absent from both runs**: every item the fixed march
emits has a home, and the UL-only items are zero and post nothing. Whole life
is the same shape on `20411001` / `20411002`; no surrender benefit, because a
whole-life product has no cash-value schedule until PR-3 declares one.

| date | run_id | result |
|---|---|---|
| 2026-09-14 | `bac8d249-ca68-4602-9165-c6eb9f994bc2` | term — **baseline captured** |
| 2026-09-14 | `b8c60e73-ab64-4330-99b5-d1bb1c8fd113` | whole life — **baseline captured** |
| 2026-09-14 | `f65a867a-066b-4213-b011-87430243a042` | term — **identical**, second independent run |
| 2026-09-14 | `ad033bc6-2b52-4fb3-bb01-51094d99fa2b` | whole life — **identical**, second independent run |
| 2026-09-14 | `8d991e00-bdb6-4442-b7e4-a729234c3439`, `64489c42-4493-4dab-b435-e2904068287b`, `faa5e00d-acba-4d1d-bc75-bb2c230ca864`, `99f2a06b-9d2d-466d-b4d1-3be457875155` | the four UL cases — **identical** after the product enum, the loader change and the credited-rate skip (NFR-001) |
| 2026-09-14 | `abdf1117-6927-4d36-be12-04bfabf002c3`, `303ca49e-de32-4869-b639-c0064cb67ec8`, `77207372-1cc7-4868-8cac-f892a748f88f`, `e1cc6ff9-0173-4a34-8827-5f9ac44ccf79`, `07adc887-4470-4397-9a78-725bceee2244`, `b0aae41f-76a7-4c41-b000-152ed21dee23` | all six — **identical**, the final gate before the PR-2 merge, after the inception-row credited-rate fix |

## Fixed products carry a reserve — 2026-09-14 (issue #133, PR-3)

The two fixed cases were re-baselined once the reserve landed. Each block
now books its `statutory` reserve — a net level premium reserve on 1980 CSO
Male ALB at 4% — as `ReserveChange` on `00214000` against `00514050`, one
movement per month from the opening row. The whole-life case also pays
surrenders now (`00516530`, memo `30616530`), because its section carries a
cash-value schedule. Both blocks hold the N-PORT holdings scaled to their
opening reserve, so they earn an asset return.

| account | term | whole life |
|---|---|---|
| `00214000` Reserve liability, credits over 25 rows | 95,446.92 | 92,332.99 |
| `00514050` Reserve expense, debits | 95,446.92 | 92,332.99 |
| `00516530` Surrender benefits | — | 7,487.74 |
| `00110190` Suspense | absent | absent |

| date | run_id | result |
|---|---|---|
| 2026-09-14 | `7968bbdb-4a37-4975-b2b0-652bcdff7676` | term — **re-baselined** with the reserve |
| 2026-09-14 | `e9f2cdc8-eaaf-40d6-aa46-3375dbd680b1` | whole life — **re-baselined** with the reserve and surrenders |
| 2026-09-14 | `ebe077df-a748-4050-89c6-1077af2549a7`, `3fd1477d-314e-4eaf-a156-0b02a9aaeb28` | term, whole life — **identical**, second independent runs |
| 2026-09-14 | `add7f85a-32b9-4e19-81e3-448585305b04`, `a0f2d2c6-0949-459d-a52c-729866dde2ce`, `03c46f5d-9206-45dd-8f28-b18723c796da`, `e32067b1-5960-45e1-b901-faaf01f0e502` | the four UL cases — **identical** through the reserve posting, the mapping counterpart fix and the 1980 CSO table (NFR-001) |

**What it does not cover.** The reserve movement posts from the block's
`statutory` level only where the block's mapping declares `ReserveChange`;
the UL sections do not, so a UL run with inner loops still books no reserve
movement, as before. A mixed block would post its single-product mapping's
rule or the ALM base's, which declares none.


## 2026-09-15 — inception reserves take the parallel path

`run_block_inception` now makes the same `parallel_policies` choice as the
marched months (`docs/performance/engine_audit_2026-09.md` §5). All six
baselines **unchanged**, which is the expected result: the parallel and
sequential reserve variants are bit-identical (pinned by the existing
seq-vs-par test), and no gate config's blocks are large enough to take the
parallel path at month 0 anyway. Verified unchanged by runs
`18b5b425-d195-4277-854a-31e0447bcdcf` (fallback),
`42126f7e-3372-4a25-a156-a77693f4e6bd` (mapped),
`89895b5f-8591-4b25-afcc-c014e4090420` (blocks, inline),
`fbe0d9fb-2c6a-4188-a580-8f3a70e85c6a` (blocks, TOML),
`97c3167e-961a-41a9-86d6-f9946f8e5535` (term),
`2a404ddd-8edc-4ffb-b7df-635de0273a8d` (whole life).

The measured effect is on the sample runs: `medium_run.json` 131 s → 21 s,
`large_run.json` from not leaving month 0 in 600 s to completing in 298 s.

## 2026-09-15 — one lapse table per (name, adjustments), shared across groups

`AssumptionResolver` caches the resolved lapse table by table name plus the
basis's declared `lapse_adjustments` and hands every product group the same
`Arc`; the two adjustment helpers take the table by value instead of cloning
it. All six baselines **unchanged**: the shared table is the same table
(pinned by `same_lapse_table_and_adjustments_resolve_to_one_shared_table`).
Verified unchanged by runs
`7bdfb56d-70f5-40da-9bbb-49f921b0e611` (fallback),
`aa39f20a-8f0a-4317-8576-d16e4c62daf3` (mapped),
`c1b3968e-bf89-49aa-bf45-7b7790e65e2b` (blocks, inline),
`35ab3fa3-5b48-43d1-8ab9-20dd9fafcb54` (blocks, TOML),
`5e6fddcb-9f89-43eb-9817-4cf76afc7292` (term),
`8d460538-bf3e-449f-92dc-a48fe89fbd68` (whole life).

Measured on the mapped config, `--dry-run`: peak heap 111.9 MB → 52.8 MB
(heaptrack), wall 179 ms → 109 ms (hyperfine, 3 runs).

## 2026-09-15 — one mortality table per (name, selected labels, adjustments)

`AssumptionResolver` caches the resolved mortality table keyed by table name,
the categorical labels the table set actually selects on, and the basis's
mortality adjustments, adjustment order and VM-20 margins; every product
group with the same key shares one `Arc`. All six baselines **unchanged**
(pinned by `mortality_is_shared_exactly_where_the_table_set_ignores_the_difference`).
Verified unchanged by runs
`f5d0a004-ea8d-4129-b94b-9f5b6d50ab32` (fallback),
`65de6a7a-f210-4f08-bfef-5387094f8736` (mapped),
`be540012-6075-4a62-94e8-356e83c6f139` (blocks, inline),
`e4248d99-cca1-47fb-ad70-eae785fec8a0` (blocks, TOML),
`19fdd9a2-c795-463b-bbfd-1b85de58438d` (term),
`85d6be0e-2367-4c92-b5f0-49461ed658a8` (whole life).

Measured on the mapped config, `--dry-run`: peak heap 52.8 MB → 24.0 MB
(111.9 MB at the audit baseline); wall 109 ms → 73 ms (179 ms at baseline).

## 2026-09-15 — CSV rate-table fields borrow from the input

`load_rate_table_from_csv` no longer allocates a `String` per field; rows are
`Vec<&str>` over the file text. Parsing is otherwise unchanged. All six
baselines **unchanged**. Verified unchanged by runs
`4de6e31b-e526-43e5-9bea-25e0b234910f` (fallback),
`6bf8ac65-c4c2-45b0-b412-502b14c3a6c5` (mapped),
`5ac1fae8-ec7d-4989-96c8-df9fbc5814bf` (blocks, inline),
`3a469efb-1599-4370-bc0d-1f7d148aa1b9` (blocks, TOML),
`17587e89-942b-4c78-8f3e-537bd9c4077e` (term),
`7e8aaf8e-25f4-41f9-ad95-822d6a97358f` (whole life).

Measured on the mapped config, `--dry-run`: allocation calls 943,377 →
538,606 (heaptrack); peak heap unchanged at 24.0 MB, as expected for a
transient allocation; wall 73 ms → 70 ms (hyperfine, within noise).

## 2026-09-17 — re-baselined after the IUL product moved to the ladder

`tests/golden/alm_ledger_baseline.tsv` (fallback, run
`ba67d97a-0619-48e0-b8bd-0c9d7d35b49e`) and
`alm_ledger_baseline_mapped.tsv` (mapped, run
`c2cce190-f019-4441-8df3-a7054f094a14`) refreshed on the user's instruction.
Both had gone stale on 2026-09-16 when `data/products/iul_accumulation.toml`
gained `[indexed_crediting]` (PR #177, `spec/iul-indexed-crediting`) without a
re-baseline; master's own binary failed them identically, and no other config
moved (blocks, block-TOML, term and whole life still pass).

> **The parenthesis above was wrong, and stood for a day.** The blocks and
> block-TOML configs DID move, by these same amounts to the cent — see
> *2026-09-17 (later)* below. They were not re-run.

What the IUL section changed, over the gate config's 24 months. The
`iul_accumulation` block's fifty in-force policies now credit on the
fund-bucket ladder: the holding at the product's 2.5 % declared rate, the
index segments once, at the end of their term, on an index series — and the
extract's segments are on `NASDAQ100` and `RUSSELL2000`, for which the
best-estimate bundle carries no `[index_returns]` series, so those segments
credit their 0 % floor when they mature. Before the section the whole block
credited at the block's 5 % rate. So the credited interest **fell**, and
everything downstream of a smaller account value followed:

| Account | Before | After | Δ |
|---|---|---|---|
| `30517540` Interest Credited (mapped) / `00110190` DR (fallback) | 438,458.43 | 366,781.65 | −71,676.78 |
| `30214010` Policyholder AV | DR 2,015,405.38 / CR 438,458.43 | DR 2,013,541.84 / CR 366,781.65 | |
| `30417542` Policy Charge Income (mapped) | 573,725.99 | 573,423.27 | −302.72 |
| `30514050` AV released (mapped) | 577,052.35 | 575,491.53 | −1,560.82 |
| `30516020` Death Benefits | 1,342,209.21 | 1,341,308.93 | −900.28 |
| `30516530` Surrender Benefits | 425,806.22 | 425,175.15 | −631.07 |
| `00110100` Cash CR | 1,799,354.11 | 1,797,822.76 | −1,531.35 (the two benefits) |
| memo `30614000` / `30616020` / `30616530` and the offset | | | follow the account value |

Debits equal credits at 117,120,423.35 on both runs, difference exactly 0.
Every other account is unchanged. The IUL extract's `NASDAQ100` /
`RUSSELL2000` segments crediting their floor is a data gap in
`iul_accumulation_best_estimate_2025Q1.toml` (it carries `SP500` only), not
an engine defect; adding series for those indexes will move this baseline
again and is the actuary's call.

## 2026-09-17 (later) — the blocks baseline, the same IUL move, a day late

`tests/golden/alm_ledger_baseline_blocks.tsv` refreshed on the user's
instruction (runs `da582477-f61f-445b-8864-a7fe2fdb6716` for
`full_portfolio_blocks.json` and `de739587-31ca-44ef-803b-12829ff36feb` for
`full_portfolio_blocks_toml.json`).

**Same cause as the section above, and the same numbers.** The declared block
`retail_life` pools `ul_standard` **and** `iul_accumulation`, so it carries the
IUL block — and the section above's own figure names it: interest credited
fell by **71,676.78**, which is exactly what `30517540` moves here. Every other
line matches that section's table to the cent. The claim that "no other config
moved" was made without re-running these two; they share one baseline file, and
it had not been regenerated since `a14e04a` (2026-09-14).

The three checks, before accepting it:

- **Debits equal credits**, difference exactly **0.00** — 116,757,279.47 on
  the new runs, 116,826,078.04 on the old baseline.
- **No account appeared or disappeared, and no entry count changed.** The same
  fifteen codes, the same 374 / 396 / 600 / 240 / 120 / 110 / 100 / 96 / 24
  counts. **This is the check that matters most here**: this gate exists to
  catch a category silently changing which account it posts to, and nothing
  did. What moved is an amount, which is what an assumption change should look
  like.
- **The amount that moved is the amount expected, to the cent** — 71,676.78
  on interest credited, the figure PR #177's own re-baseline recorded.

| Account | Before | After | Δ |
|---|---|---|---|
| `30517540` Interest Credited | DR 438,458.43 | DR 366,781.65 | −71,676.78 |
| `30214010` Policyholder AV | DR 2,015,405.38 / CR 438,458.43 | DR 2,013,541.84 / CR 366,781.65 | follows the credit |
| `30417542` Policy Charge Income | CR 573,725.99 | CR 573,423.27 | −302.72 |
| `30514050` AV released | CR 577,052.35 | CR 575,491.53 | −1,560.82 |
| `30516020` Death Benefits | DR 1,342,209.21 | DR 1,341,308.93 | −900.28 |
| `30516530` Surrender Benefits | DR 425,806.22 | DR 425,175.15 | −631.07 |
| `00110100` Cash | CR 1,799,354.11 | CR 1,797,822.76 | −1,531.35 (the two benefits) |
| `00619590`, memo `30614000` / `30616020` / `30616530` | | | follow the account value |

**Unchanged entirely:** `30411002` premium renewal, `30417541` COI charge,
`30518500` block overhead, `30619500` lives — none of which depends on the IUL
account value, which is the right answer.

**The two configs were diffed against each other**, not just against the
baseline: `full_portfolio_blocks.json` and `full_portfolio_blocks_toml.json`
produce byte-identical breakdowns, so the inline and TOML block declarations
still agree. That is the property the second config exists for and it would
have been lost by copying one run's output over both.

**What this episode says about the gate.** Two of six cases failed on master
for a day, with a cause already diagnosed and written up for the other four.
Anyone running `make ledger-gate` in that window saw two FAILs and had to know
they were expected — which is how a gate stops being read. When a re-baseline
says a config was unaffected, that is a claim to verify by running it, not to
infer from which file the change lived in.

## 2026-09-28 — face override threaded into nested reserve evaluations

`make ledger-gate` PASS, identical on all six configs, after the alt-min
deficiency overlay, the VM-20 SR fan-out, the Stochastic Exclusion Test and the
reported-max DR leg were changed to value the policy at its own face rather
than the affinity group's first member's (and the withdrawal minimum-face check
likewise). Runs: `8325e6a0-4d70-4577-a9bc-8360f41bd392` (test),
`5e382a53-1835-4ec2-9fa2-c48c270e4bdf` (mapped),
`6fd25dd5-2bbb-4c5e-956f-c3e7efec1259` (blocks),
`a78e7f9f-a1ba-41a4-9540-3e79c4719932` (blocks TOML),
`9dbef083-2e79-4876-8dad-c73216d9b727` (term),
`802e461e-7a3f-474d-8588-1b4fdc20ac4f` (whole life).

**Correction (2026-09-28, same day): the reason given here first was wrong.**
It said the gate stayed identical because no mixed-face member was deficient.
The real reason is simpler and matters more: **none of the six gate configs
configures an `inner_loop`, so the gate computes no reserves at all.** It pins
account mapping and the march's cash flows; it cannot see any reserve change,
whatever its cause. The face-override fix is pinned by its unit tests
(`face_override_reaches_the_alt_min_overlay`,
`face_override_reaches_vm20_fan_out_dr_and_exclusion_test`,
`test_withdrawal_min_face_reads_the_policy_face`), not by this gate. Reserve
changes need a reserve-bearing run to verify — see the next entry.

## Re-baselined 2026-09-28 — the corrected unearned COI conversion (#203)

#203 corrected the `UnearnedCompound` / `UnearnedSimple` COI conventions to
gross up the MONTHLY rate (`q_m / (1 − q_m)`) instead of applying `q/(1 − q)` to
the annual rate first. `iul_accumulation` is the only product on
`UnearnedCompound`, and the conversion runs in the **march** as well as in
reserves — so this gate moved, on the IUL-carrying portfolio configs only.
**#203 was merged without re-running this gate**; master was red on it until
this re-baseline. The per-policy reserve check #203 ran was not a substitute:
it cannot see march postings.

Only the four portfolio configs moved; term and whole-life are untouched;
entry counts unchanged. `full_portfolio_mapped.json`, before → after:

| Account | Before | After | Δ | Why |
|---|---|---|---|---|
| `30417541` COI charge income | CR 864,627.04 | CR 861,826.92 | −2,800.12 | the corrected form charges less (q = 0.10: 8.818 vs 9.768 per 1,000 a month) |
| `30516020` Death benefits | DR 1,341,308.93 | DR 1,341,361.82 | +52.89 | option-B IUL pays face + AV; AV slightly higher |
| `30517540` Interest credited | DR 366,781.65 | DR 366,808.22 | +26.57 | AV slightly higher (less COI) |
| `30417542` / `30514050` / `30516530` | | | small | follow the account value |
| `00110100` Cash, `30214010` AV, `00619590` offset, memo accounts | | | | follow the above |

Re-baselined from runs `12c6d3be-768d-44d3-9701-67e2407618b0` (test),
`d5fdf469-61a9-4c6a-8513-71533d109686` (mapped) and
`9e243287-3ae6-4b09-a4c3-a92ae415a4c1` (blocks; the TOML-declared blocks run
matched it exactly). Re-run clean with `make ledger-gate` as
`60612027-dc38-419d-807d-5ed016c074e1`, `6dc4a97d-8c72-4f8e-9ce1-81a39144d8f1`,
`e899938e-1536-46bb-9a9a-f0b5ee7b61ed`, `2dc7af5e-a946-4d61-b907-bc92cb943741`,
`6ac44b5a-1fd4-4ac6-9f3b-762f940192cb` (term, unchanged) and
`551c44bc-cfe6-4d5e-baaf-9cb259bbaaae` (whole life, unchanged).

## Re-baselined 2026-09-28 — iul_accumulation is level-face (death-benefit option A)

The actuary moved `iul_accumulation`'s `default_db_option` from `IncreasingB` to
`LevelA` (and the inforce gained a per-policy `db_option` column; blank takes
the product default, which is what every row in `data/inforce/policies.csv`
does). Under option B the death benefit is face + account value; under A it is
the face, so the net amount at risk falls as the account value grows. That
changes the **march**, not only reserves, which is why this gate moved even
though it computes no reserves.

Measured **on top of the #203 re-baseline above**, so each change's movement is
attributed separately. Only the four portfolio configs moved (the ones carrying
IUL rows); term and whole-life are untouched. In every moved row the entry
count is unchanged — no category changed account — and every amount moved in
the direction option A implies. `full_portfolio_mapped.json`, before → after:

| Account | Before (option B, post-#203) | After (option A) | Δ | Why |
|---|---|---|---|---|
| `30417541` COI charge income | CR 861,826.92 | CR 832,867.24 | −28,959.68 | NAR shrinks as AV grows |
| `30516020` Death benefits | DR 1,341,361.82 | DR 1,294,193.89 | −47,167.93 | pays the face, not face + AV |
| `30517540` Interest credited | DR 366,808.22 | DR 367,097.62 | +289.40 | AV slightly higher (less COI) |
| `30417542` Policy charge income | CR 573,435.58 | CR 573,568.00 | +132.42 | follows the account value |
| `30514050` AV released | CR 575,563.78 | CR 576,261.47 | +697.69 | follows the account value |
| `30516530` Surrender benefits | DR 425,188.93 | DR 425,314.44 | +125.51 | follows the account value |
| `00110100` Cash, `30214010` AV, `00619590` offset, memo `30614000` / `30616020` / `30616530` | | | | follow the above |

**Policy-by-policy check (with reserves, which this gate cannot see):** every
policy in the gate inforce was run alone with a statutory inner loop, before
and after. Exactly the 50 `iul_accumulation` policies moved (statutory and
best-estimate; 38 on guaranteed GPV); the other 85 — including `vul_custom`,
which keeps its option-B default — were bit-identical on every basis.

Re-baselined from runs `fd0ae688-aaed-4d0d-aa8c-aeeef33d72c1` (test),
`2f5abbd7-5634-4370-9caf-f4e82e0e9fbc` (mapped) and
`392db7c7-142c-4202-b5a6-b9e7c41895a6` (blocks; the TOML-declared blocks run
matched it exactly). Re-run clean with `make ledger-gate` as
`99caaafa-1fcf-49fe-9ed5-44139c2b482d`, `ad1f9a23-c62c-495d-944e-e6d9aa1612bc`,
`8ff7dfae-7529-4718-8609-091eeef19027`, `c2ab0591-cfca-4043-9b2d-2fefb9c139ed`,
`fae91a62-c0db-4166-9041-c8e2a07f5b1d` (term, unchanged) and
`6fdcc57e-de17-49d7-9c3f-0e3b52fb68aa` (whole life, unchanged).

## Re-baselined 2026-09-29 — the enhanced no-lapse guarantee engages on the run path

Until now the enhanced guarantee (`gul_lifetime`, `ulsg_reserve_demo`) never
engaged on the ALM run path:
- **Never switched on:** setup did not call `enable_nlg()`.
- **Never tested:** these products used `standard_ul_cycle()`, which has no
  `EvaluateNoLapseGuarantee` step.

So `nlg_active` stayed false. The actuary directed it be fixed:
- **Setup switches it on:** both setup paths now engage the guarantee
  (`alm_setup::engage_enhanced_guarantee`).
- **The cycle tests it:** a product that declares it gets the step after
  `ApplyPremium`. Nothing else in the cycle moves; `ApplyLapse` stays first.

The required-premium schedule for `gul_lifetime` has no data yet, so the
test's requirement is 0 and the guarantee holds for every such policy.

Only the four portfolio configs moved, and only in the `gul_lifetime` block.
The other 120 gate policies, and the term and whole-life configs, are
byte-identical.

**Attribution:** a dry-run build with `ApplyLapse`'s lapse-zeroing disabled
matched master exactly.
- **Negative-AV protection moves nothing:** no gate `gul_lifetime` policy's
  account value goes negative inside 24 months.
- **All the movement is voluntary lapse set to zero** while the guarantee is
  active. That is the engine's long-standing treatment of an active secondary
  guarantee.

Guaranteed policies no longer surrender, so more stay in force to pay
premiums, incur charges, earn interest and die. `full_portfolio_mapped.json`,
before → after:

| Account | Before | After | Δ | Why |
|---|---|---|---|---|
| `30516530` Surrender benefits | DR 425,314.44 (120 entries) | DR 332,009.94 (96) | −93,304.50 | no `gul_lifetime` surrenders |
| `30514050` AV released | CR 576,261.47 (240) | CR 485,163.49 (216) | −91,097.98 | AV not released on surrender |
| `30516020` Death benefits | DR 1,294,193.89 | DR 1,310,624.28 | +16,430.39 | more lives in force |
| `30411002` Premium income | CR 1,932,628.04 | CR 1,947,808.80 | +15,180.76 | more lives paying |
| `30417541` COI charge income | CR 832,867.24 | CR 844,022.90 | +11,155.66 | more lives charged |
| `30417542` Policy charge income | CR 573,568.00 | CR 575,961.56 | +2,393.56 | more lives charged |
| `30517540` Interest credited | DR 367,097.62 | DR 370,417.42 | +3,319.80 | more account value |
| `00110100` Cash, `30214010` AV, `00619590` offset, memo `30614000` / `30616020` / `30616530` | | | | follow the above |

**Reserves:** the XXX/ULSG dispatch pins (`xxx_axxx_*`, real
`ulsg_reserve_demo` built from its TOML, so on the new cycle) are unchanged.

Re-baselined from runs `60a128e8-70e1-431a-9688-910afe0c0056` (test),
`a23dd920-4ea0-49fc-a6ab-7c76a4027187` (mapped) and
`4522d40f-7cc9-45a1-b044-b0005e3add19` (blocks; the TOML-declared blocks run
`e033bf88-4be8-4425-b4db-abd4dce8bda3` matched it exactly). Re-run clean with
`make ledger-gate` as `14fc93ec-0db9-4242-b349-6d3b0f800db0`,
`8c17977c-2334-4051-8a84-3440fcdd6d3e`, `a86d7d51-23ed-43cf-9015-7d2a94f45d31`,
`ce0da08e-1342-4e4c-9009-8d72583e2f14`, `1f95e3c4-cd67-4ee2-937e-69e181b2136c`
(term, unchanged) and `1dde806b-0b99-4adb-aafb-43516e714a9c` (whole life,
unchanged).

## Re-baselined 2026-09-30 — uncollectable charges; bucketed funds go negative

Two changes, both rulings by the actuary (see `CHANGELOG.md`):
- **Charge income posts what was collected,** not what was assessed. What the
  account value cannot pay goes into one pot, `max(−AV, 0)`. A later
  premium's collection of the pot posts to `30417545`.
- **A bucketed (IUL) fund that cannot pay its charges goes negative.** Before,
  the charge was dropped and the policy stayed in force. Now it lapses with no
  value unless a no-lapse guarantee holds.

Only the three portfolio configs moved. Term and whole life are unchanged.
**Attribution:** with the bucket change switched off, all six configs matched
the previous baselines. So every movement comes from underfunded bucketed
policies (the gate pays 1% premium) now lapsing. `30417545` posts nothing in
the gate.

`full_portfolio_mapped.json`, before → after:

| Account | Before | After | Δ | Why |
|---|---|---|---|---|
| `30411002` Premium income | CR 1,947,808.80 | CR 1,924,572.33 | −23,236.47 | lapsed IUL policies stop paying |
| `30417542` Policy charge income | CR 575,961.56 | CR 567,615.64 | −8,345.92 | fewer lives charged |
| `30516020` Death benefits | DR 1,310,624.28 | DR 1,306,853.56 | −3,770.72 | fewer lives in force |
| `30417541` COI charge income | CR 844,022.90 | CR 842,841.65 | −1,181.25 | fewer lives charged |
| `30514050` AV released | CR 485,163.49 | CR 484,352.73 | −810.76 | less AV to release |
| `30516530` Surrender benefits | DR 332,009.94 | DR 331,284.56 | −725.38 | fewer surrenders |
| `30518500` Maintenance expense | DR 31,371.58 | DR 30,827.19 | −544.39 | fewer lives |
| `30517540` Interest credited | DR 370,417.42 | DR 370,243.55 | −173.87 | less account value |
| `00110100` Cash, `30214010` AV, `00619590` offset, memo `30614000` / `30616020` / `30616530` / `30619500` | | | | follow the above |

Re-run clean on 2026-10-13, after rebasing onto `e4c789e`, with
`make ledger-gate` as `a25e2351-ec65-47fd-ad55-d12481aaccb7` (test),
`86cf5df7-ab31-4ec6-9345-95044086e29d` (mapped),
`43d78ff1-bcaa-4b3b-a788-ed87638a7f77` (blocks),
`50f03062-9106-4474-94e1-0cfa918bfb60` (blocks, TOML),
`c7f5c57f-63f2-4070-9ed3-5904f4b3482a` (term, unchanged) and
`b4c8b062-e7f5-492f-9e71-be312d81c346` (whole life, unchanged).

Re-run clean on 2026-11-02, after rebasing onto `dbec4625` (PR-4 of
ul-march and the October dependency updates), against the new ClickHouse
host `om`, as `585d736e-c9da-4bb9-bda4-9c2d69cb0b04` (test),
`7cd09db3-d458-47da-99ea-3cfd2d0a3af5` (mapped),
`562a7faa-e75b-4994-be66-eaf749540e62` (blocks),
`0256c65c-2131-4c45-ae21-4476949dfcf1` (blocks, TOML),
`564350e8-0cf5-4d45-b42b-ba41494e646f` (term) and
`aa98611b-fb71-414c-b973-fddca23b4268` (whole life).

Re-run clean on 2026-11-02 at master `83c03177`, for the policy-month driver's
T-202/T-305 (term and whole life step on `policy_month::step_month` since
phase 1), as `d6eaf7e9-618f-4811-8a21-5b1e9a73cda6` (test),
`85bb1396-0398-4e96-9b5c-21753175878d` (mapped),
`a842d9fc-3c46-42da-8a01-e688cf1b77bb` (blocks),
`3c086ba1-7a44-467b-ba84-0f0c349aa052` (blocks, TOML),
`e080cba9-c6e4-4b85-a586-8ba95a5ce57c` (term) and
`3cbe6553-752e-4f22-bb47-fcfe444aa9e0` (whole life).

Re-run clean on 2026-11-03 at `b9cf90c2` (branch `feat/iswl-block`), for
spec/iswl T-207: ISWL in the block (`ContractState` on every entry, the
`BlockProduct::Iswl` arm, two new `MonthlyPeriod` fields and migration 32).
No baseline moved, as `db1dabae-8116-4447-8934-982b1e70072e` (test),
`0f217659-91ec-45fe-8f3c-239c1a2d0b22` (mapped),
`12e49787-e87a-4214-a255-001788c7d321` (blocks),
`5e083f81-2fa2-479c-9309-330d41a9c00d` (blocks, TOML),
`00206358-7678-4675-9a79-81b9216afd9b` (term) and
`a7c4a49d-559e-4cc8-a367-3e1e9dca2532` (whole life).
Re-run after the fund-paid premium was taken out of the block's net cash flow
(spec/iswl REQ-204; zero for every other product), no baseline moved:
`22a269d6-add7-4218-ba90-e924c2438c89` (test),
`fac4c4ec-0b27-422d-9123-2a1507236b10` (mapped),
`c9246617-0ab2-45c9-89c6-e3072f4c2fa9` (blocks),
`4543af78-565e-4323-946d-55087cb1138d` (blocks, TOML),
`fccda90a-68fd-4846-b563-2c0e9d802af0` (term) and
`a9694d19-2203-4449-a59a-731441b08950` (whole life).

Re-run clean on 2026-11-03 on branch `fix/block-7702-false-violation`, after the
fixed, VA and departure periods stopped defaulting `tax_7702_qualifies` to false.
The term case no longer records 120 false §7702 violations (5 policies ×
24 months). No baseline moved:
`2eb949cc-72cd-447e-bd92-9ccc0ab4f733` (test),
`2049504d-508e-45d7-9e68-0783130c8dbe` (mapped),
`51f4ddc2-0ac4-4f7b-9e59-52a103228ec8` (blocks),
`cf9cc7c1-8011-4c53-87cf-b15b6c37e1e7` (blocks, TOML),
`2eb3fa86-3e0c-4033-aecc-928463f8d985` (term) and
`0ef658af-ecce-4280-a147-00dd4ca9211c` (whole life).

Seven cases from 2026-11-03, on branch `feat/iswl-demo` (spec/iswl T-301 to
T-303): the ISWL accounts, the GCV memo quantity and the `iswl` product kind,
with a new case `data/configs/iswl_block.json` and its baseline
`alm_ledger_baseline_iswl.tsv`. The six existing baselines did not move:
`590dca45-da79-46e2-a35d-f11bc003abc8` (test),
`eb37c373-d230-4644-aeff-7c4381f45bf9` (mapped),
`5513d26f-d948-4b92-91bd-1b81eaa4a322` (blocks),
`272fa283-424b-41a2-94cf-54e7f156a280` (blocks, TOML),
`a98677b4-e55d-403f-927e-b4843010938c` (term),
`29cdadfa-993c-4983-b310-175d73c31866` (whole life) and
`27a8b95a-b120-45cd-b81b-678f607f0146` (ISWL). The ISWL baseline was taken
from `b72c0eb2-fa92-4653-b049-6b2fa990448e`. Suspense is absent from it. The
COI policy 9206's negative fund could not pay, 8,678.34 over its two premium
months, posts to no account; the 3,241.10 its premiums covered is on
`20417541`. Read from the audited scratch run
`fcd441e8-79fa-4ba2-8525-05a12f849e54`.

Re-run 2026-11-03 on `feat/iswl-demo` after the side fund account was made to
hold the fund (premium in and opening fund from `20514011`, uncollected
charges to `20214090`, ClickHouse migration 33). The six existing baselines
did not move; the ISWL baseline moved only on `20214010` and the two new
accounts, and was re-taken from `a555f585-5fda-4ccb-8fb4-e5c254ba2a62`:
`46d7b4bf-a0b8-4fdc-b182-d69a2a3ef299` (test),
`ea90e9eb-2ab8-4f56-a8a4-d6aea848e50a` (mapped),
`929c6df3-00e9-46df-8528-85cce36d90d9` (blocks),
`6fb8c19a-aaf5-4f29-9f2c-480ca494b068` (blocks, TOML),
`b22c2f8f-b516-4412-9d64-fda78a3ac75d` (term),
`fe686c83-ad36-4af5-8dfc-db84c3b9689e` (whole life) and
`5d03e668-3936-4021-8754-4be32e48ee3a` (ISWL). On the audited scratch run
`c186e125-0977-4004-8492-24150ada1010`, `20214010` closes at 114,076.23
against the policies' month-24 fund of 114,076.21.

Re-run 2026-11-03 on `feat/iswl-cap-and-memo` after two changes. The cap in a
month a fund ends negative became the starting fund, if positive, plus the
premium paid (actuary, 2026-11-03). ISWL's insurance and surrender value in
force moved to `20616020` / `20616531`. The six existing baselines did not
move. The ISWL baseline moved on four accounts only:
- `20417541` up 994.16;
- `20214090` down 994.16. That is policy 9206's month-one fund, now income
  rather than excess.
- `30616020` / `30616530` became `20616020` / `20616531`, with the amounts
  unchanged.

The baseline was re-taken from `42376618-6422-40cc-ac32-06130e96eede`. The
other cases' runs:
- `c2311fa8-2d46-4afe-83a3-b80e1a876ed3` (test)
- `b7aa378f-3438-4096-87c4-2446f65f38da` (mapped)
- `abe10655-e88f-4314-a474-bc5e5dc3e592` (blocks)
- `17c2e359-9583-4dd7-a322-917d7f61fb29` (blocks, TOML)
- `cdd50fae-c32c-4062-b8c4-616408f4739c` (term)
- `ff988ec7-3f58-41c8-add3-9b35a973a617` (whole life)

`20214090` now closes at 6,992.18. That matches the negative fund in force,
6,992.16: `20214010` at 114,076.23 less the floored fund memo `20614000` at
121,068.39. So the uncollected charges empty as the negative fund leaves.

Re-run 2026-11-03 on `feat/iswl-cap-and-memo` after the collection of
uncollected charges was added. A later premium that pays down a negative
fund now collects `20214090` into `20417545`. A negative fund carried in
opens on `20214090`. All seven baselines are identical, because no gate
policy opens negative or dips and recovers. Those paths are covered by
`the_side_fund_liability_holds_the_fund_every_month` and
`a_negative_fund_carried_in_opens_as_uncollected_charges`. Runs:
- `fa2db5dd-af0e-47bb-ae4e-2a3c8a075255` (test)
- `06795ae0-81aa-43e5-90ad-9da7b237966f` (mapped)
- `04c69aa1-70ec-418b-bc58-db56729b4c7d` (blocks)
- `cf5277be-fa83-4e4e-8656-51761610515a` (blocks, TOML)
- `9ef3ecb1-b0bc-4708-9789-1d8c9e6c70e7` (term)
- `96ba45f8-968d-4d73-9bd0-2d1916417990` (whole life)
- `d30bfba4-8903-482d-82f8-d46265333832` (ISWL)

Re-run clean on 2026-11-05 on `chore/drop-pin-utils`, after the lockfile
update that drops `pin-utils` (RUSTSEC-2026-0441): `hyper` 1.8.1 → 1.12.0,
`futures-*` 0.3.31 → 0.3.34. `hyper` carries the `clickhouse` crate's writes,
so the gate checks them end to end. All seven baselines are identical. Runs:
- `2b1e2d91-d4b6-4057-99a2-5a92a1e16460` (test)
- `f3961afc-0f8f-4010-ac55-8dbaf52f5646` (mapped)
- `4b5cb1a2-1961-412b-b90e-a5883c7cebe4` (blocks)
- `ae030e09-fd5a-4be7-95a1-179da42b0591` (blocks, TOML)
- `f485238c-e638-43f6-8118-492adafd2ffc` (term)
- `82227a71-599c-4897-abe2-cc009871edfc` (whole life)
- `2a5e6468-b40c-481e-b403-24d3d8b291fb` (ISWL)

Re-run clean on 2026-11-06 on `feat/par-wl-pr2` (spec/par-wl T-211), after par
WL reached the block: the five new items, the boxed `par_wl` detail and
ClickHouse migration 34 (applied on `om` the same day), and `net_cash_flow`
subtracting cash dividends and deposits paid, zero for every other product.
All seven baselines are identical. Runs:
- `2f978028-059f-427a-8397-fdfaad229a1a` (test)
- `f989325b-5799-430c-85cd-bc8ad2e3cb41` (mapped)
- `e92bffea-becf-461e-9379-9046a811a8f2` (blocks)
- `fb4c6db2-fe95-47ab-a08a-60aa95cd3c81` (blocks, TOML)
- `d42b0ede-8659-4f09-9802-1d882d734fe8` (term)
- `7f4b5a0c-7669-4f88-9035-112e7d6bce49` (whole life)
- `e7156832-2f54-49d0-a92d-33c2f5a16d87` (ISWL)

Re-run on 2026-11-06 on `feat/par-wl-pr3` (spec/par-wl T-303), with par WL's
accounts (T-301) and its demonstration block (T-302), after
ClickHouse moved back. Eight cases: the seven baselines are identical, so the
generator's new refusal of a mapped item whose counterpart has no account,
the `fund_opening_entries` rewrite and the memo flows moved nothing; the par
WL baseline is new (`alm_ledger_baseline_par_wl.tsv`, written from run
`99402e6b-fae8-497b-a2bb-41ce8f499268` and reproduced by the gate's own run).
On it: the journal balances to 0; suspense is absent; dividends of 5,638.77
post to `20518000` by option (cash 538.59, deposit 2,842.66, PUA 1,157.68,
OYT 1,099.84) with the PUA and OYT against `20411003`, never cash; the
deposits on `20218010` close at 12,465.75 against a memo of 12,465.77; the
expected expense, components and face bought reach memo accounts only (`2061xxxx` against `00619590`). Runs:
- `6e8db7fa-d2a2-433e-82e9-5dd9b77a7e91` (test)
- `a31ccd96-cfc2-4335-a78d-6a3433c0c6f4` (mapped)
- `a308d5e6-8f24-40c8-af85-692ecadfe509` (blocks)
- `b8f61f85-0f4d-4664-adc7-4545142e8655` (blocks, TOML)
- `eb7d631f-5467-4b5b-b239-7ef31be1d785` (term)
- `3a31c136-21c8-4e50-be07-6b1c34bf4c72` (whole life)
- `276f64ad-beb8-452c-9bd1-6d1bbe473e83` (ISWL)
- `defbc5ba-6516-4cfe-94e3-4d9563effc37` (par WL)

Re-run 2026-11-06 on `feat/wl-own-exhibit-memos`, after plain whole life's
insurance and surrender value in force moved to its own codes (actuary,
2026-11-06). The whole-life baseline moved on two accounts only, with counts
and amounts unchanged: `30616020` / `30616530` became `20616025` / `20616534`.
The other seven baselines are identical. Runs:
- `03bb2b5e-3cd8-4426-9d1d-06188ec68275` (test)
- `1f80ecf0-b02f-489c-95d0-2789a5f89fdb` (mapped)
- `563874bf-2c6c-4d84-a8f5-e98059a73586` (blocks)
- `72377811-2fdb-4939-909e-7a1cca7821de` (blocks, TOML)
- `0e6b3a28-9429-4a35-8496-090f3bd3b2a1` (term)
- `7c6f910f-3251-43ab-a8ba-55d196cea8f0` (whole life)
- `b82a582c-cd97-4838-b07e-e78dcf5b17ac` (ISWL)
- `9ec223c5-9011-4abf-88b8-728b450fdd6f` (par WL)

Re-run 2026-11-06 on the same branch, after term's insurance in force moved to
its own code. The term baseline moved on one account only, with count and
amounts unchanged: `30616020` became `10616020`. The other seven baselines are
identical. Runs:
- `3852100b-86c9-4af0-ad36-5381358ef4a8` (test)
- `b6d8911b-8736-485f-8716-9a62e6cb7f61` (mapped)
- `0cf63e13-e498-4c7a-b93e-51528c6f1eb7` (blocks)
- `0728f3ae-b7b3-4ab8-9b00-5d64f63e6c06` (blocks, TOML)
- `26f002b0-d956-4143-90ef-d0e9e192be74` (term)
- `edad0b7b-d8e5-46c4-bfdc-7c9d79f6e228` (whole life)
- `c9c4a664-792f-4869-b32d-190752ebef89` (ISWL)
- `fc4d7d71-df79-444f-8c13-c7e1e626cfda` (par WL)

Re-run clean on 2026-11-06 on `feat/policy-loans-pr2` (spec/policy-loans
T-212, NFR-001), after the whole-life loan reached the block: the contract
state, the dispatch, the period fields, cash, the loan asset and the inforce
columns. No product in the gate offers loans, so every new item is zero and
nothing posts. All eight baselines are identical. Runs:
- `b2e34e7e-f1ab-4822-8a6d-eecc3d27481d` (test)
- `e9d2dd6c-05c2-463e-a75c-7d24184a1579` (mapped)
- `5612e2d3-c615-4882-aedf-ad3a7a623a9e` (blocks)
- `564209ba-7677-4c9a-bf97-ca1caf049f70` (blocks, TOML)
- `d524c6a1-27fb-4e55-b9c9-fe8a441a3278` (term)
- `4d26381a-5961-4132-a579-02af560b53e4` (whole life)
- `3166aff9-e3f5-4736-aafb-365acbc4022c` (ISWL)
- `dc6e95c1-dda9-4b65-a7cc-b652e354c101` (par WL)

Re-run 2026-11-06 on `feat/policy-loans-pr3` (spec/policy-loans T-301,
T-303), with the whole-life loan accounts (actuary, 2026-11-06) and the ninth
case, `data/configs/policy_loans_block.json`. The eight existing baselines
are identical: no product they hold offers loans. On the new case:
- the journal balances to 0;
- suspense, and UL's `30112500` / `30612500`, are absent;
- the loans open on `20112500` at 53,050.00 against `20412500`, which is
  Σ (`loan_balance` + `loan_accrued_interest`);
- the asset tracks the memo on `20612500` within 0.07 every month, the gap
  being cent rounding: the asset takes several postings a month, the memo
  one;
- interest of 5,273.15 posts to `20412540`;
- par WL's policy 9602 overloans in month 6.

Runs:
- `9443d24d-f8fb-4595-8a3c-60ef7e13329c` (test)
- `5de40f1a-680e-4209-90ab-34d9abff3f84` (mapped)
- `a7bc1ac6-e504-4c5f-b65d-80ed4bb1538a` (blocks)
- `a0c8a175-19ee-4034-aa75-a546ee2c644a` (blocks, TOML)
- `47ee4f8c-9e79-4bb8-865d-23d9319acafb` (term)
- `63dfe034-8988-420e-80c4-7d1a88ef8012` (whole life)
- `d88995dc-efda-44b4-8a72-62e5ece9dfce` (ISWL)
- `2d3ac64f-31b4-4e46-a954-f556e5ab09c6` (par WL)
- `5c3679e1-326c-4a5b-b736-d733d8102876` (policy loans)

## 2026-11-07 — UL policy loans cash-settled (spec/ul-loans PR-1)

UL's loan step, benefits, period fields and accounts were fixed in place
(#261). No shipped UL product has a loan, so the nine cases must not move,
and none did. The gate was run before the change (T-101) and after (T-110):
all nine per-account breakdowns are identical both times.

Before (T-101):
- `ceff0c3a-ad80-4925-9271-a19172cec7bd` (test)
- `3cbf0ce1-2ff3-4b04-bdc9-f4b075f1f295` (mapped)
- `7ed9299e-c935-45bc-bf83-60d7aaec3f89` (blocks)
- `8fe4d12e-c714-4b31-9d82-e6fb9b3ea827` (blocks, TOML)
- `7f1011b8-9626-403a-8509-b10842ddbaea` (term)
- `421a831c-3caa-4245-839e-51117f6dd6be` (whole life)
- `41ae7e0f-c5f9-4cce-b97a-e57ec7fd8064` (ISWL)
- `168ea0f4-a2f8-400f-a7d3-6e29d582e42a` (par WL)
- `a1ce4f2d-1e8a-42e2-8081-7adc2487e4d8` (policy loans)

After (T-110):
- `ba34b469-1733-4f64-95c3-c6b5e4b41be6` (test)
- `b738f0ca-27a1-4ab8-9b1d-7ef7e1c57e7f` (mapped)
- `7943bfde-75e3-4324-96e6-9c3e3c5df29f` (blocks)
- `5f37b33d-d772-41c8-b19a-680ec1c5f92d` (blocks, TOML)
- `c3e6a382-302d-4ea9-ba28-db04e661eb6e` (term)
- `2cc3ffe0-3e11-44f1-9ff4-fc34863254fa` (whole life)
- `01396628-ff65-4663-8a3e-f002c64253f5` (ISWL)
- `1b8fafd8-4473-4438-ad34-cda5aa4d9bb6` (par WL)
- `6f81d080-0f22-439a-8a0e-fe025d11254f` (policy loans)

## 2026-11-07 — the tenth case: UL policy loans (spec/ul-loans PR-2)

`data/configs/ul_loans_block.json`: two loan variants of `ul_standard`,
under arrears and advance, at 25% utilization (`ul_standard_loan`,
`ul_standard_loan_advance`). The baseline was accepted by the actuary from
run `d8d4dcf6-6300-4d8e-8ee6-e84d1c41a3e7`:
- the journal balances to 0;
- the loans open on `30112500` at 16,800.00 against `30412500`, which is
  Σ (`loan_balance` + `loan_accrued_interest`);
- the loan account tracks the memo on `30612500` within 0.09 in every one
  of 25 months, the gap being cent rounding;
- interest of 1,746.97 posts to `30412540`;
- policy 9703 overloans in month 1, past its CSV, with a 44.78 loss on
  `30512500`;
- suspense holds only `acquisition_expense paid`, which the mapped UL case
  carries too. No loan entry reaches it.

Building the case found a defect in PR-1: a loan larger than its benefit was
released only up to the benefit. The loss posts against cash, so the rest
stayed on the asset, and the loan account ran 44.78 above the memo. The
whole loan is now released, as whole life does.

The gate, all ten cases passing, with the nine older ones identical:
- `c8d6682a-35ae-4a85-ad79-d461c99692a6` (test)
- `04763ac1-dc2a-448b-9339-7cfd6f4bf7eb` (mapped)
- `cf8996c2-1d83-4e42-89a7-93bcd9f72e4f` (blocks)
- `a08712d4-9e5c-440e-b52b-6fbefb52dba1` (blocks, TOML)
- `62a3a231-c2e2-4630-8ac5-51fb58bc6a6a` (term)
- `c508da43-a726-4f5a-ab1e-4717fbe6ee72` (whole life)
- `ddc9894e-0c34-430d-9a48-8733acff236d` (ISWL)
- `c61272ba-9781-4a14-950a-53732d30501e` (par WL)
- `c469c741-712a-49a9-a406-93983433a91f` (policy loans)
- `47c05e05-46d8-4ca7-923b-0e6f5842229c` (UL loans)

## 2026-11-08 — the driver's orders, hooks and rate memo (spec/ul-driver PR-1)

The driver gained three decrement orders, the `opening` / `close` hooks, an
`inforce` argument on `contract_month`, a family-reported premium,
`Ending::Lapses` and a rate memo (`spec/ul-driver` S-0). Nothing calls the
new paths yet, and the driver families keep their order, so all ten cases
must be identical. They are, before (T-101) and after (T-108):

Before: `97d4a5a7-7bc4-4290-9cf9-aa52d81d38fb` (test) … `b7220db8-7aca-4e50-bd52-fa83dddb88c1` (UL loans).

After:
- `da3df569-b32f-4112-8113-9cda709b6203` (test)
- `fde29d0d-58e2-4e7e-b267-105b773d3dee` (mapped)
- `4618342d-ae3c-4e69-8b04-6575c79cfb02` (blocks)
- `d3218625-6c97-48e6-8467-c4906ac82fd4` (blocks, TOML)
- `a9e8e848-f2f4-4c23-95a4-51caa09939f0` (term)
- `d35cb516-7123-48ce-8472-0ca34c1f8782` (whole life)
- `a6eb6b19-6b73-4b1b-94e7-e33744e7279f` (ISWL)
- `717f8408-9c14-4c39-9f21-58cafc8406e0` (par WL)
- `c653c463-6d0c-4890-b087-75ae101a4ede` (policy loans)
- `a8e5b4c3-75bd-472b-98c4-6e5f95e7d5b3` (UL loans)

## 2026-11-08 — the UL family on the driver, proven (spec/ul-driver PR-2)

The UL step bodies moved into `steps.rs`, the named cycles and the UL family
were added, and both are proven against the cycle by the equivalence tests.
No caller uses the family yet (every stepper defaults to the cycle), so all
ten cases must be identical, and they are:

`1d6b6dce-ad15-4d58-9a0c-3d6f99abbdd7` (test), `bbb6df8b-19cb-4923-be54-d9a2e54e1ddc` (mapped), `08ed799a-98ac-4081-b653-eb9662cc275c` (blocks), `52a7da44-37f5-4ad4-aaaa-687d9da189dd` (blocks, TOML), `d24cbd37-2fb7-4432-9342-318185f0e4ee` (term), `29ec0bbc-188a-4f8b-8f84-3a21bef82236` (whole life), `2ee5ada2-8ac4-4d8f-a400-468d0a2a479a` (ISWL), `a7ad121b-9b96-4ebf-8959-6f9c087d08ef` (par WL), `1bb24f97-2c0f-4735-9606-f91074178413` (policy loans), `fca6bfa1-1b15-4e99-acd8-2421401d5b64` (UL loans).

## 2026-11-08 — the block steps UL on the family (spec/ul-driver PR-3)

The block's `step_one_policy` now steps every UL policy on the family
(REQ-301); the reserve firings stay on the cycle until S-4. The five
UL-bearing cases (the four `full_portfolio` configs and `ul_loans_block`)
must be identical, and the other five untouched. All ten are identical:

`28e21b27-03d4-4c8f-98f7-bba6e2d377ef` (test), `906f7c11-676c-47fb-bca3-81abeca0c410` (mapped), `4d1e26af-54b6-4d1c-961f-97cf0b5aa318` (blocks), `b32a2a48-10c4-4087-b7d7-6aabe45c90cc` (blocks, TOML), `ac5ebbc7-763f-4a93-9d79-faaf3b36344b` (term), `7a7e73bd-46a8-4cf2-bbd8-73dff3359c00` (whole life), `93d7fe22-21ca-4ee3-8963-806caac79aea` (ISWL), `649285ec-22b2-49ba-8127-d91ef476ff75` (par WL), `aa4cb215-db74-4274-9b47-416e61fcb8c6` (policy loans), `19dd89b8-2986-48b4-a162-28c87028a26b` (UL loans).

## 2026-11-09 — the family books the driver's decrements (spec/ul-driver T-207)

The UL family books the driver's lapse and death counts instead of running
UL's own decrement steps, through the same bodies the cycle's steps now call.
The block steps UL on the family, so all ten cases must be identical, and
they are:

`c2885f36-1c59-44bb-b06e-62a24e2310e2` (test), `ebc21954-92ca-4b6c-9b49-4b34ddd4cc2b` (mapped), `f18eda14-bbc6-4ce4-866c-4bdfc27a3b46` (blocks), `2e209b31-01e2-4f90-aab1-d4ba273b616e` (blocks, TOML), `40102a69-0114-4b04-9266-49493c586ece` (term), `44f19465-c128-448b-a7b3-e27923798c23` (whole life), `895bb6f5-9d77-4d98-93c5-9f8ae2134489` (ISWL), `cd476306-87d9-427a-b556-2a27fb22d147` (par WL), `043c5b4c-8d26-4e11-b8bb-522ae4206a44` (policy loans), `2ecb978c-e862-4362-9c23-af1883ff3c31` (UL loans).

## 2026-11-09 — an overloan keeps its surrender through a later lapse step

`book_lapse` adds its surrender benefit and AV released instead of assigning
them, so a GUL or death-first cycle's `ApplyLapse` no longer wipes an
overloan's surrender. No shipped product combines those orders with a loan,
so all ten cases must be identical, and they are:

`695348da-2d69-4f22-976b-80b2fcac969f` (test), `853e9b45-8f66-4076-bd04-dcd5233a82ed` (mapped), `10be3b43-b5a4-46f1-919e-501f65103979` (blocks), `69d07616-dbcc-475f-9894-f6977ddf4dbc` (blocks, TOML), `bd4acb2d-7eb8-4e10-8daa-c1fb2fe1d5d2` (term), `7cc69f04-c2c0-4d7f-afb9-277422031069` (whole life), `b66bf917-6e3d-46e6-8cfc-a6e5f85e31b3` (ISWL), `ec577489-6bcb-415a-b608-4baec8f65ba7` (par WL), `4b669e8e-ab63-45cf-bbfb-52b03fe8ce7f` (policy loans), `1852ef20-3525-4bcb-b19a-4b2f220fec9a` (UL loans).

## 2026-11-09 — the illustrations and solves on the family (spec/ul-driver PR-4)

`project_ul*` and `project_ul_for_solve` step on the family. The block's
month is unchanged, so all ten cases must be identical, and they are:

`314d82be-9f1b-47ac-b3a0-ca3d69f59679` (test), `c98b8adb-6ecf-44ef-b9e3-f86d6de95e8b` (mapped), `28178fd8-378b-4c1e-b21f-a13dd944c50f` (blocks), `4834ef70-264d-40b0-9c3a-3f3aafb033eb` (blocks, TOML), `063090d3-46b9-4e41-8504-488c6c1b89f3` (term), `455e68e3-44d4-4122-9b39-57b465d93bf1` (whole life), `138683f2-44ea-4317-b69c-25bc88b17b93` (ISWL), `c735b60e-0cfa-459f-b091-2554153549f3` (par WL), `f32c7782-4ff3-416d-b149-1e619a6a1fc8` (policy loans), `47a422a9-0706-4b94-b34e-7a469cf0889b` (UL loans).

## 2026-11-09 — the reserve paths on the family (spec/ul-driver PR-5)

Every march path steps UL on the family, with UL stating its own mortality
and lapse rates. The block and its reserve firings are UL-bearing, so all ten
cases must be identical, and they are (on `19f8dd14`):

`6f1fa18a-fdee-4fe6-9cb5-7218e6ab1546` (test), `0ae7c953-b8fd-4a88-9b72-475e48139927` (mapped), `be2f63b5-4170-4575-819f-1cbb18c56205` (blocks), `20126503-104d-4a9e-823f-53c15e56d129` (blocks, TOML), `190293f6-248d-45a1-b1b5-931860783a4d` (term), `067d785d-ed39-4138-a46f-1682f1d49ca3` (whole life), `4831138b-c0b2-4b15-96e6-820e4d8f7d45` (ISWL), `356ba21e-f301-4b93-8a66-69441f799096` (par WL), `bfd7288d-9714-445f-96be-5a653fc1d5f5` (policy loans), `5c754bf4-7199-40c9-a2d1-7a5feeef4355` (UL loans).

## 2026-11-09 — UL on its own loop, sharing the kernel (spec/ul-driver PR-6, S-5)

UL steps its own month again, with the decrement primitive shared with the
driver's families; the UL family and the driver's UL-only additions are gone.
All ten cases must be identical, and they are (on `7496155d`):

`661d47e4-ee08-4bf0-b72e-9449193e2569` (test), `adea9b6b-9769-4ea4-893a-e1cb276f9c03` (mapped), `2ab4fa0a-c310-4cba-9e08-db71f0373e12` (blocks), `d7749959-a2a9-4c9d-b86d-bd24087286e5` (blocks, TOML), `1bc73a3c-42b2-4e38-a7f7-5cf7984dd064` (term), `a81abe3a-7b1c-4881-902f-b5896dcae41f` (whole life), `39d07230-d730-4206-8fd8-0ed47c058696` (ISWL), `0ccadfa4-62ca-4ce5-ac70-e4b227cc048e` (par WL), `36c23b67-7565-488e-ad6a-043c63de8120` (policy loans), `ac4135fa-a7c2-42e7-89b4-8ec20efe7974` (UL loans).

## 2026-11-09 — the eleventh and twelfth cases: the variable annuity (spec/va-driver PR-1)

The VA had no ledger-gate case before its month moved onto the policy-month
driver (REQ-101, Q-4). `golden_va_run` (two VA_GROWTH contracts over 36
months, one with the GMDB, with free withdrawals) and `glwb_depletion_run` (the
GLWB contract that runs out and is paid on, 180 months) are baselined on
master (`cdb2f28f`) into `alm_ledger_baseline_va.tsv` and
`alm_ledger_baseline_glwb.tsv`. Suspense (00110190) is absent from both. A
one-in-a-million change to the contract charge rate moved 11 and 10 rows; with
it reverted, both pass.

`1f2f7f64-b1e6-42a9-af0c-135efe4d57b6` (test), `c9910a07-28c7-43f7-8e23-82d35f74bfdb` (mapped), `c1837968-80a6-4afd-801a-6b37bc05d2a2` (blocks), `0a5f9703-fb9c-4532-bba3-40a974c8f6d1` (blocks, TOML), `b6ff8702-ac0b-4c8f-b4e1-e25a5142f4b1` (term), `f793971e-ab7f-4233-8986-5e45b7c8e41f` (whole life), `69be5480-6b50-4e7a-a38e-311e81c4415d` (ISWL), `f41ebaca-e4ed-4152-b50c-c810a5324539` (par WL), `4e607139-5907-473d-ac88-971ccd5b167f` (policy loans), `96b72b02-1330-435c-af45-86098e673d58` (UL loans), `154114ad-351d-4be7-8d82-dffdef44754c` (VA (golden_va_run)), `df86adbc-8459-4117-87e1-dd6c751d847f` (GLWB (glwb_depletion_run)).

## 2026-11-10 — the VA block on the policy-month driver (spec/va-driver PR-3, S-2)

`step_one_va_policy` steps `VaFamily` through `step_month`, and the VA's state
moved from `PolicyState.va` (`VaCarry`, removed) to `ContractState::Va`. All
twelve cases must be identical, and they are:

`ddec76f5-eeab-492d-a4da-527177b785df` (test), `39216812-e465-4c98-a2b2-f6ae6d061f09` (mapped), `1483d2dd-aab6-4c77-9e0a-37caf51b39b1` (blocks), `283fa0e3-c612-4f71-9391-d4ced51bd945` (blocks, TOML), `d2fc8129-c673-4f40-af0e-84bbba45bff5` (term), `54fe6c8f-af69-471b-856e-9664025f72ef` (whole life), `5b74cf24-7bb9-4272-85f3-bd2c0dd190a0` (ISWL), `25dc9025-3105-4cf0-bc53-492703d89ed9` (par WL), `8da14ccc-3d45-46bc-bb12-f6cb7d820bc1` (policy loans), `dbbf36db-4b64-4f5e-abab-ad77b987b836` (UL loans), `e9136555-e676-4349-81b2-f7de7390fc2c` (VA (golden_va_run)), `94673519-a1f7-470e-81ff-c9bdaa8aa9d0` (GLWB (glwb_depletion_run)).

## 2026-11-10 — the thirteenth case: the fixed annuity (spec/fixed-annuity PR-3, S-3)

`golden_fa_run` runs `MYGA_US_S` for 72 months: two new-business contracts
(one on `MYGA_FLOOR_DEMO`, whose 40% year-1 charge binds the MGSV) and two in
force from `FixedAccount` buckets and dated withdrawals.

**The baseline.** It was taken from run `d7d755d9-fd13-4166-8227-8f66e1cbf918`:
- debits equal credits to 0.0000;
- suspense is absent;
- every fund item posts to one of the nine fixed-annuity codes, and none to the VA's;
- the face, surrender-value and lives memos post to UL's `30616020` / `30616530` /
  `30619500`, as the VA's already do. That is raised for a ruling.

**It fires.** A 1e-6 change to the declared rate (run `ad1d9023-df29-47db-8542-36b9db885b0d`)
moved eleven accounts, including `40517546` from 83,279.97 to 83,280.55.

**The gate, all thirteen cases.** The twelve existing cases are identical, and the
FA case reproduces its baseline from a second, independent run:

`4b3e406c-2039-4ba5-8195-007cc69531d8` (test), `9b90ac47-5369-44a0-8ee4-8da7feec8ecd` (mapped), `cf939f6a-c37d-4980-b777-ec7dedd98122` (blocks), `caf7e0f0-8f19-4e46-ad79-e26a0506b193` (blocks, TOML), `833473fb-af75-4c72-84f5-61377a0df5db` (term), `ec86a48b-e239-46a6-bdef-ae2ae565005b` (whole life), `08a035ad-0a5e-4b33-9cdd-bc06f7dffccb` (ISWL), `debc8a08-60ba-48a6-9f85-629d2a3e6fcf` (par WL), `f3c95d59-54a5-457d-a147-5857caee0fd6` (policy loans), `6d8b4405-7c6e-442f-afdd-3086732e2d2b` (UL loans), `1f07ffe8-255b-424f-939e-22dc9b05fa3d` (VA), `8f156cce-bde2-42db-a7bb-8ab6aea2ba42` (GLWB), `33334aa8-a804-42fb-8585-5a6e459dbde9` (FA).

**At the PR's final HEAD**, after `credits_interest` moved to the template, all
thirteen cases are identical again:

`f6714835-9256-4b6c-a56d-af0e234f1318` (test), `0cdb5273-937a-4e84-82d9-657736664dc7` (mapped), `53621e3a-c035-48f2-949e-ee2cd310dc4d` (blocks), `adcf69ee-9244-4ed4-85a0-995cceff181a` (blocks, TOML), `0c561d0d-27ae-4bf5-9d0a-086bb242f6c2` (term), `f2d25a11-ac78-4b1f-9fac-d3071af4958c` (whole life), `c242cc6f-30a4-47e5-8f5b-48a1955d4188` (ISWL), `97741753-9139-4512-a507-c12e32bf3984` (par WL), `291dab21-8f04-4d6a-9d26-f66e2a6ba36c` (policy loans), `46a44895-dfff-4e5d-8a71-b01e7fda2b82` (UL loans), `40ab0518-126b-49a8-82f0-93a044019011` (VA), `64031e64-061e-4af1-897d-4de651fb9470` (GLWB), `42cb86d9-8262-4810-a6d3-4d7f63ca431f` (FA).

## 2026-11-12 — every product's own memo accounts (migration 20261112000000)

Actuary, 2026-11-12: no product but UL posts its memos to UL's `30616020` /
`30616530` / `30619500`. Eight cases moved, **on memo accounts alone, with entry
counts and amounts unchanged**. They were re-baselined from the gate's own runs:
- **term** (`dd5c3994-9eff-4d68-93fe-1345afac2018`): `30619500` → `10619500`;
- **whole life** (`04b0fc17-063b-4852-8ba3-e27d22a0f838`): `30619500` → `20619505`;
- **ISWL** (`d9fdf0bf-925a-4558-a6ea-32552b67b33c`): `30619500` → `20619500`;
- **par WL** (`32c24b74-647e-4924-8325-f4ffee52c934`): `30619500` → `20619504`;
- **policy loans** (`207ccb5c-31be-4c56-92ce-300e421cdcd1`): `30619500` (75 entries, 7 / 1.47)
  splits into `20619500` (25, 2 / 0.24), `20619504` (25, 2 / 0.99) and `20619505` (25, 3 / 0.24);
- **VA** (`b51f0b97-a83c-4518-bfd1-6f088e83dc15`) and **GLWB** (`0657fc32-89a1-4541-b172-b80e801a4a72`):
  `30616020` / `30616530` / `30619500` → `40616020` / `40616530` / `40619500`;
- **FA** (`20be42ae-0ca4-457d-a4fe-9f6a17335d5f`): the same three → `40616021` / `40616531` / `40619501`.

The five UL cases are identical. The FA case now states `prior_month_earned`
(T-303's refusal), which is what it renewed at before, and is otherwise unmoved.

**The gate against the new baselines, all thirteen identical:**

`cb09919b-7108-4e40-b449-cb03d93506ee` (test), `1f1c7c4e-4d58-46ea-b993-97dc3ecd0d85` (mapped), `baa4872e-7ed0-4192-9c97-67a1634668a7` (blocks), `12b857ef-4eba-4acb-b83e-8378beca902d` (blocks, TOML), `14213584-e517-4f83-94d1-217173b0cf2d` (term), `fa644907-741f-4399-9974-37aeb201abb6` (whole life), `488e6fc1-7d7c-4a97-9dfc-8e70d6488c46` (ISWL), `29e07cbf-47ef-4919-b990-277f404f4009` (par WL), `2cc8ffd8-fa89-46dc-aef1-4e1c4817784c` (policy loans), `76f7b6b5-3903-47ea-bda4-990f0a16a634` (UL loans), `7807fbaf-512e-4e58-bfd0-414bff1b93f8` (VA), `5a868b6e-2dcb-465d-bee7-59ac74a8388a` (GLWB), `2221667b-93af-4f3c-91dd-aea553fc96e9` (FA).

## 2026-11-26 — implicit default mapping baseline & bucketed UL loan spread fix

Two baselines re-pinned after post-`436fbe50` fixes (11 other cases unchanged):

1. **`full_portfolio_test.json` → `tests/golden/alm_ledger_baseline.tsv` (run `5f1e9217-a72e-4a54-96cf-851b0560dd29`, DR = CR = 115,451,966.47, imbalance 0).**
   Commit `2682428c` (PR #332) retired `FALLBACK_ALM_ACCOUNTS` and defaulted omitted `product_mappings` to `config/product_mappings.toml`. As expected, this run is byte-for-byte identical to `tests/golden/alm_ledger_baseline_mapped.tsv`; keeping both configs verifies that implicit default discovery matches explicit `product_mappings`.

2. **`ul_loans_block.json` → `tests/golden/alm_ledger_baseline_ul_loans.tsv` (run `01cbe9ef-6c2d-4026-8f6d-f0e5b138b797`, DR = CR = 2,229,945.87, imbalance 0).**
   Commit `53aeb047` (PR #296) began persisting `MaintainPolicyLoan`'s `loan_spread_diff` into `state.buckets`, exposing a rate mismatch: `CreditInterest` credits `FixedHolding` buckets at `FixedHoldingBucket::effective_monthly_rate` (4.00% on `data/inforce/ul_loans_buckets.csv`), whereas `MaintainPolicyLoan` subtracted `context.credited_rate` (the bond-portfolio earned rate: 4.50% in month 1, ~3.768% in months 2–24). Fixing `step_maintain_policy_loan` to subtract `effective_fixed_holding_rate` eliminates the phantom spread (0% net spread when `FixedHolding` and `loan_credited_rate` are both 4%), including policy 9703's month-1 overloan loss on `30512500` (44.78 → 40.93).

   - Same 22 accounts and entry counts; `00110190` suspense unchanged (`2`, `657.5`, `0`); `30412500` opening loans unchanged (`16,800`).
   - `30112500` net (`28,793.90 − 11,140.98 = 17,652.92`) tracks `30612500` memo (`24,284.22 − 6,631.35 = 17,652.87`) within `0.05`.

   | Account | Before | After |
   |---|---|---|
   | `00110100` Cash | DR 43,503.48 / CR 35,267.36 | DR 43,503.44 / CR 35,266.62 |
   | `00619590` Statistical Offset | DR 345,930.61 / CR 1,754,339.03 | DR 345,930.18 / CR 1,754,335.54 |
   | `30112500` Policy Loans | DR 28,794.75 / CR 11,141.02 | DR 28,793.90 / CR 11,140.98 |
   | `30214010` Policyholder AV | DR 27,637.24 / CR 4,722.16 | DR 27,641.06 / CR 4,722.16 |
   | `30412540` Loan Interest | CR 1,746.97 | CR 1,746.87 |
   | `30512500` Overloan Loss | DR 44.78 | DR 40.93 |
   | `30514050` AV Released | CR 13,015.06 | CR 13,018.88 |
   | `30516530` Surrender Benefits | DR 11,926.36 | DR 11,930.22 |
   | `30612500` Loan Memo | DR 24,285.42 / CR 6,631.78 | DR 24,284.22 / CR 6,631.35 |
   | `30616530` CSV Memo | DR 50,931.04 | DR 50,928.75 |

**The gate against the new baselines, second independent run, all thirteen identical:**

`3a497aec-26e7-4398-b275-a1e78654adc1` (test), `9a0379b3-5a6a-4bbe-a0b3-fdd903495a49` (mapped), `b09832bd-8658-4157-9250-58069fdb3c29` (blocks), `b63a73bf-009c-434b-a5e2-2171199f148a` (blocks, TOML), `31ba6b1c-4fc2-42f5-a643-c4228e92a049` (term), `d894a9f7-e77e-40d7-9c70-8d1518af0895` (whole life), `6927cd97-e541-468d-ac48-2bb2aa2e6c88` (ISWL), `fddaaab9-8fc2-4dbd-9aca-510018c26b63` (par WL), `704654d2-ffeb-4be3-8267-e6f9c2736313` (policy loans), `8772f3ca-40f6-4c00-935a-93d0c3e0bb27` (UL loans), `6dda7f25-fb29-4290-b4cf-16afe3a5f278` (VA), `bd4e43ae-bf81-4afc-830f-9ee5e1a0ae3b` (GLWB), `edc3f382-4b47-4280-ada8-342389327a09` (FA).

## 2026-11-26 — two-pool loan spread included in `interest_credited`

`MaintainPolicyLoan` (`flexible-engine/src/steps.rs`) adjusted `state.account_value` / `state.buckets` by `loan_spread_diff` without adding `loan_spread_diff * n` to `period.interest_credited`, leaving `MonthlyPeriod.interest_credited` and the ledger's `30517540` / `30214010` entries understated by the unbucketed two-pool spread differential (`+3.20` on `ul_loans_block.json`'s unbucketed policies `9701` and `9704`, where `loan_credited_rate = 4.00%` differs from `context.credited_rate`).

Re-baselined `tests/golden/alm_ledger_baseline_ul_loans.tsv` from run `d8e3d01c-c44a-41d2-82f3-81b80c4423a5` (DR = CR = 2,229,949.07, imbalance 0; 12 other cases unchanged):

- Same 22 accounts and all entry counts unchanged; `00110190` suspense unchanged (`2`, `657.5`, `0`); only `30214010` CR and `30517540` DR moved, by the identical `+3.20`.

| Account | Before | After |
|---|---|---|
| `30214010` Policyholder AV | DR 27,641.06 / CR 4,722.16 | DR 27,641.06 / CR 4,725.36 |
| `30517540` Interest Credited | DR 4,722.16 | DR 4,725.36 |

**The gate against the new baseline, second independent run, all thirteen identical:**

`78d30503-c99a-4d87-b24c-0eb5ff06c242` (test), `0f826490-f20f-4b23-bff7-50c59994a13c` (mapped), `f3e4c057-7e75-4387-b96d-4a5854c32f86` (blocks), `dbf5a119-21eb-4426-a428-7a96b64f1a4b` (blocks, TOML), `0d476dfe-8192-457b-9e4a-d11d78aea31d` (term), `d0e3e2e9-6fe7-4486-9e5f-5ebf21877b5a` (whole life), `d2a016c1-7456-4189-8b98-91834e1b512d` (ISWL), `ca6328e6-a999-4f7a-ae56-c9d22af43f94` (par WL), `63e6ebba-888e-4531-b736-944fb940aa13` (policy loans), `9b42c337-c69a-4780-bd00-da8de57e17b1` (UL loans), `89ce29ef-a625-411e-8bb2-0d056dafc4df` (VA), `34019ff6-3c0f-4d57-a2ed-200c800a8dad` (GLWB), `25812f6b-8b89-418a-85d2-4db531e2e188` (FA).


