# Variable Annuity

Spec: [spec/variable-annuity/](../../spec/variable-annuity/). The port of
JIPF's VA v1 (issue #159), on RIPS's own seams. Accumulation only: no VM-21,
no CARVM, no living benefits, no unit ledger, no fixed-account sleeve, no
MGSV or MVA, no annuitization.

## What it is

A deferred annuity with one account value that grows with a separate-account
fund menu, pays contract-level M&E and administrative charges, allows a free
withdrawal each policy year with a surrender charge on the excess, and pays
the account value on death (or a return-of-premium floor when that rider is
elected). No cost of insurance, no net amount at risk, no corridor, and no
premium after the single consideration at issue.

## Where it lives

- **The chassis** — the month is `DeferredAnnuityFamily` in
  `actuarial-math/src/policy_month/deferred_annuity.rs`, a family on the
  policy-month driver (`step_month`, ADR-005 phase 4, `spec/va-driver`),
  shared with the fixed annuity (`spec/fixed-annuity`,
  [fixed_annuity.md](fixed_annuity.md)). A VA's crediting is
  `Crediting::SeparateAccount`. The product's
  declaration (`DeferredAnnuitySpec`, the riders, the cadence) is in
  `actuarial-math/src/annuity/deferred.rs`. Both are in `actuarial-math` for
  the fixed march's reason: the block names them through `insurance-core`,
  they are built from primitives, and a VA is not universal life.
- **The declaration** — `[products.<CODE>]` in `config/product_mappings.toml`
  with `kind = "variable_annuity"` and its `params`, the way term and whole
  life are declared. There is no UL TOML for a VA. The reference product is
  `VA_GROWTH`.
