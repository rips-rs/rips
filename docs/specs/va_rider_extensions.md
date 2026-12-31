# Variable Annuity Rider Extensions Specification

This document specifies the composable Variable Annuity (VA) rider capabilities
in RIPS across the five standard guaranteed benefit families — **GMDB**,
**GLWB / GMWB**, **GMAB**, **GMMB**, and **GMIB** — validated against Guojun
Gan's 38,000-contract VAMC benchmark dataset (`load_id = 2`,
`'VAMC 2014 Inforce (38k)'`, valuation date `2014-06-01`).

Companion engineering bundle: [`spec/va-rider-extensions/`](../../spec/va-rider-extensions/).
Prior VA foundations: [`spec/variable-annuity/`](../../spec/variable-annuity/),
[`spec/glwb-rider/`](../../spec/glwb-rider/), and
[`docs/products/variable_annuity.md`](../products/variable_annuity.md).

---

## 1. Orthogonal Primitives

Rather than hard-coding per-carrier rider combinations, every VA rider composes
three orthogonal primitives on `DeferredAnnuitySpec`
(`actuarial-math/src/annuity/deferred.rs`).

### 1.1 Benefit-Base Growth (`BenefitBaseGrowth`)

Evaluated on contract anniversaries (or `FeeFrequency` cadence for `StepUp`)
before withdrawals or maturity settlements:

| Variant | Formula | Stop Conditions |
|---|---|---|
| `ReturnOfPremium` (default) | $B_t = B_{t-1}$ | None (static base) |
| `RollUp` | $B_t = B_{t-1} \cdot (1 + r_{\text{ru}})$, capped at $M \cdot B_0$ when `cap_multiple` $= M$ is set | Stops when `attained_age >= stop_age` or (`stop_on_withdrawal && has_withdrawn`) |
| `StepUp` | $B_t = \max(B_{t-1}, \text{AV}_t)$ on cadence months (`FeeFrequency::falls_due`) | Stops when `attained_age >= stop_age` |
| `GreaterOf` | $B_t = \max\!\big(\min(B_{t-1}(1 + r_{\text{ru}}), M B_0),\; \text{AV}_t\big)$ | Same stop conditions apply to the roll-up leg; step-up respects `stop_age` |

Per-policy override: if `inforce_va.rollup_rate` (or CSV `va_rollup_rate`) is
present and positive on a `RollUp` / `GreaterOf` product, that rate overrides
the product default for that policy.

### 1.2 Rider Fee Basis & Cadence (`FeeBasis`, `FeeFrequency`)

Every rider fee is parameterized by `(fee_rate, fee_frequency, fee_basis)`:

- **`FeeBasis::BenefitBase`** (default, byte-identical to shipped `VA_GROWTH`
  and `VA_GLWB`):
  $$\text{fee} = \min\!\left(\frac{\text{fee rate}}{\text{per year}} \cdot B_t,\; \text{AV}_t\right)$$
- **`FeeBasis::AccountValue`** (VAMC and AV-based rider charges):
  $$\text{fee} = \min\!\left(\frac{\text{fee rate}}{\text{per year}} \cdot \text{AV}_t,\; \text{AV}_t\right)$$

Assessed only on months where `fee_frequency.falls_due(policy_month)` is true
(`Monthly`: every month, `Quarterly`: months 1, 4, 7, 10, `Annual`: contract
anniversaries). Every fee is capped at current account value and deducted pro
rata across subaccounts.

---

## 2. Rider Families

### 2.1 GMDB (`GmdbSpec`) — Phase 1

- **Growth**: `BenefitBaseGrowth` applied to `gmdb_base`.
- **Withdrawal impact**: Elective and guaranteed withdrawals reduce `gmdb_base`
  pro rata: $B' = B \cdot (1 - W / \text{AV}_{\text{pre}})$.
- **Death benefit**: $\text{DB} = \max(\text{AV}, \text{gmdb base})$ (zero when
  depleted under GLWB/GMWB without remaining death guarantee).
- **VAMC products**: `VAMC_DBRP` (RP, 0.25% AV), `VAMC_DBRU` (5% RU, 0.35% AV),
  `VAMC_DBSU` (annual SU, 0.35% AV), plus combined `DBWB`, `DBAB`, `DBMB`, `DBIB`.

