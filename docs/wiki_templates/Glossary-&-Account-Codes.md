# Glossary & Account Codes

This page serves as a reference for RIPS's double-entry accounting framework, ledger conventions, and specific actuarial terminology used across the system.

---

## 1. Accounting Framework

Every financial event in a projection is a balanced double-entry transaction, posted once to an **eight-digit account code** and read per accounting basis at presentation. The full chart, the numbering standard, and the ASC 944 reference taxonomy are in [docs/architecture/chart_of_accounts.md](https://github.com/rips-rs/rips/blob/master/docs/architecture/chart_of_accounts.md); how a computed value becomes a posting is in [docs/architecture/projection_to_ledger.md](https://github.com/rips-rs/rips/blob/master/docs/architecture/projection_to_ledger.md).

### Account codes: AA-BB-CC-DD

| Segment | Meaning | Examples |
|---|---|---|
| `AA` | product family | `00` unallocated · `10` term · `20` whole life · `30` universal life |
| `BB` | statement element | `11` asset · `21` liability · `41` revenue · `51` benefits and expenses · `61` memo |
| `CC` | account family | `01` cash and suspense · `10` premium · `40` reserves and account values · `60` death benefits · `75` policy charges · `90` reinsurance |
| `DD` | subtype | `01` first year · `02` renewal · `20` death · `30` surrender · `41` cost of insurance |

`30411001` reads *universal life / revenue / premium / first year*. Codes are stored bare — no separators, no type letter.

### Accounting basis

Rather than separate accounts per basis, RIPS posts once and applies the basis at presentation. The `[[presentation]]` section of `config/product_mappings.toml` gives an account its statement line and class per basis. A UL premium on `30411001` is premium income on the statutory basis and a policyholder deposit under GAAP (FAS 97) from the same posting. An account with no presentation entry is read by its chart-row type, which is the statutory reading.

### Special accounts

* **`00110190` Suspense** — a control account. An item nobody has mapped posts here instead of vanishing. It is supposed to read zero; a non-zero balance in a trial balance is the alert and the amount.
* **`30214010` Policyholder Account Values** — the balance a UL contract defines, distinct from a reserve. Charges, interest credited, and account-value releases move against it, never against cash.
* **`BB = 61` memo accounts** — exposure levels (account value in force, lives, face amount) posted as their monthly change against a statistical offset, so they never enter the trial balance as economics.

### Reading the ledger

Each posting also carries `sub_account` (what kind of thing it is within its account, e.g. `av_death`) and `emitter_kind` / `emitter_id` (who produced it: an ALM block, a policy, block overhead, the asset model, a reinsurance treaty). In ClickHouse the roll-up view `v_run_account_monthly` keys on account only; the portal shows a trial balance at `/runs/{id}/ledger` and per-account detail with the sub-account split at `/runs/{id}/ledger/{account}`.

---

## 2. Actuarial Glossary

* **ALM (Asset / Liability Management)**
  * The practice of managing financial risks that arise due to mismatches between assets and liabilities. RIPS runs a 6-phase ALM cycle at each projection step (rebalancing bond/swap portfolios against liability cash flows).
* **Double-Entry Projections**
  * Unlike legacy actuarial models that only calculate ending cash flows, RIPS records every event (premium payment, fee deduction, interest credit, claim payout) as a balanced journal transaction with debit (DR) and credit (CR) sides.
* **Frazierization**
  * An actuarial method for calculating joint life insurance premiums and reserves based on the independent probabilities of multiple lives (e.g. spouse policies).
* **Inner Loop (Stochastic Reserves)**
  * A nested projection run within a single scenario step, used to calculate principles-based reserves (like VM-20) by projecting future paths stochastically. Can run on CPU or GPU.
* **Outer Loop (Scenario Loops)**
  * The top-level projection run over a set of economic scenario paths (e.g. interest rate generators, equity returns).
* **Separate Accounts**
  * Segregated funds (under ASC 944-80) where the policyholder bears the investment risk (e.g., Variable Universal Life or Index segments).
* **VM-20**
  * The NAIC Valuation Manual Section 20, specifying requirements for life insurance reserves calculated using a Principles-Based Reserve (PBR) approach.
* **YRT (Yearly Renewable Term)**
  * A reinsurance treaty type where the reinsured risk is renewed annually for a premium rate based on age and mortality tables.
