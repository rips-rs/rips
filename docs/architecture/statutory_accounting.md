# Statutory Accounting Conformance (NAIC APPM)

How the RIPS ledger follows the NAIC *Accounting Practices and Procedures
Manual* (2026 edition)
on the statutory basis, and where it does not yet. Read this before adding a
cash-flow category, an account, or a posting path. Account codes are the
eight-digit codes in [chart_of_accounts.md](chart_of_accounts.md); the path
from a computed value to a posting is in
[projection_to_ledger.md](projection_to_ledger.md).

The statements that govern a life projection ledger:

| SSAP | Title | Bears on |
|---|---|---|
| 51R | Life Contracts | premium recognition, reserve change in operations, UL deductions |
| 61R | Life, Deposit-Type and A&H Reinsurance | ceded premiums, recoveries, reserve credit, allowances |
| 71 | Policy Acquisition Costs and Commissions | commissions expensed as incurred, no DAC |
| 7 | Asset Valuation Reserve and Interest Maintenance Reserve | realized gains on bonds |
| 49 | Policy Loans | carrying value, loan interest |
| 34 | Investment Income Due and Accrued | investment income |
| 26 | Bonds | carrying value of the bond portfolio |
| 43R | Asset-Backed Securities | carrying value of MBS and structured holdings |
| 86 | Derivatives | interest-rate swaps |
| 52 / 56 | Deposit-Type Contracts / Separate Accounts | not modeled (see gaps) |

Paragraph references below are to those statements.

## What SSAP binds, and what it does not

**SSAP governs the statutory basis only.** It is not a general accounting
standard that the GAAP or tax bases are measured against, and a rule that holds
on one basis frequently reverses on another. The APPM says so directly
(Preamble ¶20): GAAP "stresses measurement of emerging earnings of a business
from period to period, (i.e., matching revenue to expense)," while SAP
"stresses measurement of ability to pay claims in the future."

That difference in purpose is the reason the two bases look the way they do.
Statutory accounting sits close to a cash-and-solvency view: money in, money
out, and a conservative reserve for what is still owed — built, per Preamble
¶30, on "the concepts of conservatism, consistency, and recognition" in service
of determining whether obligations "are met when they come due." GAAP insurance
accounting is the much larger effort to present a business that buys no raw
materials and manufactures nothing as though it were comparable to one that
does — deferring acquisition cost as if it were inventory, and amortizing it
against the revenue it was spent to earn. Almost every difference between the
bases in this document is one or the other of those two projects showing
through.

The bases are not independent, though. Preamble ¶27: "SAP utilizes the
framework established by GAAP" — the SSAPs are comprehensive for the principles
that *differ* from GAAP, and where they do not differ the NAIC adopts the GAAP
guidance. SAP is a modification layer, not a parallel system. Tax is a third
basis again (IRC §807 / §817), and follows neither.

**Practical consequence for this ledger.** Every posting is made once, and the
basis is applied at presentation. `[[presentation]]` in
`config/product_mappings.toml` gives an account its statement line and class
per basis; an account with no entry falls back to the `account_type` on its
chart row, which is the statutory reading. So a UL premium posts once to
`30411001` and is premium income statutorily and a policyholder deposit under
FAS 97, and a COI charge posts once to `30417541` and is revenue under GAAP
while statutory does not present it as a summary-of-operations line. There are
no basis-specific accounts any more; the `G`-prefixed accounts that once
carried that idea are legacy (chart §4). The presentation section is partial
by design — what it does not yet cover is gap 5.

### The binding authority is the state, not the NAIC

Even on the statutory basis the Manual is not self-executing. Preamble ¶29:

> Statutory requirements vary from state to state. While it is desirable to
> minimize these variations, to the extent that they exist it is the objective
> of NAIC statutory accounting principles to provide **the standard against
> which the exceptions will be measured** and disclosed if material.

So NAIC SAP is the baseline, not the binding instrument. What binds are
**prescribed practices** — those "incorporated directly or by reference by
state laws, regulations and general administrative rules applicable to all
insurance enterprises domiciled and/or licensed in a particular state"
(Preamble Questions and Answers, P-15). A state's adoption of the Manual is
the binding act, and most adopt it substantially; the same passage notes the
Manual "is not intended to preempt states' legislative and regulatory
authority." Separately, an insurer may hold a **permitted practice**: a
specific departure from SAP approved by its domiciliary regulator. Both appear
in filed statements, and non-domiciliary states may require supplementary
detail on the differences.

