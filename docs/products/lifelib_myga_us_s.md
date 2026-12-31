# MYGA_US_S — the fixed annuity's reference cell

RIPS and [lifelib](https://lifelib.io) both model a US multi-year guaranteed
annuity. `MYGA_US_S` is lifelib's `uslib` reference model
(`uslib/products/fixed_deferred_annuity`), **model point 1**, declared in
`config/product_mappings.toml` so a mechanic can be looked at side by side.
JIPF ported the same cell as its MYGA v1 (`jipf/docs/annuities.md`), and its
worked figures are a second check where they are stated.

This is a *shared example*, not a tie-out. Nothing here asserts that the two
engines' numbers agree (`spec/fixed-annuity` Q-9).

## The cell

| | |
|---|---|
| Issue age | 60, single life |
| Premium | $100,000, single |
| Guarantee period | 5 years at 4.45%, locked at issue |
| GMIR | 0.25% |
| After the guarantee | the product's credited-rate strategy, floored at the GMIR |
| Withdrawal charge | 9 / 8 / 7 / 6 / 5% by policy year, 0 after |
| Free withdrawal | 10% of the account value at each anniversary |
| MGSV (Model #805) | 87.5% of the premium, less withdrawals gross, rolled at 2.80% |
| Surrender value | the greater of `AV − charge × (AV − free remaining)` and the MGSV |
| Death benefit | the greater of the account value and the MGSV (DQ-2) |

## The declaration

| lifelib / JIPF | `[products.MYGA_US_S.params]` |
|---|---|
| credited rate, guarantee period | `declared_rate = 0.0445` |
| guarantee period length | `guarantee_years = 5` |
| minimum guaranteed rate | `gmir = 0.0025` |
| nonforfeiture rate | `nonforfeiture_rate = 0.028` |
| surrender charge schedule | `surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05]` |
| free withdrawal | `free_withdrawal_pct = 0.10` |

The MGSV's 87.5% share is Model #805's and is not a product term
(`MGSV_PREMIUM_SHARE`). The decrements come from the outer-loop bundle
`myga_us_s_best_estimate`: the 2012 IAM Basic table with Scale G2 and the
simple lapse table, RIPS's own rather than lifelib's.

## Running it

The mechanics are tested without a database by
`actuarial-math/tests/lifelib_myga_us_s.rs`, which reads the shipped
declaration:

```bash
cargo test -p actuarial-math --test lifelib_myga_us_s
```

It asserts the twelve-month identity `AV(12) = P × 1.0445`, the allowance
resetting on the anniversary and the charge on the excess, the floor's roll at
2.80%, the year-1 surrender value, and the renewal at the block's rate after
month 60. A change to the declared rate fails it.

The ledger-gate case `data/sample_runs/golden_fa_run.json` runs the product
over 72 months with two new-business and two in-force contracts.

## What RIPS does not express

- **The MVA.** lifelib applies a market value adjustment to a surrender in
  the guarantee period. RIPS has none in v1. It needs the scenario's
  reference rate at the residual term each month, and is a follow-up shared
  with FIA (Q-4). Without it the MGSV rarely binds, which JIPF's base run
  shows too.
- **Rollover.** At the guarantee period's end lifelib can roll the contract
  into a new guarantee period at a new locked rate. RIPS renews at the
  block's rate, floored at the GMIR, with no new guarantee (Q-3).
- **The window at the guarantee period's end.** lifelib's charge-free
  surrender window after the guarantee period is not modelled. The charge
  schedule simply ends after year 5.
- **The withdrawal schedule.** lifelib withdraws on its own schedule. RIPS
  withdraws a utilization of the free allowance from the bundle (0.5 in
  `myga_us_s_best_estimate`). In force, the MGSV is built from dated
  withdrawal records (`withdrawals_file`).