- **The block** — `BlockProduct::DeferredAnnuity`. The block steps a VA
  policy through the family, with its state in
  `ContractState::DeferredAnnuity`. It takes
  no credited rate for it (the growth is the fund's, not the general
  account's), runs no inner loop for it, and reports `Σ account value × in force` under the basis name `account_value`
  (provenance `struck`).

## The month, in order (DEC-2)

1. **Free-withdrawal counters (DEC-5).** At policy month 1 and each
   anniversary the base resets — the consideration in year one, the account
   value after — and the year's allowance is `free_withdrawal_pct × base`.
2. **Elective withdrawal (DEC-4).** `W = utilization × allowance_remaining`,
   capped at the account value; the surrender charge applies to the excess
   over the remaining allowance at the policy year's rate. With the GMDB
   elected, its base falls pro rata.
3. **Growth (DEC-3).** Per option `(1 + g_m)(1 − e_m)`, allocation-weighted,
   then the contract-charge factor `1 − (me_rate + admin_rate)/12`. On a
   contract that declares a rebalancing cadence the weighting is over the
   policy's OWN split rather than the target — see *Rebalancing* below. `g_m` is
   the option's gross monthly return — the deterministic menu's annual rate
   to a month, or the month's value on a scenario's asset-class path —
   and `e_m` the option's monthly fund expense. Growth can be negative; the
   account value cannot go below zero.
4. **GMDB fee (DEC-6).** When elected, `fee_rate / 12 × base`, capped at
   the account value.
5. **Benefits and decrements (DEC-1).** Death benefit = the account value,
   or `max(AV, base)` when elected. Cash surrender value = the account
   value less the charge on `AV − allowance_remaining`. Then `q_m` and `w_m`
   on the fixed march's conversion, deaths first.

Every flow is an expected amount: in force × the contractual amount.

**DEC-3 is not the VUL path's `vul_net_rate`.** The VUL path nets an
option's gross return by `(1 + g)/(1 + e) − 1` on the UL cycle; the VA
applies `(1 + g)(1 − e)`, lifelib's unit accrual and JIPF's. They differ at
second order. The VA keeps its own so the contract charges stay separable
for the ledger, and the VUL path is untouched.

## Declaration

```toml
[products.VA_GROWTH]
kind = "variable_annuity"
inforce_types = ["VariableAnnuity"]

[products.VA_GROWTH.params]
me_rate = 0.0120
admin_rate = 0.0015
surrender_charge = [0.07, 0.06, 0.05, 0.04, 0.03]   # by policy year; 0 beyond
free_withdrawal_pct = 0.10

[products.VA_GROWTH.params.gmdb]
elected = false            # default off
fee_rate = 0.0040

[[products.VA_GROWTH.params.investment_option]]
class = "Equity"           # AssetClass::parse
expense = 0.0065           # annual fund expense
return = 0.08              # annual gross, deterministic menu

[products.VA_GROWTH.params.allocation]   # the TARGET allocation
Equity = 0.60
FixedIncome = 0.40

# How often the split returns to that target. Optional; "monthly" is the
# default and is what every product did before the key existed.
rebalancing = "never"      # monthly | quarterly | annual | never

[products.VA_GROWTH.accounts]            # the annuity family, AA = 40
policy_liability = "40214010"
# ...

[[products.VA_GROWTH.valuation_bases]]
name = "best_estimate"
assumption_set = "va_growth_best_estimate_2025Q1"
```

Refused at load: allocations not summing to one, an option class that does
not parse, an allocation off the menu, a negative rate or charge, a
surrender-charge entry or `free_withdrawal_pct` outside `[0, 1]`, and a
`rebalancing` value that is not one of the four — a misspelt cadence must not
read as the default, because it would give the author the exact opposite of
what they asked for with no signal.

## Rebalancing

A contract's account value is spread across subaccounts that grow at different
rates. What happens to that split is a **contract term**, and the product says
which:

| `rebalancing` | The split returns to target |
|---|---|
| `monthly` (default) | every month |
| `quarterly` | policy months 1, 4, 7, 10 — the **contract** quarter, from issue |
| `annual` | the contract anniversary |
| `never` | once, at issue; the market moves it thereafter |

**The reset happens BEFORE the month's growth**, so the policyholder is at
their chosen allocation for the whole of the month the contract says they are
rebalanced in. Both this and the contract-quarter anchor are contract readings
rather than engineering choices; they are recorded in
`training-data/decisions/` as
`separate-account-rebalancing-oq-a` and `-oq-b`.

**Everything except growth is pro rata.** The premium, the withdrawal, the
contract charges and both rider fees all scale every subaccount by the same
factor, so **only growth moves the weights** — which is what makes the cadence
the whole of the story. It is also lifelib's own convention, stated in its
`sa_pp_at` docstring.

**`monthly` keeps the blended arithmetic** rather than reproducing it through
the general path. `Σ sa(1+g)(1−e)` and `AV × Σ w(1+g)(1−e)` are the same
number in exact arithmetic and not in floating point, so a product that
declares nothing is byte-identical by DISPATCH rather than by luck. It also
allocates no per-subaccount state at all.

**What it is worth.** On the shared lifelib reference cell, ten years, the
cadences order `never > annual > quarterly > monthly` — rebalancing sells
whatever grew fastest, every time it fires. `VA_US_S` on `monthly` ends
**1.26% below** `VA_US_S_DRIFT` on `never` over the product's level returns,
and 0.84% below lifelib's own realised path
(`docs/products/lifelib_va_us_s.md`).

**A target is not a position.** `[params.allocation]` is the target; an
in-force policy's opening split comes from the extract's `SeparateAccount`
buckets, which may already be off target. Those were one field doing two jobs
until `spec/separate-account-rebalancing` T-104 separated them — which moved
in-force VA account values by up to 0.5% over 24 months, because the blended
path had been growing in-force policies on their extract-day weights rather
than on their target. One thing it does not fix: the product's allocation is
its DEFAULT for new business, and an in-force policyholder's actually-elected
target is not in the extract at all.

## Assumptions

The product's `best_estimate` bundle supplies the mortality (with its
adjustments) for `q_m`, the lapse table for `w_m` (full surrender), and
`[behavior.withdrawals].utilization` for the elective withdrawal — the one
product that reads that section. The reference bundle's mortality is the
2012 IAM Basic table as published, improved **generationally** with
Projection Scale G2:

