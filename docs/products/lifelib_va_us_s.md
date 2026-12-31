# VA_US_S — the shared variable-annuity reference cell

RIPS and [lifelib](https://lifelib.io) both model a US variable annuity.
`VA_US_S` is one contract declared the same way in both, so a mechanic can be
looked at side by side: lifelib's `uslib` reference model
(`lifelib/libraries/uslib/products/variable_annuity/`), **model point 8**.

This is a *shared example*, not a tie-out. The two engines differ in ways set
out below, and nothing here asserts that their numbers agree.

## The cell

| | |
|---|---|
| Issue age / sex | 60, male, single life |
| Premium | $100,000, single |
| Funds | 60% equity, 40% fixed income |
| Fund expense | 0.95% equity, 0.65% fixed income, annual |
| Base contract charge | 1.30% a year — M&E 1.00% + administration 0.30% |
| Withdrawal charge | 8.5 / 7.5 / 6.5 / 5.5 / 5.0 / 4.0 / 2.0 / 0% by completed year |
| Free withdrawal | 10% a year |
| Death benefit | the greater of the account value and premiums paid |
| Withdrawals | **none** — model point 8 never withdraws |
| Gross return | 0.50% a month equity, 0.20% a month fixed income |

lifelib tags every parameter with its provenance: `[S1]`–`[S8]` are filed
prospectuses, `[std]` a value lifelib chose itself. The tags are carried into
the comments on `[products.VA_US_S]` in `config/product_mappings.toml` so the
source of each rate travels with it.

## Running it

**RIPS** — a 120-month projection of the one contract:

```bash
./target/release/rips-engine run \
    --config data/sample_runs/lifelib_va_us_s_run.json \
    --data-dir data --output-dir output
```

The mechanics are tested without a database by
`actuarial-math/tests/lifelib_va_us_s.rs`, which reads the shipped declaration
rather than restating the rates:

```bash
cargo test -p actuarial-math --test lifelib_va_us_s
```

**lifelib** — `modelx` lives in lifelib's own virtualenv, so run its
interpreter rather than the system one:

```bash
cd /path/to/lifelib
.venv/bin/python lifelib/libraries/uslib/products/variable_annuity/run.py 8
```

It prints the worked-example month, the guarantee bases at the first ten
anniversaries, and the first twelve months of cash flow.

## What each side holds

| lifelib | RIPS | |
|---|---|---|
| `model_point_table.csv` point 8 | `data/inforce/va_us_s_policies.csv` | the contract |
| `product-spec.md` charge tables | `[products.VA_US_S.params]` | the rates |
| `fund_table.csv` | `[[products.VA_US_S.params.investment_option]]` + `[...params.allocation]` | the fund set |
| `cdsc_table.csv` | `params.surrender_charge` | the withdrawal charge |
| `return_scenario.csv` base rows | the options' `return` | the gross return |
| `mort_table.csv` | `data/assumptions/use-cases/va_us_s_best_estimate.toml` | mortality — **different tables**, see below |

RIPS states the return annually because its deterministic menu is annual:
`0.06167781186449828 = (1.005)^12 − 1` and `0.02426576794540325 = (1.002)^12 − 1`,
so the monthly rate the chassis derives is lifelib's own to the last bit.

## The account value is the same arithmetic

Checked over all 120 months, not assumed. Each month of lifelib's own scenario,
seeded with lifelib's own opening value and subaccount split, is reproduced by
the RIPS chassis to within **1.3 × 10⁻¹⁰** — floating point, not a difference.
`the_monthly_path_ties_to_lifelib_month_by_month` asserts it to the cent
against `data/reference/lifelib/va_us_s_point8_path.csv`.

The comparison is per month rather than cumulative because lifelib cancels
units for the GLWB and roll-up GMDB rider fees that RIPS does not model. Its
`BEF_FEE` timing — after growth and the base contract charge, before those fees
— is the same point in the month a RIPS step ends at, so seeding each month
from lifelib's own opening value leaves exactly the arithmetic both engines
claim to do.

lifelib's run prints a worked example at policy month 27:
a contract holding $110,000 split 66,000 / 44,000, that month returning +1.20%
on the equity subaccount and −0.30% on the fixed-income one, is worth
**$110,463.56** after growth and the base contract charge (before the rider
fees RIPS does not model). Feed the RIPS chassis the same month and it gives
110,463.56 — `the_worked_example_month_ties_to_the_cent` asserts it.

One convention has to be restated first:

| | lifelib | RIPS |
|---|---|---|
| Annual fund expense → monthly | `e / 12` | `(1 + e)^(1/12) − 1` |
| Annual contract charge → monthly | `c / 12` | `c / 12` |

Both were identified by fitting lifelib's own printed subaccount values
(66,666.82 and 43,796.74) — the simple/simple pair reproduces them to a tenth
of a cent, the other three combinations do not. Stating lifelib's 0.95% and
0.65% on RIPS's convention, as `(1 + e/12)^12 − 1`, makes the two identical and
the month ties.

The same shows up in month one of the shipped runs: lifelib reports an asset
charge of 109.00 against RIPS's 108.67. That gap is **not** the mechanics — it
is the return assumption. lifelib's base scenario is a step function
(`return_scenario.csv` sets months 1–12 at 0.6912% / 0.6660%, months 13–24
higher, months 25–27 the reverse-engineered worked-example run-in, and 0.50% /
0.20% from month 28 on), while RIPS's deterministic menu carries one annual
rate and is set to the level continuation. Put lifelib's month-1 returns
through the RIPS formula and the charge is 108.9961, which is the 109.00
lifelib prints.

## The one thing that separates the whole paths: rebalancing

Let both run ten years unchecked on the same returns and they part company, by
a mechanism neither states as an assumption:

- **RIPS applies a constant allocation to the whole account value each month.**
  That is monthly rebalancing to the target — it sells whatever grew fastest.
- **lifelib grows each subaccount on its own return** and lets the value
  weights drift. On this scenario the equity share leaves 60% after month 28,
  when the two subaccounts' returns separate, and reaches **66.2%** by month
  120.

Rebalancing away from the faster asset costs return, so the RIPS path ends
**below** lifelib's: 138,932.95 against 140,108.26 at month 120, a gap of
**0.84%**, or $1,175 on a $100,000 contract. That is the entire difference
between the two ten-year paths once the fund-expense conversion is restated —
nothing else is left.

**That 0.84% is now a reproduced number rather than a difference.**
`spec/separate-account-rebalancing` made the cadence a product term, and
`never_rebalancing_reproduces_lifelibs_own_path` marches this same cell with
`rebalancing = "never"` and lands on lifelib's path **to within 1e-9** over the
120 months. So the gap was never an error on either side: RIPS could express
only one end of a real range, and lifelib's cell sits at the other. The shipped
`VA_US_S_DRIFT` product is that cell as lifelib actually models it.

`holding_the_allocation_costs_a_little_against_letting_it_drift` pins the
rebalanced end, and will fail if either engine's convention changes. lifelib's rider-free path is
its own monthly factors chained, which is legitimate because it cancels units
for those fees pro rata across subaccounts — in its own words, that "does not
move the value weights", and so does not move the factors.

Neither convention is wrong. A contract that promises automatic rebalancing is
RIPS's; one that leaves the policyholder's allocation where the market put it is
lifelib's. It is a product term, and the point of running both is that nobody
had written down which one either engine assumes.

## The same mechanic

The death benefit is the one both engines implement identically. lifelib's
included basic benefit is "the greater of contract value and total premiums
reduced for prior withdrawals **in the same proportion the contract value was
reduced**" — a proportional return of premium. RIPS's chassis:

```rust
state.gmdb_base *= 1.0 - w / av_before_wd;      // annuity/deferred.rs
let death_benefit = av.max(state.gmdb_base);
```

On a never-withdrawing cell the base never reduces, so the benefit is
`max(AV, 100,000)` in both.

The month's order also agrees: fund growth first, then the charges, then the
benefits and decrements.

## Where they differ

These are why a whole projection will not match, and none of them is a defect.

1. **RIPS elects the basic death benefit; model point 8 elects the roll-up.**
   Point 8's own benefit base compounds at 6% a year to the age-81 cutoff, and
   its rider fee eventually exhausts the account. RIPS has no roll-up base, so
   the cell is run on the included basic benefit, elected at a zero fee rate.
2. **No GLWB.** lifelib's rider — the guaranteed withdrawal balance, the 6%
   bonus, the GAWA grid, step-ups, and the insurer-funded payments after the
   account depletes — has no RIPS equivalent (`spec/variable-annuity` puts
   living benefits out of scope). This is why the never-withdrawing point 8 is
   the cell chosen: nothing of the rider has to be stubbed. The guarantee half
   is specified in [spec/glwb-rider](../../spec/glwb-rider/); the base-growth
   half (bonus, step-ups, the GWB Adjustment) is its v2, and until that lands
   no shipped lifelib cell ties, because every one of them elects a rider that
   grows its base.
3. **The withdrawal charge sits on a different base.** lifelib charges a
   percentage of the *remaining premium* withdrawn, by completed years since
   that premium was received. RIPS charges a percentage of the account value
   less what is left of the free allowance, by policy year. The schedule is the
   same; the amount it multiplies is not.
4. **The fund-expense conversion**, as above: `e / 12` against
   `(1 + e)^(1/12) − 1`. On 0.95% that is 3.4 basis points of annual expense —
   small, systematic, and the whole of the residual once the returns agree.
5. **Rebalancing**, as above: a constant allocation against drifting value
   weights, worth 0.84% over ten years on this scenario. **Closed** — it is a
   declared cadence now, and `never` reproduces lifelib to within 1e-9. What
   remains on this line is a choice, not a discrepancy.
6. **The return path.** lifelib's base scenario steps by month; RIPS's menu
   carries one annual rate per class, set here to the level continuation the
   scenario reaches at month 28. Months 1–27 therefore differ by construction
   in the shipped run. The tests use lifelib's monthly series through
   `VulReturnAssumption::Scenario`, which the chassis accepts; the run config
   does not, because a run's menu is annual.
7. **Mortality.** lifelib runs an illustrative Makeham annuitant curve it
   states is "not a published table". RIPS runs the 2012 IAM Basic table
   improved generationally with Scale G2. The decrements are not comparable,
   which is why the mechanics test switches them off; the account value per
   unit in force does not depend on them.
8. **Not modelled in RIPS at all**: the $35 annual contract maintenance charge
   (waived above $50,000, so inert on this cell), premium tax (zero on this
   cell), the large-contract charge reduction, transfer charges, and the
   terminal-illness waiver.

## Regenerating the exported path

```bash
/path/to/lifelib/.venv/bin/python scripts/lifelib_va_us_s_export.py \
    --lifelib /path/to/lifelib --months 120 \
    --out data/reference/lifelib/va_us_s_point8_path.csv
```

The export needs lifelib and modelx; the test does not — it reads the CSV.

## What is left to compare

The account value is settled: 120 months tie to floating-point noise, and the
one whole-path difference is measured and pinned. The death benefit is the same
rule in both. What would come next, in order of how much each needs:

1. **The withdrawal charge**, which needs a withdrawing cell and a decision
   about the basis: remaining premium withdrawn (lifelib) against account value
   less the free allowance (RIPS).
2. **The decrements**, which needs one of the two mortality bases adopted by
   the other; lifelib's is its own illustrative curve, so RIPS's 2012 IAM is
   the more defensible of the two to share.
3. ~~**Rebalancing as a product term.**~~ **Done** —
   [spec/separate-account-rebalancing](../../spec/separate-account-rebalancing/)
   landed it, and `never` reproduces the 0.84% to within 1e-9. The cadence is
   `monthly` / `quarterly` / `annual` / `never`, the reset falls before the
   month's growth, and `quarterly` anchors on the contract quarter.

Nothing beyond that is comparable without the GLWB, which is a feature, not a
test.