So the accurate statement of what this ledger encodes is **NAIC SAP** — not
"the statutory basis for a given company in a given state." RIPS models no
prescribed or permitted practice, and has no representation for one. That is
the right scope for a projection engine that is not filing on behalf of a
domiciled entity, but it is an assumption rather than an omission, and it
would become material the first time real filings depended on it.

## Posting rules on the statutory basis

Every path that writes to the ledger — the ALM block path, the per-policy
product-library path, the reinsurance bridge — posts these entries. The
generators (`actuarial-math/src/integration/transaction_generator.rs`,
`insurance-core/src/alm/transaction_generator.rs`) enforce the counterpart
rules; the account each item lands on comes from
`config/product_mappings.toml`. `xx` below stands for the product family
(`00` unallocated, `10` term, `20` whole life, `30` universal life).

| Item or category | Entry | Basis |
|---|---|---|
| `first_year_premium`, `renewal_premium` | DR `00110100` Cash / CR `xx411001` or `xx411002`, gross, when due | 51R ¶5 — gross premium when due; loading is not netted |
| `death_claims` | DR `xx516020` / CR cash | benefit paid; its own annual-statement line |
| `surrender_benefits` | DR `xx516530` / CR cash | own line beside death benefits and matured endowments |
| `maturity_benefit` | DR `xx516532` / CR cash | matured endowments |
| `ReserveChange` (increase), term and whole life | DR `00514050` Increase in Aggregate Reserves / CR `00214000` Policy Reserves; a release reverses it | 51R ¶35 — the period change in reserves is a summary-of-operations item. **Never cash.** The booked basis is the block's `statutory` reserve (net level premium, 1980 CSO 4%). |
| `av_released_at_death`, `av_released_at_lapse` (UL) | DR `30214010` Policyholder Account Values / CR `30514050` | the account value leaving with a terminating life; a liability release, not a benefit and not cash. `sub_account` `av_death` / `av_lapse`. See gap 1 for the statutory reserve. |
| change in valuation basis | direct to surplus, not through the reserve line | 51R ¶38 — not a projection event; never route it through `xx514050` |
| `coi_charge`, `expense_charges` (UL) | DR `30214010` / CR `30417541` or `30417542` | 51R ¶5 with ¶35 — a monthly deduction is charged against the account value, not to the policyholder, so it is not premium income under ¶5 and not a summary-of-operations line under ¶35. Posted once; statutory presentation omits it as revenue. **Not ¶14** — see the note below |
| `uncollectable_charges_collected` (UL) | DR `30214010` / CR `30417545` | earlier months' charges the account value could not pay, collected out of a later premium; the same treatment as the charges above, omitted from statutory presentation with them |
| `interest_credited` (UL) | DR `30517540` / CR `30214010` | an expense that increases the liability |
| `loan_interest` | DR `30112500` Policy Loans / CR `30412540` Policy Loan Interest Income | 49 ¶4, ¶7 — interest capitalises onto the loan and is investment income; never deducted from account value |
| `maintenance_expense`; block overhead | DR `30518500` or `00518500` / CR cash | expense as incurred |
| `acquisition_expense` | suspense (`unassigned`) | 71 ¶2 says expense as incurred; capitalise-or-expense is the GAAP question, and the account is a treatment decision not yet made |
| `ceded_premium`, `yrt_premium` | DR `00519000` Reinsurance Premiums Ceded / CR cash | 61R ¶25 — presents as a reduction of premium income |
| `ceded_death_claim`, `ceded_surrender`, `ceded_maturity_benefit` | DR cash / CR `00419020` / `00419030` / `00419032` | 61R ¶27 — presents as a reduction of benefits paid |
| `ceded_reserve_change` | DR `00219000` Reserve Credit for Reinsurance Ceded / CR reserve expense | 61R ¶37 — a reduction of reserves, not an asset |
| `ceding_commission` | DR cash / CR `00419042` | 61R ¶30 — allowances on reinsurance ceded are income |
| commissions, DAC amortization | nothing posts; `00515500`, `00513000` exist | 71 ¶2 — never deferred on the statutory basis |
| `RealizedCapitalGainLoss` | DR cash / CR `00413500` today | see IMR gap below |
| memo series (`BB = 61`) | monthly change against `00619590` | statistical; never presented as economics |