```toml
[mortality]
table       = "2012_iam_basic_anb"
improvement = { scale = "scale_g2", base_year = 2012 }
```

Each policy's rate carries the improvement from 2012 to the calendar year it
attains the age, which is how annuitant mortality is stated. It replaced the
static `2012_iam_basic_g2_2026` table (every age improved to 2026 whatever
year it is reached) when the engine gained generational improvement —
`spec/generational-mortality-improvement`, which closed OQ-1 here. The static
table is kept for comparison: the two agree in policy year one for a 2026
issue and diverge by about 1.4% a year after it, and a cohort issued before
2026 was over-improved by it.

The 2012 IAM Period table is landed too (`2012_iam_period_anb`) and takes the
same declaration when a statutory basis needs it — the VM-22 basis is the
Period table with Scale G2, generational:

```toml
[mortality]
table       = "2012_iam_period_anb"
improvement = { scale = "scale_g2", base_year = 2012 }
```

**Utilization** applies to the *remaining* allowance each month, so 0.5
draws half the allowance in the first month of the year, a quarter in the
second, and nearly all of it within the year. A level monthly draw is the
alternative reading; see OQ-4 in the spec's task list.

## The GLWB rider

`spec/glwb-rider`. Declared on the mapping section and, when elected, the thing
that drives the contract's withdrawals:

```toml
[products.VA_GLWB.params.glwb]
elected              = true
fee_rate             = 0.0125      # a year, on the benefit base
fee_frequency        = "quarterly" # rate/4 on each contract quarter
withdrawal_start_age = 70
for_life_min_age     = 60

[[products.VA_GLWB.params.glwb.gawa]]
age_from = 70
pct      = 0.0575
```

**The benefit base** (the Guaranteed Withdrawal Balance) opens at the premium.
In v1 it only falls: the roll-up bonus, the Bonus Base, step-ups and the GWB
Adjustment are v2.

**The guaranteed amount** is the grid's percentage of the base, the percentage
read **once**, at the attained age of the first withdrawal, and fixed from then
on. The amount itself is level — only an excess withdrawal reduces it — so a
policy taking exactly its guarantee holds a level payment while the base runs
down underneath. That is what lets the stream outlive the base.

**The withdrawal** is taken at the first month of each contract year from the
starting age. It is exempt from the withdrawal charge however much of the free
allowance is left, and does **not** consume that allowance: the two answer
different questions, and the free allowance is what an *excess* withdrawal is
measured against (actuary, 2026-09-17).

**An excess** — above what is left of the year's guarantee — reduces the base
and the guaranteed amount proportionally, and the order decides the answer:

```
N = the guaranteed portion   → base −= N, dollar for dollar, FIRST
CV_pre = AV_before_withdrawal − N
E = the excess               → base ×= (1 − E / CV_pre)
```

Computing the factor against the account value *before* the guaranteed portion
comes out gives a different base and a different guaranteed amount. On a
100,000 base with a 5,750 guarantee and a 20,000 withdrawal the two readings
are 78,308.61 and 79,327.08.

**Depletion.** When the account value reaches zero with the rider in force the
contract enters an absorbing depleted state and **stays on the books** — the
termination rule of DEC-7 gains a third clause, because terminating a depleted
contract is precisely what the guarantee exists to prevent. The insurer then
pays the guaranteed amount at the first month of each contract year: for life
where the issue age reached `for_life_min_age`, otherwise until the base is
exhausted, the last payment truncated to what remains. A depleted contract's
death benefit is zero and no rider fee accrues.