### 2.2 GLWB & Finite-Balance GMWB (`GlwbSpec`) — Phase 1

`GlwbSpec` supports two modes via `finite_balance: bool` (default `false`):

- **GLWB (`finite_balance = false`, existing behavior)**: Single `gwb` base;
  lifetime guarantee when `issue_age >= for_life_min_age`. Optional `growth`
  and `fee_basis` extend it without changing any shipped product.
- **GMWB (`finite_balance = true`)**: Separates the **withdrawal-rate base**
  `gwb` (`gbAmt`, grows via `growth`) from the **remaining cumulative guarantee
  pool** `gmwb_balance` (`gmwbBalance`):
  1. On anniversary (when `attained_age >= withdrawal_start_age` and
     `gmwb_balance > 0`):
     - During deferral (before the first withdrawal), any roll-up or step-up
       that increases `gwb` by $\Delta = \text{gwb}' - \text{gwb} > 0$ also
       increases the active cumulative pool:
       $\text{gmwb balance} \leftarrow \text{gmwb balance} + \Delta$ (audit item C9);
       once withdrawals begin, the finite pool is locked and strictly draws down
       to zero.
     $$r_w = \text{per policy wb rate} \;\text{or}\; \text{gawa pct}(\text{age}), \qquad W_{\text{due}} = \min(r_w \cdot \text{gwb},\; \text{gmwb balance})$$
  2. Split between account value and insurer shortfall:
     $$W_{\text{AV}} = \min(W_{\text{due}}, \text{AV}), \qquad P_{\text{ins}} = \max(W_{\text{due}} - W_{\text{AV}}, 0)$$
     $W_{\text{AV}}$ is deducted from AV (`withdrawal`); $P_{\text{ins}}$ is
     insurer-funded (`glwb_payment`, settling against Cash).
  3. Decrement pool: $\text{gmwb balance} \leftarrow \max(\text{gmwb balance} - W_{\text{due}}, 0)$.
     When $\text{gmwb balance} < 10^{-3}$, set $\text{gwb} \leftarrow 0$.
  4. At contract maturity ($T = 0$, Phase 2), policyholder AV settles via
     `maturity_benefit` (`40516532`) and any remaining
     $\max(0, \text{gmwb balance} - \text{AV})$ settles via `glwb_payment`
     (`40517000`, scaled by surviving EOM in-force) before the contract retires.
- **VAMC products**: `VAMC_WBRP` (RP, 0.65% AV), `VAMC_WBRU` (5% RU, 0.75% AV),
  `VAMC_WBSU` (annual SU, 0.75% AV), `VAMC_DBWB` (combined GMDB + GMWB, 0.90% AV).

### 2.3 GMAB (`GmabSpec`) — Phase 2

- **Parameters**: `fee_rate`, `fee_frequency`, `fee_basis`, `growth`,
  `default_term_years`, `auto_renew: bool`.
- **Maturity event** at `policy_month == maturity_month`:
  - If $\text{AV} < \text{gmab base}$: insurer credits
    $\text{gmab topup} = \text{gmab base} - \text{AV}$ into account value and
    rescales subaccounts pro rata (equal split if $\text{AV} \le 10^{-4}$).
  - Else if `auto_renew`: reset $\text{gmab base} \leftarrow \text{AV}$ and
    extend `maturity_month += rider_term_months`.
- **VAMC products**: `VAMC_ABRP`, `VAMC_ABRU`, `VAMC_ABSU`, `VAMC_DBAB`.

### 2.4 GMMB (`GmmbSpec`) — Phase 2

- **Parameters**: `fee_rate`, `fee_frequency`, `fee_basis`, `growth`,
  `default_term_years`.
- **Maturity event** at `policy_month == maturity_month`:
  - Contract matures (`Ending::Matures { benefit: max(AV, gmmb_base) }`),
    releasing `av_released_at_maturity = eom * AV` and retiring the contract.
- **VAMC products**: `VAMC_MBRP`, `VAMC_MBRU`, `VAMC_MBSU`, `VAMC_DBMB`.

### 2.5 GMIB (`GmibSpec`) — Phase 3