Five mapping keys are not categories but the other side of an entry: `cash`
for every cash flow, `reserve_expense` for every reserve movement,
`policy_liability` and `policy_loan` for the UL balances, and `suspense` for
an item nobody has mapped. A product that emits `ReserveChange` must declare
`reserve_expense` (`ProductLibrary::from_config` rejects one that does not),
and the generator refuses to post a reserve movement without it rather than
falling back to cash. An item's default counterpart is declared on
`ProjectionItem`; an undeclared non-cash counterpart resolves to none, never to
cash.

### Two citation notes

**51R ¶14 is about waiver, not deductions.** It sits under the heading "Waiver of
Monthly Deductions for Flexible Premium Universal Life Insurance Policies" and
says that *waiver* of a deduction — the disability benefit — "is not to be
considered revenue nor a benefit paid." It says nothing about the deduction
itself, and it was cited here for the UL rule until the 2026-09-11 audit. The
rule stands on ¶5 and ¶35 instead: 51R has no paragraph stating that a UL
monthly deduction is neither revenue nor a benefit, because under ¶5 premium
income is the gross amount *charged to the policyholder* and a deduction from
account value is not that.

Paragraph numbers shifted between SSAP 51 and 51R — INT 00-30 is titled
"Application of SSAP No. 51 **Paragraph 6** to Waiver of Deduction," which is
the text now at ¶14. Verify a paragraph number against the current manual
before relying on it.

**51R ¶27 carves out the Valuation Manual.** It ends: "For policies subject to
the Valuation Manual requirements, the deferred premium asset will continue to
be calculated for the net premium reserve component of the total principle-based
reserve." That does not make the DPA applicable here. The deferred premium asset
exists to offset the overstatement ¶26 describes — mean reserves assume the
whole annual net premium was collected. RIPS computes exact monthly reserves on
a monthly premium grid, so there is no overstatement to offset. The conclusion
is "not applicable because the reserve is not a mean reserve," not "not
applicable because the VM does not ask for it."

## Conformance status