**The ledger.** The fee posts to `40417544` (sub-account `glwb`, beside the
GMDB's) against the account value. The payment posts to `40517000` against
**cash** — it is the insurer's own money and there is no account value left to
reduce, which is why it is not `withdrawal_amount`.

`VA_GLWB` is the reference cell with the rider elected; `VA_GLWB_STRESS` is the
same cell on a sustained falling market, where the account actually runs out
(`data/sample_runs/glwb_depletion_run.json` — seven payments from month 97).

## Rider Extensions (`spec/va-rider-extensions`)

Contract spec: [docs/specs/va_rider_extensions.md](../specs/va_rider_extensions.md).

Both `[params.gmdb]` and `[params.glwb]` accept optional composable extensions
(all defaulting to prior behavior so shipped products remain byte-identical):

- **`growth`** — how the guaranteed benefit base evolves on contract
  anniversaries after month 1:
  - `"return_of_premium"` (default) — static base.
  - `{ kind = "roll_up", rate = 0.05, cap_multiple = 2.0, stop_age = 85, stop_on_withdrawal = false }` — compound annual roll-up.
  - `"step_up"` or `{ kind = "step_up", frequency = "annual", stop_age = 85 }` — periodic ratchet to `max(base, AV)`.
  - `{ kind = "greater_of", rollup_rate = 0.05, ... }` — greater of roll-up and step-up.
- **`fee_basis`** — `"benefit_base"` (default) or `"account_value"` (AV-based rider charges), assessed on `fee_frequency` (`"monthly"`, `"quarterly"`, `"annual"`).
- **`finite_balance = true`** on `[params.glwb]` — models a finite-balance **GMWB**, separating the growing withdrawal-rate base (`gwb`) from the remaining cumulative withdrawal pool (`gmwb_balance`), with transition-month shortfall funding into `glwb_payment` and per-policy `inforce_va` / CSV rate overrides.
- **`[params.gmab]`** — Guaranteed Minimum Accumulation Benefit (`fee_rate`, `fee_frequency`, `fee_basis`, `growth`, `default_term_years`, `auto_renew`). At per-policy `maturity_date` (or `default_term_years`), if `AV < gmab_base`, insurer credits `gmab_topup` into AV (`DR 40517000 / CR 40214010`) and rescales subaccounts while keeping the contract in force; if `AV >= gmab_base` and `auto_renew = true`, resets `gmab_base = AV` and rolls maturity forward.
- **`[params.gmmb]`** — Guaranteed Minimum Maturity Benefit (`fee_rate`, `fee_frequency`, `fee_basis`, `growth`, `default_term_years`). At maturity, pays `max(AV, gmmb_base)` on `maturity_benefit`, releases EOM account value via `av_released_at_maturity`, and retires the contract.

Phase 1 + Phase 2 VAMC benchmark products (15 products / 30,000 contracts in Postgres `load_id = 2`): `VAMC_DBRP/RU/SU`, `VAMC_WBRP/RU/SU`, `VAMC_DBWB`, `VAMC_ABRP/RU/SU`, `VAMC_DBAB`, `VAMC_MBRP/RU/SU`, and `VAMC_DBMB` (`data/sample_runs/vamc_va_phase2_db_run.json`).

## Growth source

The policy entry carries a `VulReturnAssumption` built from the menu's gross
returns and the policy's allocation. On a scenario run the scenario runner
replaces it with the scenario's asset-class path, exactly as for VUL; the VA
adds nothing to that seam.

## New business and in force

New business: a `contracts.csv` row whose `annual_premium` is the single
consideration (`face_amount` is unused and may be 0). In force: the row's
account value and allocation come from the extract's `SeparateAccount`
buckets (`fund_buckets.csv`, value share per class), as for VUL; the row
still carries the original consideration in `annual_premium`, which the
chassis collects only on policy month 1. The carry opens on the extract's
account value: the free-withdrawal base, this year's allowance, and the GMDB
base when the rider is elected (OQ-3). Sample: `data/inforce/va_inforce_*.csv`
with `data/sample_runs/golden_va_inforce_run.json`.

## Ledger

Family `40` accounts (`docs/architecture/chart_of_accounts.md`), through the
existing transaction generator:

| flow | debit | credit |
|---|---|---|
| consideration | cash | `40214010` account values |
| fund growth, rising month | `40517540` growth credited | `40214010` |
| fund growth, falling month | `40214010` | `40517540` (the VUL swap: the same two sides, negative amounts) |
| M&E, admin, GMDB fee | `40214010` | `40417542` contract charge income |
| withdrawal | `40214010` (gross) | cash (net) + `40417543` surrender-charge income on the excess |
| death claim | `40516020` | cash; and `40214010` / `40514050` for the account value released |
| full surrender | `40516530` (net) | cash; and the release as above |

The charge on a full surrender stays inside the release, as for UL. The
memo series (insurance in force, lives) is block-level and posts to the UL
family's memo accounts; `40614000` carries the account-value memo.

## The mortality tail

A deferred annuity does not mature at an age, so nothing in the contract ends
it — **mortality does**. Stated rates are honoured to attained age 120, then
the last honoured rate grades to 1.0 over five years, so no annuitant survives
attained age **125**.

That is a mortality rule, not a product term: a VA declares no limiting age and
does not need one. The UL chassis's `maturity_age` is a different thing — a
contract endowing and paying out, not a life ending.

Full reasoning, the calibration behind the numbers, and the two weaker answers
that were tried first: [the mortality tail](../reference/mortality_tail.md).

## Composable Rider Extensions (`spec/va-rider-extensions`)

In addition to return-of-premium `GMDB` and lifetime `GLWB`, `[products.<CODE>.params]`
supports orthogonal rider primitives across all five VA guarantee families:

- **Benefit-base growth** (`growth = "return_of_premium" | "step_up" | { kind = "roll_up", rate = 0.05 } | { kind = "greater_of", rollup_rate = 0.05 }`) with optional `cap_multiple`, `stop_age`, `stop_on_withdrawal`, and `frequency`.
- **Fee basis & cadence** (`fee_basis = "benefit_base" | "account_value"`, `fee_frequency = "monthly" | "quarterly" | "annual"`).
- **Finite-balance GMWB** (`finite_balance = true` on `[params.glwb]`): separates the withdrawal-rate base (`gwb`) from the remaining cumulative guarantee pool (`gmwb_balance`) with maturity lump-sum settlement.
- **GMAB** (`[params.gmab]`): `default_term_years`, `auto_renew`; credits `gmab_topup` (`40517000` vs `40214010`) when ITM at maturity, or resets base and extends `maturity_month` when OTM with `auto_renew = true`.
- **GMMB** (`[params.gmmb]`): `default_term_years`; settles $\max(\text{AV}, \text{gmmb base})$ at maturity, releases `av_released_at_maturity` (`40514050`), and retires.
- **GMIB** (`[params.gmib]`): `default_term_years`, `guaranteed_rate`, optional `valuation_discount_rate`, and `settlement = "lump_sum_pv" | "life_annuity_stream"`; computes $\ddot{a}_{x+T}(r)$ from the policy's mortality table and pays `gmib_payment` (`40517000` vs Cash).

See [`docs/specs/va_rider_extensions.md`](../specs/va_rider_extensions.md) and
[`docs/products/vamc_va_benchmark.md`](vamc_va_benchmark.md) for the complete
19-product VAMC benchmark catalog and accounting map.

## Out, by decision

VM-21 (CTE70, standard projection, alternative method), CARVM, AG 33,
AG 35, VM-22; HQAV; a unit ledger, transfers; a fixed-account sleeve, Model
#805 MGSV, any MVA; dynamic lapse; flexible premium. Registered Index-Linked
Annuities (RILA / NAIC ILVA, #158) now sit on this same deferred-annuity
chassis; see [`docs/products/rila.md`](rila.md).
