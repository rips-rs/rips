# Registered Index-Linked Annuity (RILA / NAIC ILVA) Specification

This document specifies Registered Index-Linked Annuity (**RILA**, NAIC **ILVA**)
modeling in RIPS on the existing deferred annuity chassis
(`DeferredAnnuityFamily`, ADR-005), ported from JIPF's RILA implementation
(issue **#158**).

Companion engineering bundle: [`spec/rila/`](../../spec/rila/).
Product guide: [`docs/products/rila.md`](../products/rila.md).

---

## 1. Index Crediting Strategies

Unlike a Fixed Indexed Annuity (FIA) whose floor is typically zero, a RILA can
credit **negative** index returns when downside loss breaches a buffer or up to
a floor. Crediting fires strictly on term-end months ($t \equiv 0 \pmod{12 N}$
for term length $N \ge 1$ years).

| Strategy (`strategy`) | Upside / Threshold | Downside |
|---|---|---|
| `buffer_cap` | $R \ge 0:\; g = \min(R, c)$ (or $R$ if uncapped) | $R < 0:\; g = \min(0,\; R + b)$ with $b \in (0, 1]$ |
| `floor_cap` | $R \ge 0:\; g = \min(R, c)$ (or $R$ if uncapped) | $R < 0:\; g = \max(-f,\; R)$ with $f \in (0, 1]$ |
| `buffer_step` | $R \ge 0:\; g = s$ (closed set) | $R < 0:\; g = \min(0,\; R + b)$ |
| `buffer_edge` | $R \ge -b:\; g = e$ (closed set) | $R < -b:\; g = R + b$ |

At term end, the Index Strategy Base (Investment Amount, $IA$) is credited:

$$AV_{\text{end}} = \max\!\big(IA \cdot (1 + g),\; 0\big), \qquad \text{interest credited} = AV_{\text{end}} - IA$$

Negative credits flow through the existing signed `interest_credited` item
(`DR 40214010 / CR 40517540`), balancing the ledger with zero new schema columns.

---

## 2. Mid-Term Settlement Modes: Book AV vs. AG 54 Interim Value

Controlled by `ag54_interim: bool` (default `false`):

| Mode | Mid-Term Death / Surrender | Elective Withdrawals | Model #805 MGSV Floor |
|---|---|---|---|
| `ag54_interim = false` (default) | Book AV (`IA`) with surrender charge and optional MGSV floor | Term-end months only ($t \equiv 0 \pmod{12 N}$); no-op mid-term | Applied when `nonforfeiture_rate` is declared |
| `ag54_interim = true` | AG 54 Hypothetical Portfolio Interim Value $V(t)$ | Enabled every month against $V(t)$ | Bypassed (AG 54 exemption) |

### 2.1 AG 54 Hypothetical Portfolio (Family-(a) Closed-Form Implementation)

Primary authority: **NAIC Actuarial Guideline LIV (AG 54)** (adopted 2023-03-25)
principles — Hypothetical Portfolio ($HP = F + D$), Trading Costs ($TC$), and
Model #805 exemption. Closed-form replication follows lifelib / JIPF family-(a)
algebra (a modeling implementation, **not** a regulatory filing certification).

For a term of length $T = N$ years with remaining time $\tau = (\text{term months} - \text{elapsed}) / 12$,
term-start index level $I_s$, current index level $I(t)$, initial derivative
budget $\beta = \Pi(I_s, T)$, and Market Value Rates $r_0, r_t$:

$$B(t) = \beta \cdot IA(t) \cdot \frac{\tau}{T}$$
$$F(t) = \big(IA(t) - B(t)\big) \cdot \left(\frac{1 + r_0}{1 + r_t}\right)^{\tau}$$
$$D(t) = IA(t) \cdot \Pi(I(t), \tau)$$
$$TC(t) = \kappa \cdot IA(t) \cdot \sum |\text{option legs}| \quad (0 \text{ when } \tau = 0)$$
$$V(t) = \max\!\big(F(t) + D(t) - TC(t),\; 0\big)$$

Derivative asset proxy $\Pi(I, \tau)$ per unit notional (hand-rolled European
Black–Scholes calls $C$, puts $P$, and cash-or-nothing binary calls $Q$ with
continuous rates $r_{cc}, q_{cc}$ and flat volatility $\sigma$):

- **Buffer + Cap**: $\Pi = \big[C(I, I_s) - C(I, I_s(1 + c)) - P(I, I_s(1 - b))\big] / I_s$
- **Floor + Cap**: $\Pi = \big[C(I, I_s) - C(I, I_s(1 + c)) - P(I, I_s) + P(I, I_s(1 - f))\big] / I_s$
- **Buffer + Step**: $\Pi = \big[s \cdot I_s \cdot Q(I, I_s) - P(I, I_s(1 - b))\big] / I_s$
- **Buffer + Edge**: $\Pi = \big[e \cdot I_s \cdot Q(I, I_s(1 - b)) - P(I, I_s(1 - b))\big] / I_s$

At $\tau \to 0$, binary calls evaluate on the closed set ($S \ge K$) so all four
strategies satisfy both boundary identities:
- **Term start ($\tau = T$)**: $F + D = IA$ exactly.
- **Term end ($\tau = 0$)**: $TC = 0$ and $V(T) = IA \cdot (1 + g)$.

Optional **Transfer Period stub**: when `transfer_period_months > 0` and
`elapsed <= transfer_period_months` (and not at term end), $V(t) = IA(t)$.

---

## 3. Proportional Withdrawal Scaling & ROP Death Benefit

- **Proportional reduction**: A withdrawal $W$ against pre-withdrawal settlement
  value $V_{\text{pre}}$ ($AV$ under Book AV, $V(t)$ under AG 54) scales both the
  Index Strategy Base $IA$ and the ROP death base $B_{\text{ROP}}$ by
  $(1 - W / V_{\text{pre}})$.
- **Return-of-Premium Death Benefit**: Enabled by default (`rop_death = true`)
  for `issue_age <= rop_max_age` (default `80`):
  $$\text{DB} = \max(V_{\text{settle}},\; B_{\text{ROP}})$$
  Otherwise $\text{DB} = V_{\text{settle}}$.

---

## 4. Explicit Out-of-Scope Boundaries

- Performance Lock, Holding Account, and full transfer-window elections (only
  the `transfer_period_months` stub $V = IA$ is included).
- Dual-direction, participation-rate ($\text{PR} \ne 1$), spread, and trigger
  crediting strategies.
- NAIC Model 250 §7 nonforfeiture pack, CMT yield-curve MVR interpolation,
  stochastic volatility surfaces, and regulatory filing certification.
- Living-benefit riders (GLWB/GMAB/GMMB/GMIB) attached to RILA.
- CARVM / AG 33 / AG 35 / VM-21 / VM-22 statutory reserve valuation.