| Requirement | Where | Status |
|---|---|---|
| Premiums gross when due (51R ¶5–9) | every path | Conforms. Projection premium is booked when paid, which is the due date in a projection. Ceded premiums are their own line and net at presentation. First-year and renewal post to separate accounts per family. |
| Change in reserves in operations (51R ¶35) | per-policy library path, reinsurance bridge | **Fixed 2026-09-08.** A reserve increase posted DR reserves / CR cash — it reduced the liability and drained cash. Now DR reserve expense / CR reserves. |
| Change in reserves in operations (51R ¶35) | ALM block path, term and whole life | **Fixed 2026-09-14** (#133 PR-3). The block's `statutory` net-level-premium reserve posts as its monthly change, DR `00514050` / CR `00214000`. |
| Change in reserves in operations (51R ¶35) | ALM block path, universal life | **Gap.** The UL sections declare no `ReserveChange`. The account value and its releases post (`30214010`, `30514050`), which is the FAS 97 reserve; the statutory CRVM reserve is computed per basis in Phase 5 and does not reach the ledger. See gap 1. |
| UL deductions are not revenue or benefits (51R ¶5, ¶35) | both paths | Conforms since 2026-09-14. `coi_charge` and `expense_charges` post once against the account value and are presented as revenue on GAAP only. The 2026-09-12 fix removed them from the statutory expense line, where the ALM path had booked them as G&A (100% of that line in the G3 baseline). |
| Commissions expensed as incurred, no DAC (71 ¶2) | all paths | **Partial.** No path emits a commission cash flow; `CommissionsConfig` carries a GAAP `deferrable` flag but nothing posts. `00515500` and `00513000` exist and are unused. |
| Ceded premiums reduce premium income (61R ¶25) | reinsurance bridge | Conforms (`00519000`; presentation nets it). |
| Reinsurer's benefit payments reduce benefits (61R ¶27) | reinsurance bridge | **Fixed 2026-09-08**, recoded 2026-09-14. Recoveries had been credited to the recoverable asset, driving it negative; `ceded_maturity_benefit` had no mapping. All three now credit a recovery account, split by benefit type. |
| Reserve credit reduces reserves, not an asset (61R ¶37) | reinsurance bridge | **Fixed 2026-09-08.** Had posted against Reinsurance Premiums Payable / cash. Now DR `00219000` / CR reserve expense. |
| Allowances on reinsurance ceded are income (61R ¶30) | reinsurance bridge | Conforms (`00419042`). |
| Modified coinsurance, funds withheld, experience refunds (61R ¶34–41) | — | Not modeled. |
| IMR for interest-related realized gains (7 ¶2) | ALM forced sales (reinvest-liquidation R5) | **Gap.** Realized G/L on bond sales goes straight to `00413500`. On the statutory basis the interest-related portion is deferred to the IMR liability and amortized into investment income over the remaining life of the assets sold. |
| AVR (7 ¶2) | — | Not modeled. The AG 53 default charges on reinvestment are an earned-rate assumption, not an AVR. |
| Bonds at amortized cost for an AVR filer (26 ¶21.a) | ALM asset portfolio | **Partial.** `AssetPortfolio.book_value` is cash + bond **par** + policy loans. For reinvested bonds this is right by construction — `purchase_bonds` buys at par with the coupon set to the curve rate, so par *is* amortized cost. It diverges for **loaded inforce holdings**: the holdings CSV carries `book_yield`, the loader puts it in `BondHolding.purchase_yield`, and nothing computes a carrying value from it. A bond loaded at a premium or discount is carried at par. |
| Asset-backed securities (43R) | MBS + structured holdings | **Not assessed.** |
| Derivatives (86) | interest-rate swaps | **Not assessed.** |
| Net investment income (34) | ALM block path | **Gap.** Coupon income and the earned rate are computed in the asset model but no investment income is posted; `00413512` exists and is unused. Loan interest is the exception: it posts to `30412540`. |
| Policy loans at unpaid balance in the general account, loan interest in investment income (49 ¶4, ¶7) | ALM asset portfolio | **UL: partial, since 2026-09-14.** Loan interest posts as investment income against the loan asset `30112500`. The loan balance itself is carried as memo (`30612500`), not on the asset account, because the engine's loan partitions account value without a funding leg and booking an advance would manufacture a cash movement. **Whole-life families: conforms, since 2026-11-06** (`spec/policy-loans`). The loan is carried on `20112500` at its unpaid balance, accrued interest included; advances and repayments settle in cash; interest is capitalised as investment income on `20412540`; the inforce loans open on the first row against `20412500`. A benefit is gross, with the loan it settles credited to the asset, and a loan it could not settle is a loss (`20512500`). Non-admission of a loan above the cash value (49 ¶5) is not modelled: an overloan ends the policy on notice first. |
| Mean-reserve / deferred-premium asset (51R ¶25–27) | — | Not applicable: reserves are exact monthly values, so there is no terminal-reserve adjustment and no deferred premium asset. |
| Policyholder dividends (51R ¶30–33), advance premiums (¶29), coupons (¶34) | par WL (`spec/par-wl` T-301) | **Dividends, since 2026-11-06.** Paid or applied dividends post to `20518000`, and the dividend earned so far is carried on `20218000` through its change, so dividends incurred are paid plus the change. Dividends applied to PUA and OYT post as premium (`20411003`), and accumulations are a deposit-type liability (`20218010`). Advance premiums and coupons are not modeled. |
| Deposit-type contracts (52) | — | Not modeled. |
| Separate accounts (56) | VUL | **Gap.** `VariableUniversalLife` resolves to `UL_BASIC` and posts to general-account codes. The reference taxonomy lists separate-account assets and liabilities (1600 / 2500); the code chart has none. |

## Gaps, in the order they distort a statutory view

1. **No statutory reserve change for UL on the ALM ledger.** Term and whole
   life book their reserve since 2026-09-14. UL books its account value and the
   releases from it, which is the GAAP reserve under FAS 97 and not the CRVM
   reserve statutory wants in the summary of operations. The mechanics exist
   (`reserve_expense`, `ReserveChange` with a counterpart, the block-path
   `reserve_entries`); what is missing is a UL section declaring `ReserveChange`
   and a decision on which computed basis is the booked statutory reserve.
2. **No investment income posting.** Without it the statutory net income is
   unreadable from the ledger even after 1. `00413512` waits for it.
3. **IMR** for the R5 forced-sale gains and losses.
4. **Commissions** are configured but never emitted. `acquisition_expense` sits
   in suspense pending the capitalise-or-expense decision.
5. **Presentation coverage.** `[[presentation]]` covers the premium accounts
   and the charge-income accounts. Every other account is read through its
   chart-row `account_type`, which is correct on the statutory basis and
   silent on GAAP. Nothing enforces that a GAAP-only concept (DAC) never
   receives a statutory presentation; it is convention. The charge-income
   accounts `30417541` / `30417542` are **omitted from statutory presentation
   by decision** (2026-09-15): the requirement is that the charges are
   captured to distinct codes, and a statutory statement is a mapping from
   codes to lines in which those two codes map to nothing. Their row-type
   fallback is not a statutory line.
6. **Separate accounts** for VUL.
7. **Asset carrying value.** Bonds are carried at par rather than amortized
   cost for holdings loaded off par (26), and the statutory basis for MBS,
   structured securities (43R) and swaps (86) has not been assessed. Nothing
   posts an asset carrying value to the ledger today, so this distorts no
   ledger line — but it is load-bearing for the IMR in 3 and for the statement
   value that seeds `A0` in the GPVAD stochastic reserve.

Items 1–3 change the asset march or the ledger baselines
(`tests/golden/alm_ledger_baseline*.tsv`) and are decisions for the actuary,
not silent fixes.

## Change log

- **2026-11-06** — SSAP No. 49 for the whole-life families (`spec/policy-loans`
  T-304): the loan on `20112500`, cash-settled, interest on `20412540`, the
  opening loans on `20412500`, the loss on `20512500`, memo `20612500`. UL's
  row is unchanged.
- **2026-09-15** — document revised to the eight-digit chart. Posting table
  recoded and extended to the UL items, loan interest, maintenance expense and
  the memo series; the basis-prefix convention replaced by the presentation
  model; conformance rows and gaps updated for the 2026-09-14 changes below.
  No posting behaviour changed.
- **2026-09-14** — term and whole life book a statutory reserve on the block
  path (#133 PR-3, `00214000` / `00514050`). The reinsurance bridge and
  `default_account_mappings` recoded to eight digits (#125, #126); recoveries
  split by benefit type. Insurance in force and surrender value in force added
  to the memo series (#124). Loan interest posts to `30412540` against the loan
  asset (#122). Interest credited (`30517540`) and the account-value releases
  (`30514050`) mapped; suspense reads zero on the per-product path (#116,
  #117). Maintenance expense leaves suspense (#114). The whole ALM path recoded
  to eight digits (#112). Premium recoded to family accounts and the
  `[[presentation]]` section introduced (#110). Migrations `20260914000001`
  through `20260914000010`.
- **2026-09-14** — company expense is spent: `net_cash_flow` subtracts the
  projected acquisition and maintenance expense and no longer subtracts the
  policy charges deducted. Closes the second half of the 2026-09-12 item.
- **2026-09-13** — suspense (`A1090`, now `00110190`), the policyholder
  account value and policy loan counterparts (`L2060` / `A1150`, now
  `30214010` / `30112500`). An unmapped category posts to suspense instead of
  nowhere.
- **2026-09-12** — UL policy charges split out of `expenses_paid` into
  `policy_charges_deducted` and removed from the statutory expense line; G&A
  receives block overhead alone. `net_cash_flow` and every projected number
  were unchanged, deliberately. ClickHouse migration 18 adds
  `total_policy_charges`; the ledger baseline lost its G&A row. Migration
  note: [`../migrations/policy-charges-out-of-expenses.md`](../migrations/policy-charges-out-of-expenses.md).
- **2026-09-11** — added "What SSAP binds, and what it does not": SSAP governs
  the statutory basis only, SAP is a modification layer over GAAP rather than a
  parallel system (Preamble ¶27), and the binding instrument is the domiciliary
  state's prescribed practices, not the Manual (¶29). Records that this ledger
  encodes NAIC SAP and models no prescribed or permitted practice.
- **2026-09-11** — audited every paragraph citation in this document against the
  2026 manual. Sixteen of seventeen verified; the UL-deduction rule was citing
  51R ¶14, which is about *waiver* of deductions, and now cites ¶5 with ¶35.
  Added the ¶27 Valuation Manual carve-out and why it does not bite, and the
  asset-side statements (26 Bonds, 43R Asset-Backed Securities, 86 Derivatives)
  the SSAP table omitted while RIPS models all three asset types. No posting
  behaviour changed.
- **2026-09-08** — reserve movements post against the reserve expense account,
  never cash (`is_reserve_movement`, `reserve_expense`); reinsurance recoveries
  credit a recovery account, the ceded reserve credit is a contra-liability
  against reserve expense, and the ceded maturity benefit is mapped; migration
  `20260908000000`.
- **2026-09-07** — surrender benefits get their own account.
- **2026-09-06** — matured endowments get their own account.
