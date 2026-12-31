# Chart of Accounts

The accounts the RIPS ledger posts to, the numbering standard they follow, and
the rules that decide when a quantity earns a new one. The canonical chart lives
in `config/chart_of_accounts.toml` (loaded by `standard_accounts()` in
`insurance-core/src/chart_of_accounts.rs`), mirrored to the `chart_of_accounts`
table in the books of record by the migrations under `migrations/`. This
document describes that chart; it does not decide where a quantity posts. That
judgment lives in `config/product_mappings.toml` — see
[projection_to_ledger.md](projection_to_ledger.md) for how a computed value
becomes a posting.

Contents:

1. [The numbering standard](#1-the-numbering-standard-aa-bb-cc-dd)
2. [The chart as coded](#2-the-chart-as-coded)
3. [Rules for new accounts](#3-rules-for-new-accounts)
4. [Legacy letter-coded accounts](#4-legacy-letter-coded-accounts)
5. [Chart change log](#5-chart-change-log)
6. [Appendix A — ASC 944 reference taxonomy](#appendix-a--asc-944-reference-taxonomy)

## 1. The numbering standard: AA-BB-CC-DD

Every account added since 2026-09-14 is **eight digits in four pairs, stored
bare** — no separators, no type letter.

| Segment | Meaning | Values in use |
|---|---|---|
| `AA` | product **family** | `00` unallocated / corporate · `10` term · `20` whole life · `30` universal life · `40` annuity · `45` (reserved) |
| `BB` | statement element | `11` asset · `21` liability · `31` equity (reserved) · `41` revenue · `51` benefits and expenses · `61` memo / statistical |
| `CC` | account family | `01` cash, clearing, suspense · `10` premium · `20` receivables · `25` policy loans · `30` deferred acquisition cost · `35` investment income and gains · `40` reserves and account values · `55` commissions · `60` death benefits · `65` surrender and maturity benefits · `70` annuity and living benefits · `75` policy charges and interest credited · `80` policyholder dividends · `85` general and maintenance expense · `90` reinsurance · `95` lives and statistical |
| `DD` | subtype | `00` total / none (and statutory reserve liability on `CC = 40`) · `01` first year (on `CC = 10/55`), or GAAP reserve liability (on `CC = 40`) · `02` renewal (on `CC = 10/55`), or tax reserve liability (on `CC = 40`) · `03` dividends applied (premium bought by a dividend), or AG 43 CTE70 reserve liability (`CC = 40`) · `04` AG 43 CTE95 reserve liability (`CC = 40`) · `10` account value · `12` net · `20` death · `21` / `22` / `23` / `24` paid-up additions bought, one-year term bought, paid-up additions in force, insurance in force with its additions (par WL) · `25` insurance in force (plain whole life, where `20` is ISWL's) · `30` surrender · `31` surrender value beside a guaranteed cash value (ISWL, where `30` is the GCV) · `32` maturity (`37` fixed-annuity maturity) · `33` surrender value with paid-up additions (par WL) · `34` surrender value, the GCV (plain whole life) · `40` interest · `41` cost of insurance · `42` expense or admin charge · `43` surrender charge · `44` rider fee · `45` uncollectable charges collected · `50` increase in reserves (statutory) · `51` increase in reserves (GAAP) · `52` increase in reserves (tax) · `53` / `54` increase in reserves (AG 43 CTE70 / CTE95) · `90` suspense, offset, or reinsurance subtype |

So `30411001` reads *universal life / revenue / premium / first year*, and
`00514050` reads *unallocated / expense / reserves / increase*.

The segments are a **semantic layer** over the digits. `30-41-10-01` and a
conventional label like `R4010` can both be rendered from the code; neither is
stored. Storing a presentation makes it the fact, which is how a type letter
once baked one basis's classification into an identifier that has more than one
answer (see [§4](#4-legacy-letter-coded-accounts)).

The scheme derives from a sample taxonomy the actuary supplied
(`accounting_design/account_code_example.md`). It is a carrying-code design,
not a regulatory chart. Standardised statutory presentation is a **mapping
from these codes onto the ASC 944 reference taxonomy** in
[Appendix A](#appendix-a--asc-944-reference-taxonomy), which is why that
taxonomy is kept.

## 2. The chart as coded

State of `config/chart_of_accounts.toml` / `standard_accounts()`. "Posts from"
names the item, category, or mapping key in `config/product_mappings.toml` that
lands on the account; "nothing" means the account exists and no path posts to it.

### Assets (`BB = 11`)

| Code | Name | Posts from | Notes |
|---|---|---|---|
| `00110100` | Cash and Cash Equivalents | the `cash` counterpart of every cash flow | |
| `00110190` | Suspense - Unclassified Cash Flows | the `suspense` key; any item whose account is `unassigned` | **Control account.** Supposed to read zero; a non-zero balance is the alert and the amount. An asset so that an unexplained amount cannot move earnings. Reads zero on the per-product path since 2026-09-14. |
| `00112090` | Reinsurance Recoverables | nothing | The recoverable is not the recovery; no ceded category posts here yet. |
| `30112500` | Policy Loans | the `policy_loan` counterpart; `loan_interest` capitalises here | SSAP No. 49 — an admitted asset. Cash-settled since `spec/ul-loans` (O-1): an advance is DR here / CR cash, a repayment and each benefit's release CR here, so the running balance is the loans in force, and the memo `30612500` carries the same level. |
| `20112500` | Policy Loans - Whole Life | the `policy_loan` counterpart on the whole-life sections that offer loans; `loan_advanced`, `loan_repaid`, `loan_released_at_*`; the opening loans | SSAP No. 49 (`spec/policy-loans`, actuary 2026-11-06). Settled in **cash** (O-3), unlike UL's: the advance DR here / CR cash, a repayment or the loan a benefit settles DR cash / CR here. Interest capitalises here. Its running balance is the loans in force from the first row (REQ-703). |

### Liabilities (`BB = 21`)

| Code | Name | Posts from | Notes |
|---|---|---|---|
| `00214000` | Policy Reserves - Unallocated | `ReserveChange` on term and whole-life sections | The statutory net-level-premium reserve for fixed products (#133). Posted as the monthly change, DR `00514050` / CR here on an increase. Presented only on statutory statements (`basis_only = true`). |
| `00214001` | Policy Reserves - Unallocated - GAAP | `gaap_reserve` in `[alm.accounts]` | GAAP reserve liability (`DD = 01` on `CC = 40`). Posted DR `00514051` / CR here on an increase. Separate account from `00214000` so statutory and GAAP balances never aggregate; presented only on GAAP statements (`basis_only = true`). |
| `00214002` | Policy Reserves - Unallocated - Tax | `tax_reserve` in `[alm.accounts]` | Tax reserve liability (`DD = 02` on `CC = 40`, IRC §807). Posted DR `00514052` / CR here on an increase. Presented only on tax statements (`basis_only = true`). |
| `30214010` | Policyholder Account Values | the `policy_liability` counterpart | The balance the contract defines, **not a reserve**. Every charge, interest credit, and account-value release moves against it. |
| `00219000` | Reserve Credit for Reinsurance Ceded | `ceded_reserve_change` | Contra-liability; DR here / CR reserve expense (SSAP No. 61R ¶37). |
| `40214003` | Policy Reserves - Variable Annuity - AG 43 CTE70 | `ag43_cte70_reserve` in `[alm.accounts]` | AG 43 / VM-21 CTE70 stochastic reserve liability (`DD = 03` on `CC = 40`), counterpart `40514053`. Separate account from statutory/GAAP/Tax so distinct reserve bases never aggregate; `basis_only = true`. |
| `40214004` | Policy Reserves - Variable Annuity - AG 43 CTE95 | `ag43_cte95_reserve` in `[alm.accounts]` | AG 43 / VM-21 CTE95 stochastic reserve liability (`DD = 04` on `CC = 40`), counterpart `40514054`; `basis_only = true`. |
| `40214010` | Policyholder Account Values - Annuity | the `policy_liability` counterpart on VA / RILA sections | The variable/index annuity's account value (`spec/variable-annuity` D-5). |
| `40214011` | Policyholder Account Values - Fixed Annuity | the `policy_liability` counterpart on the fixed-annuity sections (`MYGA_US_S`) | The fixed annuity's account value (`spec/fixed-annuity` D-9, DQ-1): a general-account balance, kept apart from the VA's so each product type can be identified. Reported under the basis name `account_value`, as the VA's. |
| `20214000` | Policy Reserves - Interest-Sensitive Whole Life | `ReserveChange` on the ISWL sections | The statutory reserve, max(CRVM, GCV, fund), on its full monthly change against `00514050` (`spec/iswl` T-301). |
| `20214010` | Side Fund - Interest-Sensitive Whole Life | the `policy_liability` counterpart on the ISWL sections | A deposit-type liability (REQ-307) moved by the fund's own flows, so its running balance is the fund, negative included: the opening fund and the gross premium in from `20514011`, the charges, interest, releases and fund-paid premium out, and the charges the cap keeps out of income to `20214090`. Verified on an audited run: 114,076.23 against a fund in force of 114,076.21. |
| `20214090` | Uncollected Side Fund Charges - ISWL | `uncollected_fund_charges` on the ISWL sections | Charges the fund was assessed and could not recognise as income (REQ-106): DR `20214010` / CR here. A negative fund leaving with a dying or lapsing life comes back out of it, never through P&L. |
| `20218000` | Dividend Liability - Par WL | `dividend_liability` on the par WL sections | The dividend earned so far this policy year (REQ-603, Q-9), posted as its monthly change against `20518000` (sub-account `accrual`): it grows month by month and reverses when the anniversary pays it. ASC 944 `2310` (`spec/par-wl` T-301). |
| `20218010` | Dividend Accumulations - Par WL | the `policy_liability` counterpart on the par WL sections | A deposit-type liability holding both deposits (accumulation and premium reduction): dividends in from `20518000`, interest in from `20518040`, the deposits in force on the block's first row from `20514013`; out to cash as paid (`deposit_paid`) or as premium (`premium_from_fund`). ASC 944 `2320`. |

### Revenue (`BB = 41`)

| Code | Name | Posts from | Notes |
|---|---|---|---|
| `00411000` | Premium - Unallocated - Total | the `PremiumReceived` category | Required at load because every product emits it; the block path posts through the two partitioned items below instead. |
| `00411001` / `00411002` | Premium - Unallocated - First Year / Renewal | `first_year_premium` / `renewal_premium` default | The `[[items]]` default; every product overrides to its family. |
| `10411001` / `10411002` | Premium - Term Life | term sections | Revenue on both bases (`[[presentation]]`). |
| `20411001` / `20411002` | Premium - Whole Life | whole-life sections | Revenue on both bases. |
| `30411001` / `30411002` | Premium - Universal Life | `UL_BASIC` | Revenue statutorily; a **policyholder deposit** under FAS 97. Same posting, two statements — see [§3](#3-rules-for-new-accounts). |
| `30412540` | Policy Loan Interest Income | `loan_interest` | DR `30112500` / CR here. |
| `20412540` | Policy Loan Interest Income - Whole Life | `loan_interest` on the whole-life sections that offer loans | DR `20112500` / CR here: capitalised, never cash (O-6). |
| `30412500` | Policy Loans Opening Balance - UL | `loan_opening` on `UL_BASIC`, the block's first row | DR `30112500` / CR here, by the UL loans in force at the extract, accrued interest included: UL's loan is cash-settled like whole life's (`spec/ul-loans` O-1, O-2; actuary, 2026-11-07). |
| `20412500` | Policy Loans Opening Balance - Whole Life | `loan_opening`, the block's first row | DR `20112500` / CR here, by the loans in force at the extract, accrued interest included: funded from P&L as ISWL's opening fund (`20514011`) and par WL's deposits (`20514013`) are, on the other side because the loan is an asset (actuary, 2026-11-06). |
| `40411001` | Premium - Variable Annuity - Single | `first_year_premium` on VA / RILA sections | The single consideration: `Annuity Considerations` (Revenue) statutorily and `Policyholder Deposits` (Liability) on GAAP by `[[presentation]]`. |
| `40417542` | Contract Charge Income - Annuity | `expense_charges` on VA / RILA sections | M&E and admin charges, against `40214010`; sub-accounts `me` / `admin` (GMDB rider fees moved to `40417544` on 2026-09-17). |
| `40417543` | Surrender Charge Income - Annuity | `withdrawal_surrender_charge` on VA / RILA sections | The charge on a withdrawal's excess over the free allowance. Activates `DD = 43`. The charge on a full surrender stays inside the account-value release, as for UL. |
| `40411011` | Premium - Fixed Annuity - Single | `first_year_premium` on the fixed-annuity sections | The single consideration; presented as the VA's `40411001`. |
| `40417546` | Surrender Charge Income - Fixed Annuity | `withdrawal_surrender_charge` on the fixed-annuity sections | The charge on a withdrawal's excess; presented as the VA's `40417543`. |
| `40417544` | Rider Fee Income - Annuity | `gmdb_fee` and `glwb_fee` on the VA sections, sub-accounts `gmdb` / `glwb` | A fee on a guaranteed **benefit base**, not on the account value: it buys a guarantee rather than the administration of a fund, and goes on being owed when the fund does not. The GMDB fee moved here off `40417542` with the GLWB's (actuary, 2026-09-17), so `40417542` is M&E and administration alone. Activates `DD = 44`. |
| `00413500` | Realized Capital Gains (Losses) | `RealizedCapitalGainLoss` | Forced sales under reinvest-liquidation R5. |
| `00413520` | Realized Derivative Gains (Losses) - Hedging | `hedge_realized_pnl` in `[alm.accounts]` | Dynamic VA hedging realized cash P&L (futures VM, swap carry, swap unwind MTM; `spec/va-dynamic-hedging` D4, #450). Sign-aware against Cash `00110100`. |
| `00513520` | Derivative Transaction and Roll Costs | `hedge_trading_costs` in `[alm.accounts]` | Dynamic VA hedging futures/swap trading and roll friction (`spec/va-dynamic-hedging` D4, #450). Outgo against Cash `00110100`. |
| `00413512` | Net Investment Income | nothing | Named by `default_account_mappings` only. The statutory gap is recorded in [statutory_accounting.md](statutory_accounting.md). `DD = 12` because `00413500` was already taken by realized gains; from scratch the two would be the other way round. |
| `30417541` | Cost of Insurance Charges | `coi_charge` | Counterpart `30214010`, never cash. Presented as GAAP revenue and grouped with `Policyholder Account Values` (Liability) statutorily via `[[presentation]]` (decided 2026-09-17 so fund deductions net against the fund statutorily rather than double-counting premium income). |
| `30417542` | Policy Charge Income | `expense_charges` | As above. |
| `30417545` | Uncollectable Charges Collected | `uncollectable_charges_collected` | Charges the account value could not pay in their own month, collected by a later premium before it pays anything else. **One account for the pot** (actuary, 2026-09-30): each charge is documented on `30417541` / `30417542` when collected in its own month, and a catch-up is not split back by charge. Counterpart `30214010`; presented like the other charge income. Activates `DD = 45`. |
| `20417541` / `20417542` | Cost of Insurance Charges / Load Income - ISWL | `coi_charge` / `expense_charges` on the ISWL sections | Against `20214010`. Only the charge income the cap allows posts: the COI a negative fund cannot pay (`coi_charge_shortfall`) posts to no account (REQ-106). Presented statutorily on the side fund's line, as UL's charges are. |
| `20417545` | Uncollected Side Fund Charges Collected - ISWL | `uncollectable_charges_collected` on the ISWL sections | What a later premium collects of `20214090` when it pays down a negative fund: DR `20214090` / CR here, as UL's `30417545`. |
| `20411003` | Premium - Dividends Applied - Par WL | the `dividends_applied` counterpart on the par WL sections | Dividends applied to paid-up additions and one-year term buy insurance, which statutory counts as premium: DR `20518000` / CR here. The reserve they add books through `ReserveChange`. Activates `DD = 03`. |
| `00419020` / `00419030` / `00419032` | Reinsurance Recoveries - Death / Surrender / Maturity | `ceded_death_claim` / `ceded_surrender` / `ceded_maturity_benefit` | `DD` matches the direct benefit accounts, so ceded reads against direct. |
| `00419042` | Ceding Commission Income | `ceding_commission` | `DD = 42`: the reinsurer's allowance for acquisition and admin cost. |

### Benefits and expenses (`BB = 51`)

| Code | Name | Posts from | Notes |
|---|---|---|---|
| `30512500` | Loss on Policy Loans - UL | `loan_loss` on `UL_BASIC` | A UL loan a benefit was too small to settle (`spec/ul-loans` REQ-304), or that a policy carried off the books with no benefit (REQ-404). UL's advances, repayments and releases post to `30112500` against cash, through the whole-life loan items. |
| `20512500` | Loss on Policy Loans - Whole Life | `loan_loss` | The loan a benefit was too small to settle (Q-2): DR here / CR cash, restoring the cash the floored payout did not pay. Benefits post gross; the loan released and this loss reconcile them to the cash paid. |
| `00513000` | DAC Amortization | nothing | `default_account_mappings` only. The DAC asset would be `00113000`; nothing computes one. |
| `00514050` | Increase in Aggregate Reserves - Unallocated | the `reserve_expense` counterpart; fixed-product `ReserveChange` | SSAP No. 51R ¶35 — the statutory reserve change is a summary-of-operations item, never cash. Presented only on statutory statements (`basis_only = true`). |
| `00514051` | Increase in Aggregate Reserves - Unallocated - GAAP | `gaap_reserve_expense` in `[alm.accounts]` | GAAP reserve change expense (`DD = 51` on `CC = 40`), counterpart to `00214001`. Presented only on GAAP statements (`basis_only = true`). |
| `00514052` | Increase in Aggregate Reserves - Unallocated - Tax | `tax_reserve_expense` in `[alm.accounts]` | Tax reserve change expense (`DD = 52` on `CC = 40`), counterpart to `00214002`. Presented only on tax statements (`basis_only = true`). |
| `30514050` | Increase in Aggregate Reserves (UL) | `av_released_at_death` / `av_released_at_lapse` | Under FAS 97 the reserve **is** the account value, so a release is the change in reserve: DR `30214010` / CR here. `sub_account` `av_death` / `av_lapse` keeps the causes apart. |
| `00515500` | Commission Expense | nothing | `default_account_mappings` only. No path emits a commission cash flow. |
| `00516020` / `30516020` | Death Benefits - Unallocated / UL | `death_claims` default / `UL_BASIC` | Term and whole life use the `00` row. |
| `00516530` / `30516530` | Surrender Benefits - Unallocated / UL | `surrender_benefits` default / `UL_BASIC` | |
| `00516532` / `30516532` | Maturity Benefits - Unallocated / UL | `maturity_benefit` default / `UL_BASIC` | |
| `30517540` | Interest Credited to Account Value | `interest_credited` | An expense that increases a liability: DR here / CR `30214010`. No `00` twin, because a term contract credits no interest. |
| `20517540` | Interest Credited to Side Fund - ISWL | `interest_credited` on the ISWL sections | DR here / CR `20214010`. |
| `20514011` | Side Fund Deposits - ISWL | `premium_to_fund` and `fund_opening` on the ISWL sections | DR here / CR `20214010`: the gross premium into the fund, and the inforce fund on the block's first row (as the reserve's opening level posts through P&L in month 1). |
| `20518000` | Dividends to Policyholders - Par WL | `dividend_paid_cash`, `dividend_to_deposit`, `dividend_to_pua`, `dividend_to_oyt` and `dividend_accrual` on the par WL sections, sub-accounts `cash` / `deposit` / `pua` / `oyt` / `accrual` | One account, tagged by option (actuary, 2026-11-06): the statement shows one line, and the election mix is a `GROUP BY sub_account`. Dividends incurred are the dividends paid or applied plus the change in `20218000`. ASC 944 `5410`. Activates `CC = 80`. |
| `20518040` | Interest on Dividend Accumulations - Par WL | `interest_credited` on the par WL sections | DR here / CR `20218010`. ASC 944 `5430`. |
| `20514013` | Dividend Accumulations Opening Balance - Par WL | `deposit_opening` on the par WL sections | DR here / CR `20218010`: the deposits in force on the block's first row, as ISWL's opening fund posts to `20514011`. A modelling entry, presented on no statement line. |
| `20514010` | Side Fund Released - ISWL | `av_released_at_death` / `av_released_at_lapse` on the ISWL sections | DR `20214010` / CR here. Not named a reserve increase: the statutory reserve's own change posts to `00514050`. |
| `40517540` | Fund Growth Credited - Variable Annuity | `interest_credited` on `VA_GROWTH` | Signed: a rising month DR here / CR `40214010`, a falling month the reverse (the VUL swap). |
| `40516020` / `40516530` | Death Benefits / Surrender Benefits - Annuity | `death_claims` / `surrender_benefits` and `withdrawal_amount` (sub-account `withdrawal`) on VA / RILA sections | |
| `40516532` | Maturity Benefits - Annuity | `maturity_benefit` on VA / RILA sections | Dedicated maturity benefit account (`20261204000001`), keeping annuity maturities separate from surrenders. |
| `40517000` | Guaranteed Living Benefit Payments - Annuity | `glwb_payment` on the VA sections | The insurer's own money, paid under a GLWB rider once the account value is gone — against **cash**, because there is no account value left to reduce. Not a withdrawal, which moves the policyholder's balance against `40214010`; one account for both would hide the distinction a VM-21 reserve asks about first. Activates `CC = 70`. |
| `40514050` | Increase in Aggregate Reserves - Annuity | `av_released_at_death` / `av_released_at_lapse` / `av_released_at_maturity` on VA / RILA sections | As `30514050`: the release of the account value is the change in the FAS 97 reserve. |
| `40514053` | Increase in Aggregate Reserves - Variable Annuity - AG 43 CTE70 | `ag43_cte70_reserve_expense` in `[alm.accounts]` | AG 43 / VM-21 CTE70 reserve change expense (`DD = 53` on `CC = 40`), counterpart to `40214003`; `basis_only = true`. |
| `40514054` | Increase in Aggregate Reserves - Variable Annuity - AG 43 CTE95 | `ag43_cte95_reserve_expense` in `[alm.accounts]` | AG 43 / VM-21 CTE95 reserve change expense (`DD = 54` on `CC = 40`), counterpart to `40214004`; `basis_only = true`. |
| `40517546` | Interest Credited - Fixed Annuity | `interest_credited` on the fixed-annuity sections | The declared rate through the guarantee period, then the block's credited rate, never below the GMIR. Never negative. |
| `40516535` | Partial Withdrawals - Fixed Annuity | `withdrawal_amount` on the fixed-annuity sections | Against `40214011`. |
| `40516026` / `40516536` | Death Benefits / Surrender Benefits - Fixed Annuity | `death_claims` / `surrender_benefits` on the fixed-annuity sections | Death pays max(AV, MGSV); a surrender pays max(AV − charge, MGSV). The MGSV paid when withdrawals empty the account (DQ-2) posts with surrenders. |
| `40516537` | Maturity Benefits - Fixed Annuity | `maturity_benefit` on the fixed-annuity sections | Dedicated fixed-annuity maturity benefit account (`20261204000001`). |
| `40514051` | Increase in Aggregate Reserves - Fixed Annuity | `av_released_at_death` / `av_released_at_lapse` / `av_released_at_maturity` on the fixed-annuity sections | As `40514050`. Where the floor binds, the benefit exceeds the release and the difference is P&L. |
| `00518500` | General and Administrative Expense - Unallocated | `expense_charge` (singular) in `[alm.accounts]` — block overhead; `maintenance_expense` default | Company expense belonging to no policy. |
| `30518500` | Maintenance Expense - Universal Life | `maintenance_expense` on `UL_BASIC` | Same family as `00518500`, different attribution. |
| `00519000` | Reinsurance Premiums Ceded | `ceded_premium`, `yrt_premium` | Treaty type is a dimension (`sub_account`), not a subtype, so both share `DD = 00`. |

### Memo / statistical (`BB = 61`)

Quantities that belong in reporting and must never reach the trial balance as
economics. Each posts its **monthly change**, not its level, so the running
balance equals the level at any month. Each pairs against the offset, so a memo
entry balances like any other and the balance check needs no exception.
Opt-in: remove `memo_offset` from `[alm.accounts]` and nothing posts.

Par WL adds the first **flows** (`MemoFlow`, `spec/par-wl` T-301): a month's
amount posted as it is, so the running balance is the amount to date. A level
posted as a flow would sum its months; a flow posted as a change would read
as this month's amount alone.

| Code | Name | Posts from |
|---|---|---|
| `30612500` | Memo - Policy Loan Balance | `memo_policy_loan_balance` |
| `20612500` | Memo - Policy Loan Balance - Whole Life | `memo_policy_loan_balance` on the whole-life sections that offer loans (DQ-7), beside the real asset on `20112500`. A block mixing UL and whole-life loans is refused at load, since the memo is a block total |
| `30614000` | Memo - Account Value In Force | `memo_account_value` |
| `40614000` | Memo - Account Value In Force - Annuity | `memo_account_value` on the VA sections |
| `40616020` / `40616530` / `40619500` | Memo - Insurance / Surrender Value / Lives In Force - Variable Annuity | `memo_face_amount` / `memo_surrender_value` / `memo_lives_in_force` on the VA sections (2026-11-12, in place of UL's `30616020` / `30616530` / `30619500`). The VA holds the family's canonical DDs |
| `40614011` | Memo - Account Value In Force - Fixed Annuity | `memo_account_value` on the fixed-annuity sections |
| `40616021` / `40616531` / `40619501` | Memo - Insurance / Surrender Value / Lives In Force - Fixed Annuity | `memo_face_amount` / `memo_surrender_value` / `memo_lives_in_force` on the fixed-annuity sections (2026-11-12), the next pair beside the VA's |
| `10616020` | Memo - Insurance In Force - Term | `memo_face_amount` on the term sections (`TERM_10`, `TERM_20`, `TERM_30`), inforce-weighted (2026-11-06, in place of UL's `30616020`). Term has no cash value, so no surrender-value memo |
| `10619500` | Memo - Lives In Force - Term | `memo_lives_in_force` on the term sections (2026-11-12, in place of UL's `30619500`) |
| `20614000` | Memo - Side Fund In Force - ISWL | `memo_account_value` on the ISWL sections |
| `20616530` | Memo - Guaranteed Cash Value In Force - ISWL | `memo_guaranteed_cash_value` on the ISWL sections (inforce-weighted) |
| `20616020` | Memo - Insurance In Force - ISWL | `memo_face_amount` on the ISWL sections (inforce-weighted) |
| `20616531` | Memo - Surrender Value In Force - ISWL | `memo_surrender_value` on the ISWL sections: max(GCV, fund), inforce-weighted |
| `20614010` | Memo - Dividend Accumulations In Force - Par WL | `memo_account_value` on the par WL sections |
| `20616023` | Memo - PUA Insurance In Force - Par WL | `memo_pua_face_in_force` on the par WL sections (inforce-weighted) |
| `20616024` | Memo - Insurance In Force - Par WL | `memo_face_amount` on the par WL sections: base face + PUA + OYT, inforce-weighted (actuary, 2026-11-06, as ISWL's `20616020`) |
| `20616533` | Memo - Surrender Value In Force - Par WL | `memo_surrender_value` on the par WL sections: GCV + PUA cash value, inforce-weighted. `DD = 33`, as `32` is maturity |
| `20616025` | Memo - Insurance In Force - Whole Life | `memo_face_amount` on the plain whole-life sections (`WL_20PAY`, `WL_LIFE`), inforce-weighted (actuary, 2026-11-06, in place of UL's `30616020`) |
| `20616534` | Memo - Surrender Value In Force - Whole Life | `memo_surrender_value` on the plain whole-life sections: the GCV, inforce-weighted. `DD = 34`, as `30`, `31` and `33` are taken and `32` is maturity |
| `20619500` / `20619504` / `20619505` | Memo - Lives In Force - ISWL / Par Whole Life / Whole Life | `memo_lives_in_force` on the ISWL, par WL and plain whole-life sections (2026-11-12, in place of UL's `30619500`). The DD follows each product's insurance-in-force code: `20616020` → 00, `20616024` → 04, `20616025` → 05 |
| `20616021` / `20616022` | Memo - PUA Face / OYT Amount Purchased - Par WL | `memo_pua_face_bought` / `memo_oyt_bought` on the par WL sections: **flows** |
| `20618040` / `20618041` / `20618042` | Memo - Dividend Interest / Mortality / Expense Component - Par WL | `memo_dividend_interest_component` / `_mortality_` / `_expense_` on the par WL sections: **flows**, each after its floor: together, the anniversary dividends (base and PUA). The pro-rata dividends at death and maturity carry no split, so the dividends on `20518000` exceed the three by those. The unfloored components stay in `policy_monthly_period` (actuary, 2026-11-06) |
| `20618500` | Memo - Expected Expense (Dividend Basis) - Par WL | `memo_expected_expense` on the par WL sections: a **flow** |
| `30616020` | Memo - Insurance In Force | `memo_face_amount` (inforce-weighted) |
| `30616530` | Memo - Surrender Value In Force | `memo_surrender_value` (inforce-weighted) |
| `30619500` | Memo - Lives In Force | `memo_lives_in_force` (UL; every other product has its own since 2026-11-12) |
| `00619590` | Memo - Statistical Offset | the other side of every memo posting |

## 3. Rules for new accounts

The `map-item-to-account` skill walks these steps; this is the reasoning
behind them.

- **A different treatment is a different account.** `AA` is the family, not the
  product: all five UL product files carry `30`, because two UL products with
  the same treatment share accounts. Term and UL differ (FAS 60 vs FAS 97), so
  they do not. Anything you merely slice by is a `sub_account` dimension, not
  an account.
- **`00` is the unallocated default.** An item every product has — premium,
  death claims, maintenance expense — gets a `00` row that `[[items]]` names,
  and each product overrides with its family. An item only some products have
  gets no `00` row: `00517540` would name a thing that cannot happen.
- **The account is the fact; the presentation is the opinion.** An account
  carries no basis letter. Where bases disagree about an account's statement
  line or class, `[[presentation]]` in `config/product_mappings.toml` says so
  per basis, and the same posting is read two ways. `account_type` on the chart
  row is the **statutory** reading and is what an account with no presentation
  entry falls back to.
- **The counterpart belongs to the quantity.** `cash`, `policy_liability`,
  `policy_loan`, and `reserve_expense` are counterparts, not categories. An
  item's counterpart is declared on `ProjectionItem`; a mapping states one only
  to override. An undeclared counterpart resolves to none, never to cash.
- **Asset or liability vs revenue or expense is a real decision.** The first
  sits on the balance sheet and does not move earnings; the second moves
  reported earnings the moment it posts. Suspense is an asset for exactly that
  reason.
- **Memo goes in `BB = 61`.** Exposure, counts, and in-force totals never reach
  the trial balance as economics.
- **Choosing a `CC` family or `DD` subtype** for something new: name the
  concept plainly and pick the next free pair that keeps the family readable.
  Record the choice in the change log below. Do **not** reach for an external
  taxonomy to justify it — the eight-digit code is the fact, and statutory or
  GAAP reporting is an **overlay** on it through `[[presentation]]` (actuary,
  2026-09-17). Appendix A is kept as reference, not as a procedure.

## 4. Legacy letter-coded accounts

Before 2026-09-14 the chart used a type letter plus four digits (`A1010`,
`L2010`, `R4010`, `X5010`), and GAAP-only accounts carried a `G` prefix
(`G44450`, `G44470`). That convention put one basis's classification into the
identifier and is **superseded** by the presentation model above.

These accounts remain in the chart because they carry every posting made before
the recode, which a ledger does not rewrite. **No production path posts to them
since 2026-09-14.** Unit tests in `insurance-core` still use `A1010` / `R4010`
as fixtures, and the commented `[blocks.*]` examples in the mapping file still
show the old style.

| Letter code | Name | 8-digit successor |
|---|---|---|
| `A1010` | Cash and Cash Equivalents | `00110100` |
| `A1020` | Investments | — |
| `A1030` | Deferred Acquisition Costs | — (asset would be `00113000`) |
| `A1040` | Premiums Receivable | — |
| `A1050` | Accrued Investment Income | — |
| `A1090` | Suspense - Unclassified Cash Flows | `00110190` |
| `A1150` | Policy Loans | `30112500` |
| `A1210` | Reinsurance Recoverables | `00112090` |
| `L2010` | Policy Reserves | `00214000` |
| `L2015` | Reserve Credit for Reinsurance Ceded | `00219000` |
| `L2020` | Claims Payable | — |
| `L2030` | Unearned Premiums | — |
| `L2060` | Policyholder Account Values | `30214010` |
| `L2430` | Reinsurance Premiums Payable | — (was the wrong home for the reserve credit) |
| `E3010` | Retained Earnings | — |
| `R4010` | Premium Revenue | `00411000` and the family premium accounts |
| `R4020` | Investment Income | `00413512` |
| `R4030` | Realized Capital Gains (Losses) | `00413500` |
| `R4310` | Ceding Commission Income | `00419042` |
| `R4330` | Reinsurance Recoveries | `00419020` / `00419030` / `00419032` |
| `X5010` | Claims Expense | `00516020` / `30516020` |
| `X5020` | Commission Expense | `00515500` |
| `X5030` | DAC Amortization | `00513000` |
| `X5040` | General and Administrative Expense | `00518500` |
| `X5050` | Maturity Benefits Paid | `00516532` / `30516532` |
| `X5060` | Surrender Benefits Paid | `00516530` / `30516530` |
| `X5070` | Increase in Aggregate Reserves | `00514050` / `30514050` |
| `X5310` | Reinsurance Premiums Ceded | `00519000` |
| `G44450` | COI Income | `30417541` |
| `G44470` | Expense Charge Income | `30417542` |

Retiring them (setting `is_active = false`) is a separate decision. The four
short-lived numbered premium accounts `40100001` / `40100002` / `40200001` /
`40200002` (2026-09-14, one day) were retired that way rather than deleted.

## 5. Chart change log

Newest first. "Applied" means applied to the books of record and verified
against the code chart at the time. Migrations are under `migrations/`.

Verified 2026-09-17 (after `20260917000000`): the books of record hold 90 rows,
86 active; the four inactive rows are the retired `401`/`402` premium accounts;
all ten `default_account_mappings` rows point at eight-digit codes.

| Date | Migration | Change | Applied |
|---|---|---|---|
| 2026-12-10 | `20261210000000` | Dedicated dynamic hedging derivative accounts (`spec/va-dynamic-hedging` D4, #450): `00413520` (`Realized Derivative Gains (Losses) - Hedging`, Revenue) and `00513520` (`Derivative Transaction and Roll Costs`, Expense), keeping hedge P&L and trading friction separate from `00413500` and `00518500`. | migration committed |
| 2026-12-08 | `20261208000000` | Ledger schema integrity constraints (#490): adds `chart_of_accounts_account_type_chk`, foreign keys from `default_account_mappings.account_code` to `chart_of_accounts(account_code)`, and `transactions_scope_chk` (permitting `source = 'ledger-aggregation'` rollups with null `policy_id`/`block_id`). | migration committed |
| 2026-12-04 | `20261204000001` | Dedicated annuity maturity benefit accounts (audit item C10): `40516532` (`Maturity Benefits - Annuity`, VA/RILA) and `40516537` (`Maturity Benefits - Fixed Annuity`, MYGA/FA), separating maturity payouts from surrender-benefit accounts. | migration committed |
| 2026-12-04 | `20261204000000` | Variable Annuity AG 43 / VM-21 stochastic reserve accounts (audit item B9): `40214003` / `40514053` (CTE70, `DD = 03/53`) and `40214004` / `40514054` (CTE95, `DD = 04/54`), each with `basis_only = true` in `[[presentation]]`. | migration committed |
| 2026-11-23 | `20261123000000` | Separate 8-digit GAAP (`00214001` / `00514051`, `DD = 01/51`) and Tax (`00214002` / `00514052`, `DD = 02/52`) reserve accounts beside Statutory (`00214000` / `00514050`, `DD = 00/50`) so distinct reserve valuation bases never share an account via `sub_account`. | migration committed |
| 2026-11-22 | `20261122000000` | Reconciled PostgreSQL `migrations/*.sql` with canonical `config/chart_of_accounts.toml` (`ON CONFLICT DO NOTHING` seed of 20 foundational accounts plus `40417544` and `40517000`). | migration committed |
| 2026-11-12 | `20261112000000` | Every product's own memos (actuary, 2026-11-12), none on UL's `30616020` / `30616530` / `30619500` but UL's: the VA's `40616020` / `40616530` / `40619500` (the family's canonical DDs), the fixed annuity's `40616021` / `40616531` / `40619501`, and lives in force for term `10619500`, ISWL `20619500`, par WL `20619504` and plain WL `20619505`. Memo only: the gate cases move on memo accounts alone, amounts unchanged. | applied 2026-11-12 on the user's instruction; verified: 149 rows, 145 active, all ten present with the code chart's names and types |
| 2026-11-10 | `20261110000000` | The fixed annuity's accounts (`spec/fixed-annuity` D-9, DQ-1, actuary 2026-11-10), annuity family, none shared with the VA: `40214011`, `40411011`, `40517546`, `40516535`, `40417546`, `40514051`, `40516026`, `40516536`, memo `40614011`. Posted only by the fixed-annuity sections; the twelve existing gate cases are unmoved. | applied 2026-11-12 on the user's instruction; verified: 139 rows, 135 active, all nine present with the code chart's names and types |
| 2026-11-07 | `20261107000000` | UL policy loans cash-settled (`spec/ul-loans` O-1, O-2, actuary 2026-11-07): `30412500` the opening loans and `30512500` the loss on loans, beside `30112500` / `30412540` / `30612500`. UL's `loan_new_borrowing` / `loan_repayment` and their suspense leg are retired; no shipped UL product has a loan, so the gate cases are unmoved. | applied 2026-11-07 on the user's instruction; verified: 130 rows, both present with the code chart's names and types |
| 2026-11-06 | `20261106000003` | Whole-life policy loans (`spec/policy-loans` T-301, actuary 2026-11-06), one set for plain WL, ISWL and par WL, activating `CC = 25` in the whole-life family: `20112500` the loans, `20412540` their interest, `20412500` the opening loans, `20512500` the loss on loans, memo `20612500`. Posted only by the new loan sections (`WL_20PAY_LOAN`, `ISWL_NP_LOAN`, `PAR_WL_DEMO_LOAN`); the eight existing gate cases are unmoved. | applied 2026-11-07 on the user's instruction; verified: 128 rows, the five present with the code chart's names and types |
| 2026-11-06 | `20261106000002` | Term's own insurance in force: `10616020`, in place of UL's `30616020`. The term ledger-gate case moved on that account alone, amounts unchanged. | applied 2026-11-06 on the user's instruction; verified: 123 rows, 119 active, `10616020` present with the code chart's name and type |
| 2026-11-06 | `20261106000001` | Plain whole life's own insurance and surrender value in force (actuary, 2026-11-06): `20616025` and `20616534`, in place of UL's `30616020` / `30616530`, as ISWL's and par WL's are. Activates `DD = 25` / `34`. The whole-life ledger-gate case moved on those two accounts alone, amounts unchanged. | applied 2026-11-06 on the user's instruction; verified: 122 rows, 118 active, `20616025` / `20616534` present with the code chart's names and types |
| 2026-11-06 | `20261106000000` | The par WL accounts (`spec/par-wl` T-301, actuary 2026-11-06), whole-life family, activating `CC = 80` (policyholder dividends) and `DD = 03` / `21`–`23`: `20218000` dividend liability, `20218010` dividend accumulations, `20518000` dividends (tagged by option), `20518040` interest on accumulations, `20411003` premium from dividends applied, `20514013` opening deposits; memo `20614010`, `20616021`–`20616024`, `20616533`, `20618040`–`20618042`, `20618500`. The par WL section also maps `acquisition_expense` to `00518500` (expensed as incurred, statutory); the repo-wide item stays `unassigned`. | applied 2026-11-06 on the user's instruction; verified: 120 rows, 116 active |
| 2026-11-03 | `20261103000001` | ISWL's own insurance and surrender value in force (actuary, 2026-11-03): `20616020` and `20616531`, in place of UL's `30616020` / `30616530`. `DD = 31` because `20616530` holds the GCV. And `20417545` Uncollected Side Fund Charges Collected, ISWL's mirror of UL's `30417545`: a later premium that pays down a negative fund collects `20214090` into income. | applied 2026-11-03 by the user; verified: 104 rows, 100 active, the three codes present with the code chart's names and types |
| 2026-11-03 | `20261103000000` | The ISWL accounts (`spec/iswl` T-301, actuary 2026-11-03), whole-life family: `20214000` statutory reserve, `20214010` side fund, `20417541` COI, `20417542` loads, `20517540` interest credited, `20514010` fund released, `20514011` deposits into the fund, `20214090` uncollected fund charges, `20614000` and `20616530` memo (fund and GCV in force). Verified on the ISWL gate case: suspense absent, journal balances to 0; on policy 9206 the cap keeps 8,678.34 of COI out of income (to `20214090`, less 692.00 of negative fund released) while 3,241.10 posts to `20417541`; `20214010` closes at the fund in force to 0.02. | applied 2026-11-03 on the user's instruction; verified: 101 rows, 97 active, the ten ISWL codes present with the code chart's names and types |
| 2026-09-30 | `20260930000000` | `30417545` Uncollectable Charges Collected (activates `DD = 45`): a later premium's collection of the charges the account value could not pay, one account for the pot rather than one per charge. Verified on a scratch annual-pay contract with 27 negative months: 1,366.52 posts here, the journal balances to 0. | not yet applied |
| 2026-09-17 | `20260917000000` | The GLWB rider's two accounts (`spec/glwb-rider` FR-7): `40417544` Rider Fee Income (activates `DD = 44`) and `40517000` Guaranteed Living Benefit Payments (activates `CC = 70`). **The GMDB fee moves off `40417542`** onto the new rider-fee account with the GLWB's, so the two rider fees share one account with a `sub_account` per rider and `40417542` carries M&E and administration alone. Verified on a VA run with the GMDB elected: `40417542` 10,739.26 + `40417544` 2,998.30 against the single `40417542` 13,737.51 before, the 0.05 being the cent-rounding of splitting one monthly posting into two (worst month 0.01); the journal balances to 0. The ClickHouse side needs `migrations/clickhouse/29_policy_monthly_period_rider_flows.sql` or per-policy period capture drops its rows. | applied 2026-09-17 on the user's instruction; verified: 90 rows, 86 active. ClickHouse 29 applied the same day — `policy_monthly_period` 45 → 48 columns, its 21,743 existing rows reading zero for all three, and per-policy capture writing again |
| 2026-09-16 | `20260916000000` | The annuity family (`AA = 40`) for the variable annuity (`spec/variable-annuity` D-5): `40411001`, `40214010`, `40517540`, `40417542`, `40417543` (activates `DD = 43`), `40516020`, `40516530`, `40514050`, `40614000`. | applied 2026-09-17 on the user's instruction; verified: 88 rows, 84 active, matches the code chart |
| 2026-09-14 | `20260914000010` | `default_account_mappings` recoded to AA-BB-CC-DD; adds `00413512` Net Investment Income, `00515500` Commission Expense, `00513000` DAC Amortization. The migration's `DO` block refuses a row on an absent or inactive account or a letter code. Both ledger baselines unchanged: `rips-engine` never constructs a `BlockRegistry`, so the table controls nothing that runs today. | applied; verified 2026-09-15 |
| 2026-09-14 | `20260914000009` | Reinsurance bridge recoded: `00519000`, `00419020` / `00419030` / `00419032`, `00419042`, `00219000`, `00112090`. Recoveries now split by benefit type, which `R4330` could not do. Originally gated by unit tests in `projection_engine.rs` (since superseded by `projection_helpers.rs` / `projection_accounting_bridge.rs`). | applied; verified 2026-09-15 |
| 2026-09-14 | `20260914000008` | `30616020` Memo - Insurance In Force, `30616530` Memo - Surrender Value In Force. Inforce-weighted; `30616020` opens at the sum of face over the inforce file to the cent. | applied; verified 2026-09-15 |
| 2026-09-14 | `20260914000007` | `30412540` Policy Loan Interest Income and `30612500` Memo - Policy Loan Balance. Loan interest capitalises onto the **loan**, not account value; `ProjectionItem::LoanInterest` had declared the wrong counterpart. The loan balance is memo because the engine's loan has no funding leg. | applied; 63 active, matches code chart |
| 2026-09-14 | `20260914000006` | Memo series: `30614000`, `30619500`, `00619590`. Posted as the monthly change against the offset; verified end to end (ledger balance equals the summed final-month level). | applied; 61 active |
| 2026-09-14 | `20260914000005` | `30517540` Interest Credited. With the AV releases mapped to `30514050`, **suspense reads zero on the per-product path**. The fallback path keeps a balance, correctly: it declares no product mappings. | applied; 58 active |
| 2026-09-14 | `20260914000004` | `30518500` Maintenance Expense - UL. First item to leave suspense: 31,338.60 moved on both gate paths. | applied; 57 active |
| 2026-09-14 | `20260914000003` | The whole ALM path recoded to AA-BB-CC-DD (crosswalk in [§4](#4-legacy-letter-coded-accounts)). A pure recode: per-account amounts byte-identical on both gate configs with the code stripped. | applied; 56 active |
| 2026-09-14 | `20260914000002` | Premium recoded to family accounts `00411001` … `30411002`; the four `401/402` accounts retired, not deleted. Numbering standard adopted. | applied; 38 active |
| 2026-09-14 | `20260914000001` | First plain-numbered accounts `40100001` / `40100002` / `40200001` / `40200002`, superseded the same day. | applied, then retired |
| 2026-09-13 | `20260913000001` | `A1150` Policy Loans, `L2060` Policyholder Account Values — the two counterparts a UL contract needs. | applied |
| 2026-09-13 | `20260913000000` | `A1090` Suspense. Until then an unmapped category posted nothing and the amount was lost. | applied |
| 2026-09-08 | `20260908000000` | `X5070` Increase in Aggregate Reserves, `L2015` Reserve Credit for Reinsurance Ceded; reserve movements never against cash; recoveries credit `R4330`; ceded maturity benefit mapped. | applied |
| 2026-09-07 | `20260907000000` | `X5060` Surrender Benefits Paid. Surrenders had posted to `X5020` Commission Expense in code and `X5010` Claims Expense in the seed. | applied |
| 2026-09-06 | `20260906000000` | `X5050` Maturity Benefits Paid. | applied |
| 2026-09-03 | `20260903000001`, `20260903000000` | `R4030` Realized Capital Gains; `G44450` / `G44470` GAAP-only charge income. | applied |

## Appendix A — ASC 944 reference taxonomy

The original RIPS design chart, structured on the seven ASC 944 subtopics
(Financial Services — Insurance). It is **not the code chart**. It is kept for
two uses:

1. **Choosing a family for a new account.** The `CC` families in §1 were drawn
   from these ranges (`1150` policy loans, `2060` account values, `5070` change
   in reserves, `4140` policy loan interest), and the next family a product
   needs will usually have a row here already.
2. **Standardised statutory presentation.** A mapping from the 8-digit codes to
   these reference codes is the shape of a statement-format report. The
   crosswalk below covers the accounts that exist today.

### Crosswalk: code chart → reference code

| 8-digit account | Reference code | Reference line |
|---|---|---|
| `00110100` | `1010` | Cash in Bank - Operating |
| `00110190` | `1090` | Suspense |
| `30112500` | `1150` | Policy Loans |
| `20112500` | `1150` | Policy Loans (whole life) |
| `00112090` | `1210` / `1220` | Reinsurance Recoverables - Paid / Unpaid Losses |
| `00214000` | `2010` | Life Insurance Reserves |
| `20214000` | `2010` | Life Insurance Reserves (ISWL) |
| `20214010` | `2060` | Policyholder Account Values (the ISWL side fund) |
| `30214010` | `2060` | Policyholder Account Values |
| `20218000` | `2310` | Dividends Declared and Unpaid (par WL: the dividend earned so far) |
| `20218010` | `2320` | Dividend Accumulations (par WL) |
| `00219000` | contra `2010` | Reserve credit (no reference row; SSAP No. 61R ¶37 makes it a reduction of reserves) |
| `xx4110yy` premium | `4010` | Gross Premiums Written - Direct |
| `30412540` | `4140` | Policy Loan Interest |
| `20412540` | `4140` | Policy Loan Interest (whole life) |
| `20412500` / `30412500` | — | Opening balance; no reference row (a projection's opening entry, as `20514011` / `20514013`) |
| `00413500` | `4210` – `4240` | Realized Investment Gains/Losses |
| `00413512` | `4110` – `4130` | Investment Income |
| `30417541` / `30417542` / `30417545` | `4410` | Policy Administration Fees (GAAP presentation only) |
| `20417541` / `20417542` | `4410` | Policy Administration Fees (ISWL; GAAP presentation only) |
| `00419020` / `00419030` / `00419032` | `4330` | Reinsurance Recoveries |
| `00419042` | `4310` | Ceding Commission Income |
| `00513000` | `5230` | DAC Amortization |
| `20518000` | `5410` | Dividends Declared (par WL) |
| `20518040` | `5430` | Dividend Interest (par WL) |
| `20512500` / `30512500` | `6240` | Loss on Disposal of Assets (the loan a benefit could not settle) |
| `00514050` / `30514050` | `5070` | Change in Policy Reserves |
| `00515500` | `5210` / `5220` | Commission Expense - First Year / Renewal |
| `xx516020` | `5010` | Death Benefits Paid |
| `xx516530` | `5040` | Surrender Benefits Paid |
| `xx516532` | `5020` | Maturity Benefits Paid |
| `30517540` | — | Interest credited (no reference row; GAAP expense (c) under ASC 944-20-45-2) |
| `20517540` / `20514010` | — | Side fund interest credited and released (ISWL) |
| `40214010` | `2060` | Policyholder Account Values (annuity) |
| `40411001` | `4010` | Annuity considerations (deposit under FAS 97 by presentation) |
| `40417542` / `40417543` | `4410` | Policy Administration Fees / surrender charges |
| `40517540` | — | Fund growth credited (the separate account's, signed) |
| `00518500` / `30518500` | `6010` – `6080` | General and Administrative Expenses |
| `00519000` | `5310` | Reinsurance Premiums Ceded |
| `BB = 61` memo accounts | — | Never presented as economics |

### The seven subtopics

1. **Insurance Activities** (944-10) — core insurance operations
2. **Acquisition Costs** (944-30) — DAC and related expenses
3. **Claim Liabilities** (944-40) — claims reserves and adjustments
4. **Policyholder Dividends** (944-50) — participating policy dividends
5. **Premium Deficiency** (944-60) — inadequate premium reserves
6. **Separate Accounts** (944-80) — variable products and separate account assets
7. **Reinsurance** (944-605) — ceded and assumed reinsurance

The original design paired these base codes with dimensions (company, currency,
line of business, accounting basis, reinsurance type) instead of encoding them
in the number. The code chart took a different path: family and element are in
the code, basis is in `[[presentation]]`, and finer detail is `sub_account`.

### Assets (1000-1999)

**1000-1099 Cash and Cash Equivalents**
- 1010 Cash in Bank - Operating
- 1020 Cash in Bank - Claims
- 1030 Short-Term Investments (Money Market)
- 1040 Cash - Separate Accounts (ASC 944-80)
- 1090 Suspense

**1100-1199 Investments (ASC 944-10)**
- 1110 Fixed Maturity Securities (Bonds)
- 1120 Equity Securities (Stocks)
- 1130 Real Estate
- 1140 Mortgage Loans
- 1150 Policy Loans
- 1160 Other Invested Assets
- 1170 Investment Income Accrued

**1200-1299 Reinsurance Assets (ASC 944-605)**
- 1210 Reinsurance Recoverables - Paid Losses
- 1220 Reinsurance Recoverables - Unpaid Losses
- 1230 Reinsurance Recoverables - Unearned Premiums
- 1240 Funds Held by Ceded Reinsurers
- 1250 Reinsurance Commissions Receivable

**1300-1399 Premium and Policy Assets**
- 1310 Premiums Receivable (from Cedents/Policyholders)
- 1320 Agents' Balances
- 1330 Premium Notes
- 1340 Accrued Premium Income

**1400-1499 Deferred Acquisition Costs (ASC 944-30)**
- 1410 DAC - Life Insurance
- 1420 DAC - Annuities
- 1430 DAC - Property & Casualty
- 1440 DAC - Health Insurance
- 1450 Amortization of DAC (Contra-Asset)

**1500-1599 Fixed Assets**
- 1510 Land & Buildings
- 1520 Furniture & Equipment
- 1530 Computer Hardware & Software
- 1540 Leasehold Improvements
- 1590 Accumulated Depreciation (Contra-Asset)

**1600-1699 Separate Account Assets (ASC 944-80)**
- 1610 Separate Account Assets - Equity Funds
- 1620 Separate Account Assets - Bond Funds
- 1630 Separate Account Assets - Money Market Funds
- 1640 Separate Account Assets - Real Estate Funds

**1700-1799 Other Assets**
- 1710 Prepaid Expenses
- 1720 Deferred Tax Assets
- 1730 Goodwill
- 1740 Other Intangible Assets

### Liabilities (2000-2999)

**2000-2099 Policy Reserves (ASC 944-10)**
- 2010 Life Insurance Reserves
- 2020 Annuity Reserves
- 2030 Health Insurance Reserves
- 2040 Accident & Health Reserves
- 2050 Unearned Premium Reserves
- 2060 Policyholder Account Values

**2100-2199 Claims Liabilities (ASC 944-40)**
- 2110 Reserve for Reported Losses (Case Reserves)
- 2120 Reserve for IBNR Losses
- 2130 Reserve for Loss Adjustment Expenses
- 2140 Claims Payable
- 2150 Claim Adjustment Expenses Payable

**2200-2299 Premium Deficiency Reserves (ASC 944-60)**
- 2210 Premium Deficiency Reserve - Life
- 2220 Premium Deficiency Reserve - Annuities
- 2230 Premium Deficiency Reserve - P&C
- 2240 Premium Deficiency Reserve - Health

**2300-2399 Policyholder Dividends (ASC 944-50)**
- 2310 Dividends Declared and Unpaid
- 2320 Dividend Accumulations
- 2330 Experience Rating Refunds Payable

**2400-2499 Reinsurance Liabilities (ASC 944-605)**
- 2410 Ceding Commissions Payable
- 2420 Funds Held under Reinsurance Treaties
- 2430 Reinsurance Premiums Payable
- 2440 Experience Refunds Payable

**2500-2599 Separate Account Liabilities (ASC 944-80)**
- 2510 Separate Account Liabilities - Equity Funds
- 2520 Separate Account Liabilities - Bond Funds
- 2530 Separate Account Liabilities - Money Market Funds
- 2540 Separate Account Liabilities - Real Estate Funds

**2600-2699 Other Insurance Liabilities**
- 2610 Commission Payable
- 2620 Premium Taxes Payable
- 2630 Policy Loan Interest Payable
- 2640 Supplemental Contracts

**2700-2799 General Liabilities**
- 2710 Accounts Payable
- 2720 Accrued Salaries and Benefits
- 2730 Accrued Taxes
- 2740 Accrued Interest Expense
- 2750 Deferred Tax Liabilities

**2800-2899 Debt**
- 2810 Long-Term Debt
- 2820 Short-Term Notes Payable
- 2830 Capital Leases

### Equity (3000-3999)

**3000-3099 Capital Stock**
- 3010 Common Stock
- 3020 Preferred Stock
- 3030 Treasury Stock (Contra-Equity)

**3100-3199 Additional Paid-in Capital**
- 3110 Additional Paid-in Capital - Common
- 3120 Additional Paid-in Capital - Preferred

**3200-3299 Retained Earnings**
- 3210 Retained Earnings
- 3220 Unassigned Surplus

**3300-3399 Accumulated Other Comprehensive Income**
- 3310 Unrealized Gains/Losses on Investments
- 3320 Foreign Currency Translation Adjustments
- 3330 Pension Liability Adjustments

### Revenue (4000-4999)

**4000-4099 Premium Revenue (ASC 944-10)**
- 4010 Gross Premiums Written - Direct
- 4020 Gross Premiums Written - Assumed
- 4030 Premiums Ceded (Contra-Revenue)
- 4040 Change in Unearned Premium Reserve (Contra-Revenue)
- 4050 Net Premiums Earned

**4100-4199 Investment Income**
- 4110 Interest Income - Bonds
- 4120 Dividend Income - Stocks
- 4130 Real Estate Income
- 4140 Policy Loan Interest
- 4150 Investment Fees (Contra-Revenue)

**4200-4299 Realized Investment Gains/Losses**
- 4210 Realized Gains - Bonds
- 4220 Realized Gains - Stocks
- 4230 Realized Losses - Bonds (Contra-Revenue)
- 4240 Realized Losses - Stocks (Contra-Revenue)

**4300-4399 Reinsurance Revenue (ASC 944-605)**
- 4310 Ceding Commission Income
- 4320 Experience Rating Refunds Received
- 4330 Reinsurance Recoveries

**4400-4499 Fee Income**
- 4410 Policy Administration Fees
- 4420 Asset Management Fees
- 4430 Separate Account Management Fees (ASC 944-80)
- 4440 Surrender Charge Income

**4500-4599 Other Revenue**
- 4510 Miscellaneous Income

### Expenses (5000-7999)

**5000-5099 Claims and Benefits (ASC 944-40)**
- 5010 Death Benefits Paid
- 5020 Maturity Benefits Paid
- 5030 Annuity Benefits Paid
- 5040 Surrender Benefits Paid
- 5050 Health Benefits Paid
- 5060 Disability Benefits Paid
- 5070 Change in Policy Reserves

**5100-5199 Loss Adjustment Expenses (ASC 944-40)**
- 5110 Claims Investigation Expenses
- 5120 Legal and Adjudication Expenses
- 5130 Medical Examinations
- 5140 Claim Settlement Expenses

**5200-5299 Acquisition Expenses (ASC 944-30)**
- 5210 Commission Expense - First Year
- 5220 Commission Expense - Renewal
- 5230 DAC Amortization
- 5240 Underwriting Expenses
- 5250 Policy Issue Expenses

**5300-5399 Reinsurance Expenses (ASC 944-605)**
- 5310 Reinsurance Premiums Ceded
- 5320 Ceding Commission Expense
- 5330 Reinsurance Administration Expenses

**5400-5499 Policyholder Dividends (ASC 944-50)**
- 5410 Dividends Declared
- 5420 Experience Rating Refunds
- 5430 Dividend Interest

**5500-5599 Investment Expenses**
- 5510 Investment Management Fees
- 5520 Custodial Fees
- 5530 Investment Advisory Fees
- 5540 Real Estate Expenses

**6000-6099 General and Administrative Expenses**
- 6010 Salaries and Employee Benefits
- 6020 Rent and Occupancy
- 6030 Technology and IT Support
- 6040 Professional Fees (Legal, Audit, Actuarial)
- 6050 Travel and Entertainment
- 6060 Marketing and Business Development
- 6070 Depreciation and Amortization
- 6080 Office Supplies and Equipment

**6100-6199 Regulatory and Compliance**
- 6110 Premium Taxes
- 6120 Examination Fees
- 6130 Filing Fees
- 6140 Guarantee Fund Assessments

**6200-6299 Other Expenses**
- 6210 Interest Expense
- 6220 Income Tax Expense
- 6230 Provision for Bad Debts
- 6240 Loss on Disposal of Assets
