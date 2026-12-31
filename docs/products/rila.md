# Registered Index-Linked Annuity (RILA / NAIC ILVA)

RIPS implements Registered Index-Linked Annuities (**RILA**, NAIC **ILVA**) directly on the `DeferredAnnuityFamily` policy-month driver (ADR-005 — no second engine), ported from JIPF's RILA specification (`docs/rila.md`, `rila-v1.md`, `rila-ag54-interim.md`, `rila-step-edge.md`).

See [`docs/specs/rila.md`](../specs/rila.md) and [`spec/rila/`](../../spec/rila/) for the full specification and requirements.

## Product Declaration (`kind = "rila"`)

Declare a RILA product in `config/product_mappings.toml` with `kind = "rila"`. Reference products `RILA_BUFFER` (Book AV mode) and `RILA_AG54` (AG 54 Hypothetical Portfolio interim value mode) ship in `config/product_mappings.toml` with a sample run at `data/sample_runs/rila_sample_run.json`.

### Term-End Crediting Strategies

Four term-end index crediting strategies are supported, all capable of passing negative index credits through signed `interest_credited`:

| `strategy` | Required Params | Payoff $g(R)$ for Realized Term Return $R$ |
|---|---|---|
| `buffer_cap` | `buffer` $\in (0, 1]$, optional `cap` $\ge 0$ | $R \ge 0 \Rightarrow \min(R, c)$ (or $R$ uncapped); $R < 0 \Rightarrow \min(0, R + b)$ |
| `floor_cap` | `floor` $\in (0, 1]$, optional `cap` $\ge 0$ | $R \ge 0 \Rightarrow \min(R, c)$ (or $R$ uncapped); $R < 0 \Rightarrow \max(-f, R)$ |
| `buffer_step` | `buffer` $\in (0, 1]$, `step_rate` $\ge 0$ | $R \ge 0 \Rightarrow s$ (closed set); $R < 0 \Rightarrow \min(0, R + b)$ |
| `buffer_edge` | `buffer` $\in (0, 1]$, `edge_rate` $\ge 0$ | $R \ge -b \Rightarrow e$ (closed set); $R < -b \Rightarrow R + b$ |

Terms can be single-year (`term_years = 1`) or multi-year (`term_years = 3`, `6`, etc.). On deterministic runs, exact per-term returns come from `index_returns` (repeating the last entry once exhausted); on stochastic `run-scenarios` runs, each scenario's `AssetClass::Equity` monthly path overrides `index_returns`.

### Settlement Modes

1. **Book AV Mode (`ag54_interim = false`, default)**:
   - Elective withdrawals fire at term-end only (`term_elapsed_months == 12 * term_years`), scaling `term_start_av` and `rop_base` proportionally by $(1 - W / \text{AV})$.
   - Mid-term death and full surrender settle on Book AV (less surrender charge above the annual free withdrawal allowance).
   - Optional Model #805 MGSV floor (`nonforfeiture_rate` or alias `gmsv_rate`) opens at 87.5% of consideration, deducts withdrawals gross, and rolls at the monthly equivalent nonforfeiture rate.

2. **AG 54 Hypothetical Portfolio Mode (`ag54_interim = true`)**:
   - Mid-term settlement uses closed-form European Black–Scholes calls, puts, and cash-or-nothing binary calls (`vol`, `div_yield`, `mvr`, `trading_cost_kappa`):
     $$V(t) = \max\!\bigl(F(t) + D(t) - \text{TC}(t),\, 0\bigr)$$
     with amortized derivative budget $B(t) = \beta \cdot \text{IA} \cdot \tau / T$, fixed-income proxy $F(t) = (\text{IA} - B(t)) \cdot ((1 + r_0)/(1 + r_t))^\tau$, derivative asset proxy $D(t) = \text{IA} \cdot \Pi(I(t), \tau)$, and trading cost $\text{TC}(t) = \kappa \cdot \text{IA} \cdot \sum |\text{legs}|$ ($0$ at $\tau = 0$).
   - Elective withdrawals are permitted in any month on $V(t)$, proportionally scaling `term_start_av` (`IA`) and `rop_base` by $(1 - W / V(t))$. Any difference between cash withdrawn and Book AV reduction flows through signed `interest_credited` so the double-entry ledger reconciles identically.
   - Model #805 MGSV is bypassed (`spec/rila` REQ-105), as AG 54 exempts ILVAs from SNFL fixed-floor rules.
   - Optional `transfer_period_months` holds interim value at $V = \text{IA}$ during the initial transfer window (`0` = disabled).

> **Scope note:** The AG 54 Hypothetical Portfolio implementation uses flat Black–Scholes volatility, dividend yield, and MVR assumptions (lifelib / JIPF family-(a) modeling proxy). It is intended for actuarial projection and pricing analysis, not regulatory filing certification.

### Return-of-Premium Death Benefit

When `rop_death = true` (default) and `issue_age <= rop_max_age` (default `80`), the death benefit is $\max(V_{\text{after}}, \text{ROP base})$ (and also floored by MGSV in Book AV mode when declared). Withdrawals reduce `rop_base` proportionally by $(1 - W / V)$.

## Ledger Mapping

RILA reuses the existing annuity family `40` chart of accounts (`40214010` Policy Liability, `40411001` Consideration, `40517540` Signed Interest Credited, `40516020` Death Claims, `40516530` Surrenders/Withdrawals, `40417543` Withdrawal Surrender Charge Income, `40514050` AV Released at Death/Lapse, and `40614000`–`40619500` Memo Accounts). No new `MonthlyPeriod`, `ProjectionItem`, or ClickHouse columns are required.

## Out of Scope

- Implied volatility surfaces, term-structure MVR curves, and AG 54 family-(b) / filing certification
- Dynamic lapse tied to interim value moneyness
- GLWB / GMDB riders stacked on RILA (ROP death benefit is built into `RilaCrediting`)
- Multi-segment / dual-strategy allocation within one RILA policy