- **Parameters**: `fee_rate`, `fee_frequency`, `fee_basis`, `growth`,
  `default_term_years`, `guaranteed_rate`, `valuation_discount_rate: Option<f64>`,
  `settlement: GmibSettlement` (`LumpSumPv` | `LifeAnnuityStream`),
  `election_rate: f64` (default `1.0` for 100% ITM election / VAMC parity;
  fractional values in `(0, 1)` supported under `LumpSumPv`, while
  `LifeAnnuityStream` requires `0.0` or `1.0`).
- **Annuity factor** (evaluated at exact attained age $x + T$, i.e.
  `start_policy_year = T + 1`, audit item C8):
  $$\ddot{a}_x(r) = \sum_{k \ge 0,\; {}_k p_x > 10^{-4}} {}_k p_x \, e^{-r k}, \qquad r_g = \frac{1}{\ddot{a}_{x+T}(r_{\text{guar}})}, \qquad V_{\text{IB}} = \text{gmib base} \cdot r_g \cdot \ddot{a}_{x+T}(r_{\text{val}})$$
- **`LumpSumPv`**: At maturity, pays `AV` via `maturity_benefit` (`40516532`) +
  $\text{election rate} \cdot \max(V_{\text{IB}} - \text{AV}, 0)$ via `gmib_payment`,
  releases `av_released_at_maturity`, and retires.
- **`LifeAnnuityStream`**: When `election_rate > 0` and $V_{\text{IB}} > \text{AV}$,
  annuitizes into a for-life annual payment $\text{gmib base} \cdot r_g$ via
  `gmib_payment` (zero AV, zero lapse, zero fees thereafter); otherwise matures
  paying `AV`.
- **VAMC products**: `VAMC_IBRP`, `VAMC_IBRU`, `VAMC_IBSU`, `VAMC_DBIB`.

---

## 3. Accounting & Storage Contract

| Item | Direction | Counterpart | VA Account | `sub_account` | Phase |
|---|---|---|---|---|---|
| `gmdb_fee` | Income | PolicyLiability | `40417544` | `gmdb` | Existing |
| `glwb_fee` | Income | PolicyLiability | `40417544` | `glwb` | Existing |
| `glwb_payment` | Outgo | Cash | `40517000` | — | Existing |
| `gmab_fee` | Income | PolicyLiability | `40417544` | `gmab` | Phase 2 |
| `gmmb_fee` | Income | PolicyLiability | `40417544` | `gmmb` | Phase 2 |
| `gmab_topup` | Outgo | PolicyLiability | `40517000` | `gmab_topup` | Phase 2 |
| `av_released_at_maturity` | Movement | PolicyLiability | `40514050` | `av_maturity` | Phase 2 |
| `gmib_fee` | Income | PolicyLiability | `40417544` | `gmib` | Phase 3 |
| `gmib_payment` | Outgo | Cash | `40517000` | `gmib` | Phase 3 |

### PostgreSQL `inforce_va` Schema (Migration `015`)

Adds nullable columns: `maturity_date DATE`, `gmmb_base DECIMAL(18,2)`,
`gmib_base DECIMAL(18,2)`, `gmwb_balance DECIMAL(18,2)`,
`gmwb_withdrawal_rate DECIMAL(10,6)`, `rollup_rate DECIMAL(10,6)`, and
`cumulative_withdrawals DECIMAL(18,2)`.

---

## 4. Documented Divergences from VAMC 2018 Java Source

1. **`PricerDBRU.java` / `PricerDBSU.java` bug**: Both Java files compute
   `DA[sceInd][timeInd] = Math.max(0, p.gbAmt - dAV);` and immediately overwrite
   it with `DA[sceInd][timeInd] = 0.0;`. RIPS implements the actuarially
   faithful death benefit $\max(\text{AV}, \text{gmdb base})$ and documents
   this divergence explicitly in the parity test suite.
2. **`PricerIBSU.java` missing `* dT` on fund expense**: `PricerIBSU.java`
   applies `(1 - p.vFundFee[k])` monthly instead of `(1 - p.vFundFee[k] * dT)`.
   RIPS applies the consistent monthly equivalent fund expense across all 19
   VAMC products.
3. **Monthly vs annual fee timing**: RIPS supports exact `fee_frequency =
   "annual"` and `fee_basis = "account_value"` to match VAMC's annual
   AV-deducted fee timing, while preserving `Monthly` / `Quarterly` on
   `BenefitBase` as defaults for lifelib and carrier products.
