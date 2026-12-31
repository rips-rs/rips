//! Core types for ALM orchestration.
//!
//! These types represent the state that flows through the monthly ALM loop:
//! block-level portfolios, policy entries, economic scenarios, cash flows,
//! and per-month results.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

use actuarial_math::product::ProjectionItem;
use actuarial_math::scenario::DerivedKey;
use chrono::NaiveDate;
use flexible_engine::{PolicyOverrides, PolicyState, VulReturnAssumption};
use serde::{Deserialize, Serialize};

use crate::alm::bond_portfolio::BondHolding;
use crate::alm::mbs::MbsHolding;
use crate::alm::swap::IrsHolding;
use crate::alm::yield_curve::YieldCurve;
use crate::diagnostics::{Diagnostic, DiagnosticSummary};

/// Per-block state that persists across months.
#[derive(Clone)]
pub struct BlockState {
    /// Block identifier.
    pub block_id: String,
    /// Asset portfolio backing this block.
    pub asset_portfolio: AssetPortfolio,
    /// Policies in this block with their state and product linkage.
    pub policies: Vec<PolicyStateEntry>,
    /// Credited rate applied in the current month (annualized), PER PRODUCT.
    ///
    /// The assets are shared, so the EARNED rate is a fact about the block.
    /// Crediting is not: it is a product promise, with its own guarantees and
    /// its own spread, so two products backed by one portfolio may credit
    /// differently and must be allowed to (issue #101 phase 2). Keyed by
    /// `PolicyStateEntry::product_id`.
    ///
    /// A `BTreeMap` rather than a `HashMap` because it is iterated to form the
    /// block summary, and iteration order must not come from a hash seed —
    /// see `build_affinity_groups` for what that cost once already.
    pub credited_rates: BTreeMap<String, f64>,
    /// History of actual earned rates from prior months (for rolling-avg strategies).
    pub earned_rate_history: Vec<f64>,
    /// History of credited rates from prior months, PER PRODUCT.
    ///
    /// Per product because a strategy reads its OWN prior rate — a
    /// hold-between-resets strategy is defined by it. One shared history would
    /// feed each product the last rate any product happened to be credited.
    ///
    /// `earned_rate_history` stays block-level, and the asymmetry is the whole
    /// design: shared assets earn together, products credit separately.
    pub credited_rate_histories: BTreeMap<String, Vec<f64>>,
    /// The block's credited rate each prior month, as one weighted series.
    ///
    /// Not redundant with `credited_rate_histories`, because the two answer
    /// different questions. The per-product histories are an INPUT: each
    /// product's strategy reads its own prior rate. This is an OUTPUT — what
    /// the block as a whole credited — and it is what block-keyed consumers
    /// read, new-money crediting among them.
    pub credited_rate_history: Vec<f64>,
    /// Accumulated monthly results.
    pub month_results: Vec<MonthlyBlockResult>,
    /// Each par WL product's dividend scale book (`spec/par-wl` D-10): the
    /// scale the next anniversaries take up, the deposit rate, and the
    /// calendar year's sums to date. Empty for a block with no par WL.
    /// Per block and scenario, so it resets with the block.
    pub dividend_scales: BTreeMap<String, DividendScaleBook>,
}

/// One par WL product's dividend scale book (`spec/par-wl` D-10).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DividendScaleBook {
    /// The scale most recently set, which an anniversary takes up.
    pub latest: actuarial_math::policy_month::dividend::DividendScale,
    /// The year's earned rate less the accumulation spread, annual.
    pub deposit_rate_annual: f64,
    /// The calendar year's sums to date.
    pub ytd: YearToDate,
    /// The dividend bundle's spreads (`[dividend]`, Q-4).
    pub interest_spread: f64,
    pub accumulation_spread: f64,
}

impl DividendScaleBook {
    /// The book at the valuation date, from the run's opening entry and the
    /// dividend bundle's spreads (REQ-108).
    pub fn open(
        opening: &DividendScaleOpening,
        interest_spread: f64,
        accumulation_spread: f64,
    ) -> Self {
        Self {
            latest: actuarial_math::policy_month::dividend::DividendScale {
                interest_rate: opening.interest_rate,
                expense_per_unit: opening.expense_per_unit,
            },
            deposit_rate_annual: opening.deposit_rate,
            ytd: YearToDate {
                income: opening.ytd_income,
                base: opening.ytd_base,
                expected_expense: opening.ytd_expected_expense,
                actual_expense: opening.ytd_actual_expense,
            },
            interest_spread,
            accumulation_spread,
        }
    }
}

/// A par WL product's dividend scale at the valuation date, as the inforce
/// extract states it (`spec/par-wl` REQ-108, D-10): the scale most recently
/// set and the deposit rate, and the calendar year's sums to date so the
/// first year end measures the whole year (Q-3, DQ-2). Every key required.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DividendScaleOpening {
    /// The dividend interest rate most recently set, annual.
    pub interest_rate: f64,
    /// The expense component most recently set, per unit of base face.
    pub expense_per_unit: f64,
    /// The deposits' rate before the product's minimum, annual.
    pub deposit_rate: f64,
    /// The calendar year to date: Σ earned rate × earning base / 12.
    pub ytd_income: f64,
    /// The calendar year to date: Σ earning base / 12.
    pub ytd_base: f64,
    /// The calendar year to date: expected expense, in dollars.
    pub ytd_expected_expense: f64,
    /// The calendar year to date: actual expense, in dollars.
    pub ytd_actual_expense: f64,
}

/// A calendar year's sums to date, for the scale set at its end
/// (`spec/par-wl` D-10, DQ-2).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct YearToDate {
    /// Σ earned rate × earning base / 12.
    pub income: f64,
    /// Σ earning base / 12.
    pub base: f64,
    /// The expected expense, on the dividend bundle.
    pub expected_expense: f64,
    /// The actual expense, on the projection's assumptions.
    pub actual_expense: f64,
}

impl BlockState {
    /// Phase 2's reduction for par WL (`spec/par-wl` D-10, REQ-509): add each
    /// par WL period's expected and actual expense to its product's
    /// year-to-date. Run sequentially over the month's periods, so the sums
    /// are in one fixed order whatever the policy-level parallelism.
    pub fn add_dividend_expenses<'p>(
        &mut self,
        periods: impl IntoIterator<Item = (&'p str, &'p flexible_engine::MonthlyPeriod)>,
    ) {
        if self.dividend_scales.is_empty() {
            return;
        }
        for (product, period) in periods {
            let (Some(book), Some(detail)) = (
                self.dividend_scales.get_mut(product),
                period.par_wl.as_deref(),
            ) else {
                continue;
            };
            book.ytd.expected_expense += detail.expected_expense;
            book.ytd.actual_expense += period.acquisition_expense + period.maintenance_expense;
        }
    }

    /// Phase 6 for par WL (`spec/par-wl` D-10, DQ-2): add the month's earned
    /// rate, weighted by its earning base (`base`; 1 for an asset model with
    /// none), and at a calendar year end set each product's scale:
    /// - the year's earned rate is the weighted average of its months;
    /// - the dividend interest rate and the deposit rate are it less the
    ///   dividend bundle's spreads;
    /// - the expense component is the year's expected expense less its
    ///   actual, over the base face in force at the year end (Q-10, Q-11);
    /// - the year-to-date resets.
    pub fn close_dividend_month(&mut self, earned_rate_annual: f64, base: f64, year_end: bool) {
        if self.dividend_scales.is_empty() {
            return;
        }
        let weight = if base > 0.0 { base } else { 1.0 };
        let mut face_in_force: BTreeMap<&str, f64> = BTreeMap::new();
        if year_end {
            for e in &self.policies {
                if self.dividend_scales.contains_key(&e.product_id) && e.state.is_inforce() {
                    *face_in_force.entry(e.product_id.as_str()).or_insert(0.0) +=
                        e.overrides.face_amount * e.state.inforce;
                }
            }
        }
        for (product, book) in &mut self.dividend_scales {
            book.ytd.income += earned_rate_annual * weight / 12.0;
            book.ytd.base += weight / 12.0;
            if !year_end {
                continue;
            }
            let earned_year = if book.ytd.base > 0.0 {
                book.ytd.income / book.ytd.base
            } else {
                earned_rate_annual
            };
            let face = face_in_force.get(product.as_str()).copied().unwrap_or(0.0);
            book.latest = actuarial_math::policy_month::dividend::DividendScale {
                interest_rate: earned_year - book.interest_spread,
                expense_per_unit: if face > 0.0 {
                    (book.ytd.expected_expense - book.ytd.actual_expense) / face
                } else {
                    0.0
                },
            };
            book.deposit_rate_annual = earned_year - book.accumulation_spread;
            book.ytd = YearToDate::default();
        }
    }

    /// What each par WL product's policies are stepped with this month: the
    /// scale most recently set and the deposit rate (`spec/par-wl` D-10).
    pub fn par_wl_inputs(
        &self,
    ) -> BTreeMap<String, actuarial_math::policy_month::par_wl::ParWlInputs> {
        self.dividend_scales
            .iter()
            .map(|(product, book)| {
                (
                    product.clone(),
                    actuarial_math::policy_month::par_wl::ParWlInputs {
                        latest_scale: book.latest,
                        deposit_rate_annual: book.deposit_rate_annual,
                    },
                )
            })
            .collect()
    }

    /// The distinct products in this block, in a deterministic order.
    ///
    /// One entry while a block is one product; several once `[[blocks]]`
    /// configuration can name more (issue #101 phase 3). Lapsed policies are
    /// included deliberately: a product whose last policy lapsed this month
    /// still needs its credited-rate history extended, or a later reset reads
    /// a gap as "no prior rate".
    pub fn products_present(&self) -> Vec<String> {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for entry in &self.policies {
            seen.insert(entry.product_id.as_str());
        }
        seen.into_iter().map(str::to_string).collect()
    }

    /// The block's credited rate as one number: the per-product rates weighted
    /// by in-force account value.
    ///
    /// Weighted rather than averaged, because an unweighted mean of a 10-policy
    /// product and a 10,000-policy product is not a rate anything was credited
    /// at. Falls back to the plain mean when no account value is in force —
    /// a block of fully-lapsed policies still reports the rate it promised.
    pub fn weighted_credited_rate(&self) -> f64 {
        if self.credited_rates.is_empty() {
            return 0.0;
        }
        // One product: return its rate, do not compute it. A weighted average
        // of a single value IS that value in arithmetic, but `(r * w) / w` is
        // not exactly `r` in floating point — and while every block holds one
        // product, that rounding would be the only thing separating this change
        // from byte-identical.
        if self.credited_rates.len() == 1 {
            return *self
                .credited_rates
                .values()
                .next()
                .expect("len() == 1 means there is a value");
        }
        let mut weighted = 0.0;
        let mut total = 0.0;
        for entry in &self.policies {
            if !entry.state.is_inforce() {
                continue;
            }
            if let Some(rate) = self.credited_rates.get(&entry.product_id) {
                let av = entry.credited_fund() * entry.state.inforce;
                weighted += rate * av;
                total += av;
            }
        }
        if total > 0.0 {
            weighted / total
        } else {
            self.credited_rates.values().sum::<f64>() / self.credited_rates.len() as f64
        }
    }

    /// Extend every product's credited-rate history by the rate it was just
    /// credited. The block-level `earned_rate_history` is pushed separately —
    /// one series, because there is one portfolio.
    pub fn push_credited_rates(&mut self) {
        for (product_id, rate) in &self.credited_rates {
            self.credited_rate_histories
                .entry(product_id.clone())
                .or_default()
                .push(*rate);
        }
        let summary = self.weighted_credited_rate();
        self.credited_rate_history.push(summary);
    }
}

/// Wrapper connecting a policy to its product template and per-policy overrides.
#[derive(Clone)]
pub struct PolicyStateEntry {
    /// Unique policy identifier.
    pub policy_id: String,
    /// Mutable projection state (account value, inforce, etc.).
    pub state: PolicyState,
    /// Key into the product registry (maps to an `Arc<UniversalLifeProduct>`).
    ///
    /// This is the AFFINITY key — product, age, gender, risk class — because a
    /// built product is specific to a demographic cell. Do not use it to ask
    /// "which product is this?"; use `product_id`.
    pub product_key: String,
    /// The product this policy belongs to.
    ///
    /// Distinct from `product_key` in exactly the way `block_id` is distinct
    /// from it (issue #101): the affinity key carries demographic dimensions
    /// that a PRODUCT question has no business seeing. Crediting is a product
    /// promise — its guarantees and spread belong to the contract, not to the
    /// age of the person holding it — so the credited-rate strategy resolves
    /// on this.
    pub product_id: String,
    /// Per-policy overrides (face amount, annual premium).
    pub overrides: PolicyOverrides,
    /// Policy issue date (used for valuation date adjustment of reserves).
    pub issue_date: NaiveDate,
    /// VUL separate-account returns (allocation + net returns), built per-policy
    /// at ALM setup from the policy's `SeparateAccount` inforce buckets and the
    /// product's investment-option menu. `None` for non-VUL policies. Applied to
    /// the per-policy assumptions clone in `step_one_policy` (allocation is
    /// policy-specific, so it cannot live on the per-product assumptions).
    pub vul_returns: Option<VulReturnAssumption>,
    /// A policy-month family's own state (`spec/iswl` D-6, REQ-301). `None`
    /// for term, whole life and UL, whose state is all on `state`.
    pub contract: ContractState,
}

impl PolicyStateEntry {
    /// The credited fund per policy: UL's account value, or ISWL's side fund,
    /// floored at zero as `PolicyState::fund()` is. What the block weighs
    /// credited rates by and reports as account value.
    pub fn credited_fund(&self) -> f64 {
        match &self.contract {
            // The VA's account value is written back to `state` each month
            // (`spec/va-driver` D-8), so it reads as UL's does.
            ContractState::None | ContractState::DeferredAnnuity { .. } => self.state.fund(),
            ContractState::Iswl { fund, .. } => fund.value.max(0.0),
            // The dividend deposits: a deposit liability the block carries
            // as account value, as ISWL's fund (`spec/par-wl` D-11).
            ContractState::ParWl { state, .. } => {
                state.accumulate.value + state.premium_reduction.value
            }
            // Plain whole life credits no fund; its loan is an asset, not a
            // fund (`spec/policy-loans` D-7).
            ContractState::WholeLife { .. } => 0.0,
        }
    }

    /// The ISWL side fund in force, pool-level and signed: the fund per
    /// policy times inforce, a negative fund kept negative. Zero for any
    /// other contract.
    pub fn side_fund_in_force(&self) -> f64 {
        match &self.contract {
            ContractState::Iswl { fund, .. } => fund.value * self.state.inforce,
            ContractState::None
            | ContractState::ParWl { .. }
            | ContractState::WholeLife { .. }
            | ContractState::DeferredAnnuity { .. } => 0.0,
        }
    }

    /// The policy loan the contract carries, if its product offers loans
    /// (`spec/policy-loans` D-7). UL's loan is on `state.loan_state`.
    pub fn policy_loan(&self) -> Option<&PolicyLoan> {
        match &self.contract {
            ContractState::WholeLife { loan } => Some(loan),
            ContractState::Iswl { loan, .. } | ContractState::ParWl { loan, .. } => loan.as_ref(),
            ContractState::None | ContractState::DeferredAnnuity { .. } => None,
        }
    }
}

/// A whole-life policy loan (`spec/policy-loans` D-7): the contract's loan
/// terms, the product's or the policy's own (REQ-105), and the balance per
/// policy in force.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PolicyLoan {
    pub terms: actuarial_math::policy_month::loan::LoanTerms,
    pub loan: actuarial_math::policy_month::loan::Loan,
}

/// The state a policy-month family carries beyond `PolicyState`. Cloned with
/// the entry, so a scenario reset restores it (REQ-302).
#[derive(Debug, Clone, Default, PartialEq)]
pub enum ContractState {
    #[default]
    None,
    /// Excess-interest ISWL: the side fund, per policy in force.
    Iswl {
        fund: actuarial_math::policy_month::fund::Fund,
        /// The charges a negative fund deducted but could not recognize as
        /// income when assessed, summed since the projection began, scaled
        /// by in-force as the period's amounts are (REQ-106). Gross: a later
        /// premium may collect some of it into income (`charges_collected`).
        charge_excess_total: f64,
        /// The premium-offset election: a contract term from the inforce
        /// row, not changed by the march.
        offset_elected: bool,
        /// The policy loan; `None` when the product offers none.
        loan: Option<PolicyLoan>,
    },
    /// Participating whole life (`spec/par-wl` D-7): the PUA face, the two
    /// deposits, the OYT and the year's dividend, per policy in force.
    ParWl {
        state: actuarial_math::policy_month::par_wl::ParWlState,
        /// The dividend election: a contract term from the inforce row, held
        /// at its extract value (Q-14).
        election: actuarial_math::policy_month::par_wl::Election,
        /// The policy loan; `None` when the product offers none.
        loan: Option<PolicyLoan>,
    },
    /// Plain whole life whose product offers loans (`spec/policy-loans`
    /// D-7). A product without `loan_rate`, and every term product, stays on
    /// `None`.
    WholeLife { loan: PolicyLoan },
    /// A deferred annuity (`spec/va-driver` D-8, `spec/fixed-annuity` D-4):
    /// the account value, the guarantee bases and counters, and the
    /// crediting's own state, per policy in force.
    DeferredAnnuity {
        state: actuarial_math::policy_month::deferred_annuity::DeferredAnnuityState,
    },
}

/// Compact month-end portfolio summary scalars carried on
/// [`AssetPortfolio`] snapshots when per-month holding vectors (`bonds`,
/// `mbs`, `swaps`) are omitted to avoid O(M²) cloning across retained
/// `MonthlyBlockResult` records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct AssetPortfolioSummary {
    /// Monthly bond coupon income: `Σ b.par_value * b.coupon_rate / 12.0`.
    pub coupon_income_bonds_monthly: f64,
    /// Monthly MBS coupon income: `Σ m.current_balance * m.coupon_rate / 12.0`.
    pub coupon_income_mbs_monthly: f64,
    /// Monthly swap net income: `Σ s.monthly_net_income()`.
    pub swap_net_income_monthly: f64,
    /// Total bond par value: `Σ b.par_value`.
    pub bond_par: f64,
    /// Total MBS current balance: `Σ m.current_balance`.
    pub mbs_balance: f64,
}

/// Asset portfolio containing cash and bond holdings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetPortfolio {
    /// Cash balance.
    pub cash: f64,
    /// Book value of assets (cash + bond par + policy loans).
    pub book_value: f64,
    /// Market value of assets (cash + bond MV + policy loans).
    pub market_value: f64,
    /// Bond holdings in the portfolio.
    pub bonds: Vec<BondHolding>,
    /// Mortgage-backed securities holdings.
    #[serde(default)]
    pub mbs: Vec<MbsHolding>,
    /// Interest rate swap positions.
    /// Positive MTM = asset, negative MTM = liability.
    #[serde(default)]
    pub swaps: Vec<IrsHolding>,
    /// Aggregate policy loan balance across all policies in this block.
    /// Carried at book value (no mark-to-market for policy loans).
    #[serde(default)]
    pub policy_loans: f64,
    /// Public-credit-series baseline `S_0` (reinvest-scenario-yields R3):
    /// captured from `credit_spread` on the first `process_cash_flows`
    /// call. Spliced purchase spreads move against this. Per block ×
    /// scenario by construction (sweeps clone fresh portfolios).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread_baseline: Option<f64>,
    /// First-crossing AG 53 purchase events awaiting the orchestrator's
    /// month-end drain into diagnostics (reinvest-scenario-yields R3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phny_events: Vec<crate::alm::reinvestment::PhnyPurchaseEvent>,
    /// Forced-sale audit record (reinvest-liquidation R5): every configured
    /// market-value sale, incl. fractional slices. Retained for the run;
    /// the orchestrator records each month's events once (by month match).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sale_events: Vec<crate::alm::reinvestment::SaleEvent>,
    /// Liquidation shortfalls (R5, REQ-441): `(month, residual_shortfall,
    /// unsellable_balance_held)` when the sellable set + cash could not
    /// absorb the stress. Warning-drained by the orchestrator.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub liquidation_shortfalls: Vec<(u32, f64, f64)>,
    /// Block liability duration in years (reinvest-dynamic-strategy R6):
    /// written by the orchestrator at each best-estimate inner-loop firing;
    /// `None` before the first firing — the asset duration is the proxy and
    /// no duration tilt occurs (user decision, REQ-522).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liability_duration: Option<f64>,
    /// Published block liability KRD envelope (`spec/krd-reinvestment-optimizer`
    /// REQ-501): written by the orchestrator at inception and each KRD firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liability_key_rate: Option<Box<crate::alm::reinvestment::PublishedLiabilityKrd>>,
    /// Per-month KRD reinvestment optimization events awaiting orchestrator drain
    /// into diagnostics and end-of-run block summaries (`spec/krd-reinvestment-optimizer`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub krd_opt_events: Vec<crate::alm::reinvestment::KrdOptimizationEvent>,
    /// Last effective-allocation source label (R6 selection-change
    /// tracking); change-only events go to `dynamic_events`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocation_source: Option<String>,
    /// Allocation selection changes `(month, old, new)` awaiting the
    /// orchestrator's month-matched drain into Info diagnostics (R6).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dynamic_events: Vec<(u32, String, String)>,
    /// In-force block account value (`Σ credited_fund() * inforce`), updated
    /// by the ALM orchestrator before `AssetModel::process_cash_flows` so
    /// `CashTargetMethod::PctOfAccountValue` sizes cash targets against actual
    /// liability account value.
    #[serde(default)]
    pub liability_account_value: f64,
    /// Precomputed portfolio summary scalars populated on lightweight monthly
    /// snapshots when per-month holding vectors (`bonds`, `mbs`, `swaps`) are
    /// omitted. `None` on live portfolios and full-holdings snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Box<AssetPortfolioSummary>>,
    /// Active dynamic VA hedge book state (`spec/va-dynamic-hedging` REQ-302).
    /// `None` when unconfigured and omitted from per-month snapshots to keep
    /// retained `MonthlyBlockResult` memory O(M).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hedge_book: Option<Box<actuarial_math::hedging::HedgeBookState>>,
}

impl AssetPortfolio {
    /// Current open dynamic hedge swap MTM (`0.0` when hedging is inactive).
    #[inline]
    pub fn hedge_open_swap_mtm(&self) -> f64 {
        match self.hedge_book.as_deref() {
            Some(book) => book.open_swap_mtm(),
            None => 0.0,
        }
    }

    /// Compute the compact month-end summary scalars from the live holdings.
    pub fn compute_summary(&self) -> AssetPortfolioSummary {
        let mut coupon_income_bonds_monthly = 0.0;
        let mut bond_par = 0.0;
        for b in &self.bonds {
            coupon_income_bonds_monthly += b.par_value * b.coupon_rate / 12.0;
            bond_par += b.par_value;
        }
        let mut coupon_income_mbs_monthly = 0.0;
        let mut mbs_balance = 0.0;
        for m in &self.mbs {
            coupon_income_mbs_monthly += m.current_balance * m.coupon_rate / 12.0;
            mbs_balance += m.current_balance;
        }
        let swap_net_income_monthly: f64 = self.swaps.iter().map(|s| s.monthly_net_income()).sum();
        AssetPortfolioSummary {
            coupon_income_bonds_monthly,
            coupon_income_mbs_monthly,
            swap_net_income_monthly,
            bond_par,
            mbs_balance,
        }
    }

    /// Build a per-month snapshot for [`MonthlyBlockResult`], slicing only
    /// this month's appended events (`sale_events`, `dynamic_events`,
    /// `phny_events`, `liquidation_shortfalls`) so retained snapshots stay
    /// O(M) instead of O(M²).
    ///
    /// When `retain_holdings` is `false`, `bonds`, `mbs`, and `swaps` are left
    /// empty and [`Self::summary`] carries the exact coupon/par/balance
    /// scalars needed by `build_block_asset_row` and `earning_base`.
    pub fn snapshot_for_month(
        &self,
        retain_holdings: bool,
        sale_events_start: usize,
        dynamic_events_start: usize,
        phny_events_start: usize,
        shortfalls_start: usize,
    ) -> Self {
        let (bonds, mbs, swaps, summary) = if retain_holdings {
            (
                self.bonds.clone(),
                self.mbs.clone(),
                self.swaps.clone(),
                None,
            )
        } else {
            (
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Some(Box::new(self.compute_summary())),
            )
        };
        Self {
            cash: self.cash,
            book_value: self.book_value,
            market_value: self.market_value,
            bonds,
            mbs,
            swaps,
            policy_loans: self.policy_loans,
            spread_baseline: self.spread_baseline,
            phny_events: self.phny_events[phny_events_start..].to_vec(),
            sale_events: self.sale_events[sale_events_start..].to_vec(),
            liquidation_shortfalls: self.liquidation_shortfalls[shortfalls_start..].to_vec(),
            liability_duration: self.liability_duration,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: self.allocation_source.clone(),
            dynamic_events: self.dynamic_events[dynamic_events_start..].to_vec(),
            liability_account_value: self.liability_account_value,
            summary,
            hedge_book: None,
        }
    }

    /// The earned rate's denominator: bond par plus MBS balance, as
    /// `emit_block_trace` and the block-asset row compute it. Par WL weights
    /// each month's earned rate by it (`spec/par-wl` DQ-2).
    pub fn earning_base(&self) -> f64 {
        if let Some(s) = self.summary.as_deref()
            && self.bonds.is_empty()
            && self.mbs.is_empty()
        {
            return s.bond_par + s.mbs_balance;
        }
        let bond_par: f64 = self.bonds.iter().map(|b| b.par_value).sum();
        let mbs_balance: f64 = self.mbs.iter().map(|m| m.current_balance).sum();
        bond_par + mbs_balance
    }

    /// Create a new cash-only portfolio with the given initial cash balance.
    pub fn new(initial_cash: f64) -> Self {
        Self {
            cash: initial_cash,
            book_value: initial_cash,
            market_value: initial_cash,
            bonds: Vec::new(),
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        }
    }

    /// Create a portfolio with initial cash and bonds.
    pub fn with_bonds(cash: f64, bonds: Vec<BondHolding>) -> Self {
        let bond_par: f64 = bonds.iter().map(|b| b.par_value).sum();
        Self {
            cash,
            book_value: cash + bond_par,
            market_value: cash + bond_par, // initial MV = BV until first valuation
            bonds,
            mbs: Vec::new(),
            swaps: Vec::new(),
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        }
    }

    /// Apply the VM-20 §9.G credit-default margin to every MBS holding
    /// in the portfolio. Returns a new `AssetPortfolio` whose MBS
    /// `default_model` fields have been uplifted by `factor` (frequency
    /// only — see [`crate::alm::mbs::MbsHolding::with_vm20_credit_default_margin`]
    /// for the per-holding semantics).
    ///
    /// Holdings without a `default_model` (agency pass-throughs that
    /// don't model defaults) pass through unchanged. Bonds, cash,
    /// swaps, and policy loans are not affected — VM-20 §9.G targets
    /// the asset-side default-frequency assumption, which only the
    /// MBS holdings carry today.
    ///
    /// Use this at ALM portfolio construction time for VM-20 reserve
    /// runs: resolve the basis's `vm20_margins.credit_default.factor`,
    /// uplift the portfolio once, and feed the result into the ALM
    /// orchestrator for the inner-loop reserve projection.
    pub fn with_vm20_credit_default_margin(&self, factor: f64) -> Self {
        Self {
            cash: self.cash,
            book_value: self.book_value,
            market_value: self.market_value,
            bonds: self.bonds.clone(),
            mbs: self
                .mbs
                .iter()
                .map(|h| h.with_vm20_credit_default_margin(factor))
                .collect(),
            swaps: self.swaps.clone(),
            policy_loans: self.policy_loans,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        }
    }
}

/// Economic scenario data spanning the full projection horizon.
pub struct EconomicScenario {
    /// Monthly economic data points, indexed by month (0-based).
    pub months: Vec<MonthlyEconomicData>,
}

impl EconomicScenario {
    /// Get economic data for a given month, clamping to the last available month.
    pub fn get(&self, month: u32) -> &MonthlyEconomicData {
        let idx = (month as usize).min(self.months.len().saturating_sub(1));
        &self.months[idx]
    }

    /// Number of months covered by this scenario.
    pub fn len(&self) -> usize {
        self.months.len()
    }

    /// Returns true if the scenario has no monthly data.
    pub fn is_empty(&self) -> bool {
        self.months.is_empty()
    }
}

/// Economic data for a single month.
#[derive(Debug, Clone, Default)]
pub struct MonthlyEconomicData {
    /// Month index (0-based).
    pub month: u32,
    /// Annualized risk-free rate (used by `SimpleAssetModel`).
    pub risk_free_rate: f64,
    /// Credit spread over risk-free rate (used by `SimpleAssetModel`).
    pub credit_spread: f64,
    /// Full yield curve for bond pricing (used by `BondPortfolioAssetModel`).
    pub yield_curve: Option<YieldCurve>,
    /// CIR factor values at this month (for stochastic inner-loop re-calibration).
    /// `None` when the economic scenario was not generated by the CIR model.
    pub factor_values: Option<[f64; 3]>,
    /// Scenario-derived assumption values stamped at scenario-build time
    /// (derived-assumptions). Carried through from `GeneratedMonth.derived` by the
    /// production conversion; empty for synthetic / non-GOES scenarios.
    pub derived: Vec<(DerivedKey, f64)>,
    /// Simple monthly equity benchmark return (`AssetClass::Equity`, falling back
    /// to `GeneratedMonth::equity_return`) for outer-loop dynamic hedging
    /// (`spec/va-dynamic-hedging` REQ-301). `None` on interest-only scenarios.
    pub equity_return: Option<f64>,
}

impl MonthlyEconomicData {
    /// The resolved value for a scenario-derived assumption key, if one was
    /// stamped on this month (derived-assumptions). `None` when the scenario
    /// carries no blend for `key` — e.g. a non-GOES scenario.
    pub fn derived_value(&self, key: DerivedKey) -> Option<f64> {
        self.derived
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| *v)
    }
}

/// Aggregated cash flows from liability projection for one block-month.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BlockCashFlows {
    /// Total premiums collected from policyholders.
    pub premiums_received: f64,
    /// Total death claims paid out.
    pub death_claims_paid: f64,
    /// Total surrender benefits paid out.
    pub surrender_benefits_paid: f64,
    /// Total maturity benefits paid out — the account value (net of any
    /// loan) endowed to contracts reaching `maturity_age` this month. Zero
    /// on every month before a contract matures; `#[serde(default)]` so
    /// results serialized before the field existed still load.
    #[serde(default)]
    pub maturity_benefits_paid: f64,
    /// Company expenses paid — block overhead from
    /// [`BlockAdjustments::expense_adjustments`], the costs that cannot be
    /// attributed to individual policies.
    ///
    /// **This no longer includes UL policy charges.** Until 2026-09-12 it was
    /// the sum of per-policy `expense_charges` plus overhead, which put a
    /// charge *deducted from the policyholder's account value* into the
    /// company's general-and-administrative expense line. A deduction is not a
    /// company expense on either basis — statutory sees neither revenue nor
    /// benefit (SSAP 51R), GAAP sees revenue (ASC 944-605-25-5). The charges
    /// now travel in `policy_charges_deducted`. See
    /// `docs/migrations/policy-charges-out-of-expenses.md`.
    pub expenses_paid: f64,
    /// UL charges deducted from policyholder account value this month — COI,
    /// expense charges and loads, summed from the per-policy
    /// `MonthlyPeriod::expense_charges`.
    ///
    /// Carried separately rather than netted away because the two bases
    /// classify it in opposite directions and neither calls it an expense.
    /// Nothing maps it to a statutory account, so it does not post to the
    /// ALM ledger; it is persisted and reported so a GAAP presentation can be
    /// built from it later without re-running history.
    #[serde(default)]
    pub policy_charges_deducted: f64,
    /// Projected **company** acquisition expense for the block-month — the
    /// rows an expense assumption flags `deferrable`.
    ///
    /// Zero unless the product's resolved assumptions carry an expense
    /// component. Kept apart from `maintenance_expense` because GAAP can only
    /// ask the DAC question of this half, and a total cannot be decomposed
    /// after the fact.
    #[serde(default)]
    pub acquisition_expense: f64,
    /// Projected company maintenance expense for the block-month — a period
    /// cost on both bases.
    #[serde(default)]
    pub maintenance_expense: f64,
    /// Net cash flow: premiums − claims − surrenders − maturities − expenses
    /// − policy charges.
    ///
    /// The policy-charge term is **deliberately retained** here even though the
    /// charges are no longer a company expense. Removing it would drain nothing
    /// from the portfolio in their place, and the company's own attributable
    /// expenses are not projected at all yet — so the model would silently
    /// assume expenses of zero. The charges stand in for them until real
    /// expense projection lands. See
    /// `docs/architecture/value_capture.md#worked-example-expenses`.
    pub net_cash_flow: f64,
    /// Every money-bearing quantity the policy march produced this
    /// block-month, summed across policies and keyed by item.
    ///
    /// The named fields above are **derived from this map**, not summed
    /// alongside it — see `aggregate_cash_flows`. They are seven of nineteen;
    /// the other twelve used to stop here, so `coi_charge`, the largest single
    /// revenue item on a UL contract, could not reach the ledger even if
    /// somebody mapped it. `BlockCashFlows` cannot grow a field per item
    /// without being the same hardcoded list one layer down, so the item
    /// travels as data (`spec/transaction-account-mapping` D-4).
    ///
    /// Zero amounts are pruned: an item that did not occur carries no
    /// information, and the generator skips it anyway.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub items: BTreeMap<ProjectionItem, f64>,
}

/// Which product a block's cash flows belong to.
///
/// A block pools ASSETS across products (issue #101). Its liabilities do not
/// merge: a premium is still a premium of one product, and the 8-digit chart
/// puts the product family in the leading segment, so posting needs to know
/// which. Without this the flows arrive at the generator already summed and the
/// product segment has nothing to resolve against — the same shape of defect as
/// items not surviving aggregation, one level up.
pub type CashFlowsByProduct = BTreeMap<String, BlockCashFlows>;

impl BlockCashFlows {
    /// Set one item's amount, keeping its named field in step.
    ///
    /// `aggregate_cash_flows` derives the named fields from the map, so the two
    /// agree by construction on the production path. A hand-built value has no
    /// such guarantee: assigning `maturity_benefits_paid` alone leaves the map
    /// empty, and the transaction generator reads the MAP. Use this rather than
    /// writing either side directly.
    pub fn set_item(&mut self, item: ProjectionItem, amount: f64) {
        self.items.insert(item, amount);
        match item {
            // Premium is partitioned by duration; setting either half rewrites
            // the named field from BOTH, so a fixture that sets one does not
            // silently erase the other.
            ProjectionItem::FirstYearPremium | ProjectionItem::RenewalPremium => {
                self.premiums_received = self
                    .items
                    .get(&ProjectionItem::FirstYearPremium)
                    .copied()
                    .unwrap_or(0.0)
                    + self
                        .items
                        .get(&ProjectionItem::RenewalPremium)
                        .copied()
                        .unwrap_or(0.0);
            }
            ProjectionItem::DeathClaims => self.death_claims_paid = amount,
            ProjectionItem::SurrenderBenefits => self.surrender_benefits_paid = amount,
            ProjectionItem::MaturityBenefit => self.maturity_benefits_paid = amount,
            ProjectionItem::ExpenseCharges => self.policy_charges_deducted = amount,
            ProjectionItem::AcquisitionExpense => self.acquisition_expense = amount,
            ProjectionItem::MaintenanceExpense => self.maintenance_expense = amount,
            // The other twelve have no named field — the map is their only home.
            _ => {}
        }
    }
}

/// How a block's reserve for a basis moved this month
/// (`spec/reserve-carry-path` FR-4, FR-5), summed over its policies:
/// `release + accrual + true_up` is the change in `total_reserves[basis]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReserveMovement {
    /// Last month's per-unit reserve × the change in actual in force.
    pub release: f64,
    /// The change in per-unit reserve (path or firing) × this month's in force.
    pub accrual: f64,
    /// Fired value less the path's value for this month, × in force. Zero on
    /// a month with no firing.
    pub true_up: f64,
    /// Policies whose reserve was struck by a firing this month.
    pub fired: usize,
    /// Policies carried from a firing's path.
    pub carried: usize,
    /// Policies carried flat: the firing produced no path for this basis
    /// (FR-7), so the fired per-unit value is held until the next firing.
    pub carried_flat: usize,
    /// Liability model tier that produced this basis's reserves
    /// (`spec/gpu-kernel-parity` A5).
    #[serde(default)]
    pub model_tier: actuarial_math::gpvad::ReserveModelTier,
}

impl ReserveMovement {
    /// Total change in the block's reserve for this basis.
    pub fn total(&self) -> f64 {
        self.release + self.accrual + self.true_up
    }

    /// The block-level provenance label (FR-4): `fired` if any policy fired
    /// this month, else `carried` if any was carried from a path, else
    /// `carried_flat`; empty when no policy contributed.
    pub fn source(&self) -> &'static str {
        if self.fired > 0 {
            "fired"
        } else if self.carried > 0 {
            "carried"
        } else if self.carried_flat > 0 {
            "carried_flat"
        } else {
            ""
        }
    }
}

/// Where one policy's reserve for one month came from
/// (`spec/reserve-carry-path` FR-4, per policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReserveSource {
    /// Struck by an inner-loop firing this month.
    Fired,
    /// The last firing's per-unit path at this month × actual in force.
    Carried,
    /// The path had no value for this month; the last one is held flat.
    CarriedFlat,
    /// The policy left the block this month and released what it carried
    /// (FR-8); the reserve is 0.
    Released,
}

impl ReserveSource {
    /// The label the tracestore rows use.
    pub fn label(self) -> &'static str {
        match self {
            Self::Fired => "fired",
            Self::Carried => "carried",
            Self::CarriedFlat => "carried_flat",
            Self::Released => "released",
        }
    }
}

/// One policy's reserve on one basis for one month with its provenance and
/// movement split — the per-policy detail behind [`ReserveMovement`].
/// Recorded for audit policies only and written to
/// `policy_reserve_breakdown` as component rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyReserveProvenance {
    /// The policy's reserve, actual in force applied.
    pub reserve: f64,
    pub source: ReserveSource,
    /// Last month's per-unit reserve × the change in the policy's in force.
    pub release: f64,
    /// The change in per-unit reserve (path or firing) × in force.
    pub accrual: f64,
    /// Fired value less the path's value, × in force; firing months only.
    pub true_up: f64,
}

/// Par WL's block-month quantities the ledger posts beyond the items
/// (`spec/par-wl` T-301), pool-level. Two are levels, read from the policies
/// after the month: the dividend liability, posted by its change, and the PUA
/// face in force, a level memo. The rest are the month's flows, summed from
/// the periods and posted as memo flows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ParWlBlockTotals {
    /// The dividend earned so far this policy year (REQ-603).
    pub dividend_liability: f64,
    /// Paid-up additions in force, face weighted by inforce.
    pub pua_face_in_force: f64,
    /// The month's expense on the dividend basis (D-9).
    pub expected_expense: f64,
    /// The anniversary dividend paid this month by component, each floored
    /// (REQ-107). The pro-rata dividends at death and maturity are not split.
    pub interest_component: f64,
    pub mortality_component: f64,
    pub expense_component: f64,
    /// Face bought this month.
    pub pua_face_bought: f64,
    pub oyt_bought: f64,
}

impl ParWlBlockTotals {
    /// Add one period's flows (its detail is pool-level already).
    pub fn add_flows(&mut self, d: &flexible_engine::output::ParWlPeriodDetail) {
        self.expected_expense += d.expected_expense;
        self.interest_component += d.interest_component_floored;
        self.mortality_component += d.mortality_component_floored;
        self.expense_component += d.expense_component_floored;
        self.pua_face_bought += d.pua_face_bought;
        self.oyt_bought += d.oyt_bought;
    }
}

/// Results for one block for one month.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonthlyBlockResult {
    /// Month index (0-based).
    pub month: u32,
    /// Credited rate used this month (annualized).
    pub credited_rate: f64,
    /// Earned rate from assets this month (annualized).
    pub earned_rate: f64,
    /// Aggregated liability cash flows.
    pub cash_flows: BlockCashFlows,
    /// Asset portfolio state at month-end.
    pub ending_asset_portfolio: AssetPortfolio,
    /// Total account value summed across all policies.
    pub total_account_value: f64,
    /// Reserve amounts by basis name (populated when inner loop runs).
    pub total_reserves: HashMap<String, f64>,
    /// Per-basis movement split and provenance for `total_reserves`
    /// (`spec/reserve-carry-path` FR-4, FR-5). Empty for a month with no
    /// inner loop.
    #[serde(default)]
    pub reserve_movements: HashMap<String, ReserveMovement>,
    /// Aggregate policy loan balance across all in-force policies.
    /// Shown alongside reserves for net exposure calculation.
    #[serde(default)]
    pub total_policy_loans: f64,
    /// Insurance in force: the death benefit summed across policies and
    /// WEIGHTED BY INFORCE.
    ///
    /// The weighting matters because `MonthlyPeriod`'s levels do not share a
    /// convention. `eom_account_value` is already pool-level; `death_benefit`
    /// is PER POLICY, the amount for one whole life. Summing it unweighted
    /// would report the face amount of fractionally-in-force policies as though
    /// all of them were whole.
    #[serde(default)]
    pub total_face_amount: f64,
    /// Cash surrender value in force, weighted by inforce for the same reason.
    #[serde(default)]
    pub total_surrender_value: f64,
    /// Guaranteed cash value in force, weighted by inforce: ISWL's schedule
    /// value (spec/iswl), zero for every product without one. Not the
    /// surrender value, which for ISWL is `max(GCV, fund)`.
    #[serde(default)]
    pub total_guaranteed_cash_value: f64,
    /// ISWL's side fund in force, pool-level and NOT floored: what the
    /// ledger's fund liability holds (`spec/iswl` T-301). `total_account_value`
    /// floors each fund at zero, as a credited balance; this keeps a negative
    /// fund negative. Zero for every product without a side fund.
    #[serde(default)]
    pub total_side_fund: f64,
    /// What the negative side funds in force owe, as a positive amount:
    /// minus the sum of the negative funds, pool-level. The opening row seeds
    /// the uncollected-charges account (20214090) with it, so a negative
    /// fund carried in is collected or released out of a balance that holds
    /// it. Zero when no fund is negative.
    #[serde(default)]
    pub total_side_fund_owed: f64,
    /// Par WL's block-month quantities the ledger posts beyond the items
    /// (`spec/par-wl` T-301). Zero for every other product.
    #[serde(default)]
    pub par_wl: ParWlBlockTotals,
    /// The month's cash flows split by product.
    ///
    /// `cash_flows` stays the block total and is what every existing reader
    /// sees; this is the breakdown beneath it, and the two agree by
    /// construction — both are aggregated from the same periods, each in policy
    /// order. Empty only on a hand-built result: the production path always
    /// fills it, and with one product in the block its single entry equals
    /// `cash_flows` exactly.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_product: CashFlowsByProduct,
    /// Number of policies still in force.
    pub policy_count: usize,
    /// Fractional in-force summed across all policies (Σ `eom_inforce`).
    /// The actuarial exposure measure — each policy decrements from 1.0 by
    /// mortality + lapse each month. Distinct from the integer `policy_count`.
    /// Consumed by the block-liability tracestore writer.
    #[serde(default)]
    pub total_eom_inforce: f64,
    /// Net realized gain/(loss) from this month's forced sales
    /// (reinvest-liquidation R5; 0.0 on legacy/par-sale runs). Feeds the
    /// `block_month_result` event and the R4030 ledger transaction.
    #[serde(default)]
    pub realized_gains: f64,
    /// Per-basis Variable Annuity pathwise AD Greeks (`spec/pathwise-ad-greeks` REQ-301).
    /// `None` (and omitted from JSON) unless `va_greeks.enabled == true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub va_greeks: Option<HashMap<String, VaBlockGreeks>>,
    /// Per-basis Universal Life forward-mode AD Greeks (`spec/ad-chunking-and-ul-greeks` REQ-205).
    /// `None` (and omitted from JSON) unless `ul_greeks.enabled == true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ul_greeks: Option<HashMap<String, UlBlockGreeks>>,
    /// Per-month dynamic VA hedging P&L, position telemetry, and basis-risk attribution
    /// (`spec/va-dynamic-hedging` REQ-303). `None` (and omitted from JSON) when inactive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hedge_attribution: Option<Box<actuarial_math::hedging::MonthlyHedgeAttribution>>,
    /// Per-month reinsurance ceded cash flows and reserve credits
    /// (`spec/reinsurance-engine-wiring` REQ-201, REQ-301). `None` (and omitted
    /// from JSON) when reinsurance is unconfigured or unmatched on this block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reinsurance: Option<Box<actuarial_math::reinsurance::MonthlyBlockReinsurance>>,
}

pub use actuarial_math::gpu::{UlBlockGreeks, UlGreeksConfig, VaGreeksConfig};

/// Block-level pathwise forward-mode AD Greeks for one Variable Annuity valuation
/// basis (`spec/pathwise-ad-greeks` REQ-301, D-6;
/// `spec/ad-chunking-and-ul-greeks` REQ-010, REQ-101).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VaBlockGreeks {
    pub month: u32,
    pub delta_basis: f64,
    pub primal_mean: f64,
    pub primal_cte70: f64,
    pub primal_cte95: f64,
    pub delta_mean: f64,
    pub delta_cte70: f64,
    pub delta_cte95: f64,
    pub rho_mean: f64,
    pub rho_cte70: f64,
    pub rho_cte95: f64,
    pub fee_mean: f64,
    pub fee_cte70: f64,
    pub fee_cte95: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mortality_cte70: Option<f64>,
    /// Additional chunked sensitivities keyed by explicit [`actuarial_math::gpu::VaSensitivity`].
    #[serde(
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty",
        with = "actuarial_math::gpu::serde_va_sensitivity_map"
    )]
    pub extra_sensitivities: std::collections::BTreeMap<
        actuarial_math::gpu::VaSensitivity,
        actuarial_math::gpu::VaSensitivityTriple,
    >,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub krd_profile: Vec<(u32, f64)>,
    /// Base aggregate liability PV (`agg_pv`) that produced `krd_profile`
    /// (`spec/krd-reinvestment-optimizer` REQ-501). Zero when `krd_profile` is empty.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub krd_pv_base: f64,
    /// Number of in-force policies included in `krd_profile` (REQ-503).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub krd_covered_policies: usize,
    pub boundary_tie_cte70: bool,
    pub boundary_tie_cte95: bool,
    pub delta_mode: actuarial_math::gpu::DeltaSeedMode,
    pub rate_rho_mode: actuarial_math::gpu::RateRhoMode,
    pub fee_target: actuarial_math::gpu::FeeSensitivityTarget,
    /// Model tier that produced the Greeks (`SimplifiedKernel` or `FullEngine`).
    pub model_tier: actuarial_math::gpvad::ReserveModelTier,
    /// Model tier that produced the block's reported reserve.
    #[serde(default)]
    pub reserve_model_tier: actuarial_math::gpvad::ReserveModelTier,
    /// Numerical method that produced the Greeks (`ad_forward` or `full_engine_bump`).
    #[serde(default)]
    pub method: actuarial_math::ad::GreeksMethod,
    pub accumulation_mode: actuarial_math::gpvad::AccumulationMode,
}

impl VaBlockGreeks {
    /// Build a [`VaBlockGreeks`] record from a [`actuarial_math::gpu::VaGreeksResult`]
    /// at switch-point 0.
    pub fn from_result(
        month: u32,
        result: &actuarial_math::gpu::VaGreeksResult,
        reserve_model_tier: actuarial_math::gpvad::ReserveModelTier,
        greeks_model_tier: actuarial_math::gpvad::ReserveModelTier,
        method: actuarial_math::ad::GreeksMethod,
    ) -> Option<Self> {
        let sp = result.switch_points.first()?;
        Some(Self {
            month,
            delta_basis: sp.delta_basis,
            primal_mean: sp.primal_mean,
            primal_cte70: sp.primal_cte70,
            primal_cte95: sp.primal_cte95,
            delta_mean: sp.delta_mean,
            delta_cte70: sp.delta_cte70,
            delta_cte95: sp.delta_cte95,
            rho_mean: sp.rho_mean,
            rho_cte70: sp.rho_cte70,
            rho_cte95: sp.rho_cte95,
            fee_mean: sp.fee_mean,
            fee_cte70: sp.fee_cte70,
            fee_cte95: sp.fee_cte95,
            mortality_cte70: sp.mortality_cte70,
            extra_sensitivities: sp.extra_sensitivities.clone(),
            krd_profile: Vec::new(),
            krd_pv_base: 0.0,
            krd_covered_policies: 0,
            boundary_tie_cte70: sp.boundary_tie_cte70,
            boundary_tie_cte95: sp.boundary_tie_cte95,
            delta_mode: result.delta_mode,
            rate_rho_mode: result.rate_rho_mode,
            fee_target: result.fee_target,
            model_tier: greeks_model_tier,
            reserve_model_tier,
            method,
            accumulation_mode: if result.used_gpu {
                actuarial_math::gpvad::AccumulationMode::GpuWorkgroupF32Neumaier
            } else {
                actuarial_math::gpvad::AccumulationMode::ExactCpuF64
            },
        })
    }

    /// Combine a sibling subgroup or block's Greeks into `self` at the same month
    /// and basis: dollar sensitivities (`primal`, `rho`, `fee`, `mortality`, `lapse`)
    /// sum linearly, while dimensionless `delta` / `asset_class_delta` are basis-weighted.
    pub fn merge_subgroup(&mut self, other: &Self) {
        let total_basis = self.delta_basis + other.delta_basis;
        let combine_delta = |d_a: f64, d_b: f64| {
            if total_basis > 0.0 {
                (d_a * self.delta_basis + d_b * other.delta_basis) / total_basis
            } else {
                0.0
            }
        };
        self.delta_mean = combine_delta(self.delta_mean, other.delta_mean);
        self.delta_cte70 = combine_delta(self.delta_cte70, other.delta_cte70);
        self.delta_cte95 = combine_delta(self.delta_cte95, other.delta_cte95);
        self.delta_basis = total_basis;
        self.primal_mean += other.primal_mean;
        self.primal_cte70 += other.primal_cte70;
        self.primal_cte95 += other.primal_cte95;
        self.rho_mean += other.rho_mean;
        self.rho_cte70 += other.rho_cte70;
        self.rho_cte95 += other.rho_cte95;
        self.fee_mean += other.fee_mean;
        self.fee_cte70 += other.fee_cte70;
        self.fee_cte95 += other.fee_cte95;
        self.mortality_cte70 = match (self.mortality_cte70, other.mortality_cte70) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        for (&k, &v) in &other.extra_sensitivities {
            self.extra_sensitivities
                .entry(k)
                .and_modify(|cur| cur.merge_subgroup(v))
                .or_insert(v);
        }
        self.boundary_tie_cte70 |= other.boundary_tie_cte70;
        self.boundary_tie_cte95 |= other.boundary_tie_cte95;
        if self.krd_profile.is_empty() && !other.krd_profile.is_empty() {
            self.krd_profile = other.krd_profile.clone();
            self.krd_pv_base = other.krd_pv_base;
            self.krd_covered_policies = other.krd_covered_policies;
        } else if !self.krd_profile.is_empty() && self.krd_profile.len() == other.krd_profile.len()
        {
            let (w_self, w_other) = if self.krd_pv_base > 0.0 && other.krd_pv_base > 0.0 {
                (self.krd_pv_base, other.krd_pv_base)
            } else if self.primal_cte70 > 0.0 && other.primal_cte70 > 0.0 {
                (self.primal_cte70 - other.primal_cte70, other.primal_cte70)
            } else {
                (0.0, 0.0)
            };
            let w_tot = w_self + w_other;
            if w_self > 0.0 && w_other > 0.0 && w_tot > 0.0 {
                for ((_, d_s), (_, d_o)) in self.krd_profile.iter_mut().zip(&other.krd_profile) {
                    *d_s = (*d_s * w_self + *d_o * w_other) / w_tot;
                }
            }
            self.krd_pv_base += other.krd_pv_base;
            self.krd_covered_policies += other.krd_covered_policies;
        }
        let (res_tier, grk_tier) = actuarial_math::ad::merge_greeks_model_tiers(
            (self.reserve_model_tier, self.model_tier),
            (other.reserve_model_tier, other.model_tier),
        );
        self.reserve_model_tier = res_tier;
        self.model_tier = grk_tier;
        self.method = actuarial_math::ad::merge_greeks_method(self.method, other.method);
        if other.accumulation_mode
            == actuarial_math::gpvad::AccumulationMode::GpuWorkgroupF32Neumaier
        {
            self.accumulation_mode =
                actuarial_math::gpvad::AccumulationMode::GpuWorkgroupF32Neumaier;
        }
    }

    /// Build [`actuarial_math::common::VaGreeksManifestProvenance`] from the run's
    /// configured [`VaGreeksConfig`] and observed block-level [`VaBlockGreeks`].
    /// Returns `None` when `cfg` is absent, disabled, or invalid.
    ///
    /// Aggregation across blocks is deterministic and order-independent
    /// (conservative worst-tier / worst-method merge via [`merge_greeks_model_tiers`]
    /// and [`merge_greeks_method`]).
    pub fn manifest_provenance<'a>(
        cfg: Option<&VaGreeksConfig>,
        observed: impl IntoIterator<Item = &'a Self>,
    ) -> Option<actuarial_math::common::VaGreeksManifestProvenance> {
        let cfg = cfg.filter(|c| c.enabled)?;
        let delta_mode = cfg.delta_mode?;
        let mut saw_gpu = false;
        let mut tiers: Option<(
            actuarial_math::gpvad::ReserveModelTier,
            actuarial_math::gpvad::ReserveModelTier,
        )> = None;
        let mut method: Option<actuarial_math::ad::GreeksMethod> = None;
        for g in observed {
            let pair = (g.reserve_model_tier, g.model_tier);
            tiers = Some(match tiers {
                Some(cur) => actuarial_math::ad::merge_greeks_model_tiers(cur, pair),
                None => pair,
            });
            method = Some(match method {
                Some(cur) => actuarial_math::ad::merge_greeks_method(cur, g.method),
                None => g.method,
            });
            if g.accumulation_mode
                == actuarial_math::gpvad::AccumulationMode::GpuWorkgroupF32Neumaier
            {
                saw_gpu = true;
            }
        }
        let (reserve_model_tier, model_tier) = tiers.unwrap_or((
            actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
            actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
        ));
        let method = method.unwrap_or(actuarial_math::ad::GreeksMethod::AdForward);
        Some(actuarial_math::common::VaGreeksManifestProvenance {
            delta_mode,
            rate_rho_mode: cfg.rate_rho_mode,
            fee_target: cfg.fee_target,
            compute_krd: cfg.compute_krd,
            compute_mortality: cfg.compute_mortality,
            extra_sensitivities: cfg.extra_sensitivities.clone(),
            full_engine_policy: cfg.full_engine_policy,
            kernel_id: actuarial_math::gpu::KernelRegistry::get(
                actuarial_math::gpu::KernelId::VariableAnnuityGreeks,
            )
            .name
            .to_string(),
            model_tier,
            reserve_model_tier,
            method,
            accumulation_mode: if saw_gpu {
                actuarial_math::gpvad::AccumulationMode::GpuWorkgroupF32Neumaier
            } else {
                actuarial_math::gpvad::AccumulationMode::ExactCpuF64
            },
        })
    }
}

/// Build [`actuarial_math::common::UlGreeksManifestProvenance`] from the run's
/// configured [`UlGreeksConfig`] and observed block-level [`UlBlockGreeks`].
/// Returns `None` when `cfg` is absent or disabled.
///
/// Aggregation across blocks is deterministic and order-independent
/// (conservative worst-tier / worst-method merge via [`merge_greeks_model_tiers`]
/// and [`merge_greeks_method`]).
pub fn ul_greeks_manifest_provenance<'a>(
    cfg: Option<&UlGreeksConfig>,
    observed: impl IntoIterator<Item = &'a UlBlockGreeks>,
) -> Option<actuarial_math::common::UlGreeksManifestProvenance> {
    let cfg = cfg.filter(|c| c.enabled)?;
    let mut saw_gpu = false;
    let mut tiers: Option<(
        actuarial_math::gpvad::ReserveModelTier,
        actuarial_math::gpvad::ReserveModelTier,
    )> = None;
    let mut method: Option<actuarial_math::ad::GreeksMethod> = None;
    let mut total_jump_events = 0_u64;
    for g in observed {
        let pair = (g.reserve_model_tier, g.greeks_model_tier);
        tiers = Some(match tiers {
            Some(cur) => actuarial_math::ad::merge_greeks_model_tiers(cur, pair),
            None => pair,
        });
        method = Some(match method {
            Some(cur) => actuarial_math::ad::merge_greeks_method(cur, g.method),
            None => g.method,
        });
        total_jump_events = total_jump_events.saturating_add(g.jump_events);
        if g.accumulation_mode == actuarial_math::gpvad::AccumulationMode::GpuWorkgroupF32Neumaier {
            saw_gpu = true;
        }
    }
    let (reserve_model_tier, model_tier) = tiers.unwrap_or((
        actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
        actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
    ));
    let method = method.unwrap_or(actuarial_math::ad::GreeksMethod::AdForward);
    Some(actuarial_math::common::UlGreeksManifestProvenance {
        sensitivities: cfg.effective_sensitivities(),
        discontinuity_policy: cfg.discontinuity_policy,
        full_engine_policy: cfg.full_engine_policy,
        kernel_id: actuarial_math::gpu::KernelRegistry::get(
            actuarial_math::gpu::KernelId::UlStandardGreeks,
        )
        .name
        .to_string(),
        model_tier,
        reserve_model_tier,
        method,
        accumulation_mode: if saw_gpu {
            actuarial_math::gpvad::AccumulationMode::GpuWorkgroupF32Neumaier
        } else {
            actuarial_math::gpvad::AccumulationMode::ExactCpuF64
        },
        total_jump_events,
    })
}

impl MonthlyBlockResult {
    /// Net interest spread (the carrier's gross interest margin) this month:
    /// `earned_rate − credited_rate`. A first-class, derived metric for margin
    /// monitoring and variance analysis — computed from the two rates rather
    /// than stored, so it can never drift. Persisted `earned_rate`/`credited_rate`
    /// (e.g. `block_liability_monthly`) let the same quantity be queried as
    /// `earned_rate - credited_rate`.
    pub fn net_spread(&self) -> f64 {
        self.earned_rate - self.credited_rate
    }
}

/// Top-level configuration for an ALM run.
pub struct AlmRunConfig {
    /// Number of months to project.
    pub projection_months: u32,
    /// Seed credited rate for month 0 (annualized).
    pub seed_credited_rate: f64,
    /// Economic scenario data.
    pub economic_scenario: EconomicScenario,
    /// Projection start date (ALM month M's valuation date = start + M months).
    /// Used to adjust reserves from policy month boundaries to the valuation date.
    pub projection_start_date: NaiveDate,
}

/// Mutually exclusive breakdown of [`AlmRunResult::reserve_elapsed`] (`#797c`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReserveTimingSplit {
    /// Block-months that executed at least one firing or VA precompute bucket.
    pub firing: std::time::Duration,
    /// Block-months with carry/exit work only and no firing.
    pub carry: std::time::Duration,
    /// Block-months that executed neither firing nor carry/exit work.
    pub no_work: std::time::Duration,
    /// Number of non-firing inforce policy-months routed through the
    /// basis-indexed carry fast path.
    pub carry_fast_path_policies: u64,
    /// Number of non-firing inforce policy-months routed through the
    /// HashMap-based carry fallback path.
    pub carry_fallback_path_policies: u64,
}

/// Full results from an ALM run.
pub struct AlmRunResult {
    /// Per-block monthly results, keyed by block_id.
    pub block_results: HashMap<String, Vec<MonthlyBlockResult>>,
    /// Wall-clock duration of validation and the month march, ending at
    /// `AlmEvent::RunCompleted`; excludes end-of-run collection and reconciliation.
    pub elapsed: std::time::Duration,
    /// Wall time of end-of-run collection and reconciliation (block results,
    /// KRD/hedge/reinsurance summaries, population, contract value, reinsurance,
    /// reserve coverage, assets, and diagnostic snapshots) after the march.
    /// Does not overlap `elapsed`, so `elapsed + reconcile_elapsed` approximates
    /// the wall time of the `run*` call.
    pub reconcile_elapsed: std::time::Duration,
    /// Time inside the reserve firings, summed over every block-month in
    /// which one fired. Block-months run in parallel once a run has enough
    /// blocks, so this is a share of `block_month_elapsed`, not of `elapsed`.
    pub reserve_elapsed: std::time::Duration,
    /// Mutually exclusive reserve timing buckets summing to `reserve_elapsed` (`#797c`).
    pub reserve_timing_split: ReserveTimingSplit,
    /// Time inside `run_block_month`, summed over every block-month. The
    /// denominator for `reserve_elapsed`; equals `elapsed` less validation and
    /// per-month bookkeeping when blocks run sequentially.
    pub block_month_elapsed: std::time::Duration,
    /// Time inside `step_one_policy`, summed across parallel policies. A share
    /// of CPU time, comparable to `block_month_elapsed`, not wall-clock `elapsed`.
    pub liability_step_elapsed: std::time::Duration,
    /// Time building and storing per-policy-month assurance observations,
    /// summed across parallel policies. Same accounting as `liability_step_elapsed`.
    pub assurance_capture_elapsed: std::time::Duration,
    /// Wall time of the single-threaded end-of-run observation drain and
    /// reconciliation passes. A sub-span of `reconcile_elapsed`, not of `elapsed`.
    pub reconciliation_elapsed: std::time::Duration,
    /// All diagnostics captured during the run.
    pub diagnostics: Vec<Diagnostic>,
    /// Summary counts by severity and category.
    pub diagnostic_summary: DiagnosticSummary,
    /// Liability Key-Rate Duration method actually executed across resolved KRD
    /// firings in this run (`None` when KRD did not fire or never resolved).
    /// Conservative: reports `BumpAndRevalue` if any firing ran or fell back to bump.
    pub executed_krd_method: Option<actuarial_math::interest::KeyRateMethod>,
    /// Per-block end-of-run summary of KRD reinvestment optimization
    /// (`spec/krd-reinvestment-optimizer` REQ-603). Empty when unconfigured.
    pub krd_optimization:
        std::collections::BTreeMap<String, crate::alm::reinvestment::KrdOptimizationBlockSummary>,
    /// Per-block end-of-run summary of dynamic VA hedging
    /// (`spec/va-dynamic-hedging` REQ-502). Empty when unconfigured.
    pub hedge_summary:
        std::collections::BTreeMap<String, actuarial_math::hedging::BlockHedgeSummary>,
    /// Per-block end-of-run summary of reinsurance treaty cash flows and ending
    /// reserve credits (`spec/reinsurance-engine-wiring` REQ-503). Empty when unconfigured.
    pub reinsurance_summary:
        std::collections::BTreeMap<String, actuarial_math::reinsurance::BlockReinsuranceSummary>,
    /// Per-policy-month population movement observations captured across marched months (`#633`).
    pub population_observations: Vec<actuarial_math::common::PolicyMonthPopulationObservation>,
    /// Policy population and termination reconciliation report computed across the run (`#633`).
    pub population_verification: Option<actuarial_math::common::PopulationVerificationReport>,
    /// Per-policy-month contract-value observations captured across marched months (`#634`).
    pub contract_value_observations:
        Vec<actuarial_math::common::PolicyMonthContractValueObservation>,
    /// Contract value, loan, and guarantee reconciliation report computed across the run (`#634`).
    pub contract_value_verification:
        Option<actuarial_math::common::ContractValueVerificationReport>,
    /// Per-policy-month and treaty-settlement reinsurance observations captured across the run (`#636`).
    pub reinsurance_observations: Vec<actuarial_math::common::PolicyMonthReinsuranceObservation>,
    /// Gross, ceded, net, retention, and tie-out reconciliation report when reinsurance is configured (`#636`).
    pub reinsurance_verification: Option<actuarial_math::common::ReinsuranceVerificationReport>,
    /// Required reserve calculation and policy-block-portfolio bridge verification (`#641`).
    pub reserve_coverage_verification:
        Option<actuarial_math::common::ReserveCoverageVerificationReport>,
    /// Asset holding roll-forward, cash bridge, and portfolio tie-out verification (`#638`).
    pub asset_verification: Option<actuarial_math::common::AssetVerificationReport>,
    /// Per-basis, per-family GPU valuation routing telemetry (`#751`).
    /// `None` when no `reserve_dispatcher` was attached OR when routing evidence
    /// was poisoned (distinguished by `gpu_routing_unavailable`).
    pub gpu_routing: Option<actuarial_math::common::GpuRoutingReport>,
    /// True when a `reserve_dispatcher` was attached but `gpu_routing` evidence
    /// was poisoned or tainted, so `gpu_routing: None` is a failure rather than
    /// legitimately absent routing (`#764`).
    pub gpu_routing_unavailable: bool,
    /// Per-component assurance drain/reconcile wall & thread-CPU timings and
    /// direct container retained-evidence counts (`#763`).
    ///
    /// Nesting: `Σ(5 serial families drain+reconcile wall) <= reconciliation_elapsed <= reconcile_elapsed`.
    pub assurance_timing: crate::alm::assurance_timing::AssuranceComponentTimings,
    /// Compact monthly diagnostic counters for deduplicated categories (`NlgFailure`,
    /// `Tax7702Violation`, `#781`).
    pub monthly_diagnostic_counts: crate::diagnostics::MonthlyDiagnosticCounts,
    /// Selected `audit_policy_ids` expected reserve units retained in both modes (`#782a`).
    pub audit_expected_reserve_units: Vec<actuarial_math::common::ExpectedReserveUnit>,
    /// Selected `audit_policy_ids` produced reserve observations retained in both modes (`#782a`).
    pub audit_produced_reserve_observations:
        Vec<actuarial_math::common::ProducedReserveObservation>,
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

// ============================================================================
// ALM Run Validation
// ============================================================================

/// Summary produced by successful validation of ALM run inputs.
#[derive(Debug, Clone)]
pub struct AlmRunValidation {
    /// Total in-force policy count across all blocks.
    pub total_inforce: usize,
    /// Distinct product keys referenced by in-force policies.
    pub active_product_keys: HashSet<String>,
    /// Whether the economic scenario is shorter than projection horizon.
    pub scenario_truncated: bool,
    /// Number of months the scenario covers.
    pub scenario_months: usize,
    /// Warnings (non-fatal issues detected during validation).
    pub warnings: Vec<AlmValidationWarning>,
}

/// Fatal validation error — the ALM run cannot proceed.
#[derive(Debug, Clone)]
pub enum AlmValidationError {
    /// Seed credited rate is NaN, infinite, or outside [−0.5, 1.0].
    InvalidSeedRate { value: f64 },
    /// Projection months is zero (empty loop).
    ZeroProjectionMonths,
    /// No asset model entry for a block.
    MissingAssetModel { block_id: String },
    /// No credited rate strategy entry for a block.
    MissingCreditedRateStrategy { block_id: String },
    /// A policy references a product key not in the product registry.
    MissingProduct {
        block_id: String,
        policy_id: String,
        product_key: String,
    },
    /// No assumptions entry for a product key used by in-force policies.
    MissingAssumptions { product_key: String },
    /// The product's mortality carries a generational improvement scale but
    /// the policy's state has no issue year to place it in calendar time
    /// (`spec/generational-mortality-improvement` D-2).
    ImprovementWithoutIssueYear {
        block_id: String,
        policy_id: String,
        product_key: String,
        detail: String,
    },
    /// The product matures past the end of a mortality table it is run on:
    /// a configuration error, refused before the first month (actuary,
    /// 2026-10-13).
    MaturityPastMortalityTable {
        product_key: String,
        basis: String,
        detail: String,
    },
    /// Discrete stochastic mode requires every policy's initial `inforce` to be
    /// strictly binary (`0.0` or `1.0`), rejecting `NaN`, `±Inf`, negative,
    /// fractional, and `> 1.0` values before month 0 (`REQ-302`).
    NonBinaryInitialInforce {
        block_id: String,
        policy_id: String,
        inforce: f64,
    },
}

impl fmt::Display for AlmValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSeedRate { value } => {
                write!(
                    f,
                    "seed_credited_rate is invalid: {value} (must be finite and in [-0.5, 1.0])"
                )
            }
            Self::ZeroProjectionMonths => write!(f, "projection_months is 0"),
            Self::MissingAssetModel { block_id } => {
                write!(f, "no asset model for block '{block_id}'")
            }
            Self::MissingCreditedRateStrategy { block_id } => {
                write!(f, "no credited rate strategy for block '{block_id}'")
            }
            Self::MissingProduct {
                block_id,
                policy_id,
                product_key,
            } => write!(
                f,
                "policy '{policy_id}' in block '{block_id}' references unknown product '{product_key}'"
            ),
            Self::MissingAssumptions { product_key } => {
                write!(f, "no assumptions for product key '{product_key}'")
            }
            Self::ImprovementWithoutIssueYear {
                block_id,
                policy_id,
                product_key,
                detail,
            } => write!(
                f,
                "policy '{policy_id}' in block '{block_id}' on product '{product_key}': {detail}"
            ),
            Self::MaturityPastMortalityTable {
                product_key,
                basis,
                detail,
            } => write!(f, "product key '{product_key}', {basis} basis: {detail}"),
            Self::NonBinaryInitialInforce {
                block_id,
                policy_id,
                inforce,
            } => write!(
                f,
                "policy '{policy_id}' in block '{block_id}' has non-binary initial inforce {inforce} (discrete_stochastic requires 0.0 or 1.0)"
            ),
        }
    }
}

/// Non-fatal validation warning — the run can proceed but results may be affected.
#[derive(Debug, Clone)]
pub enum AlmValidationWarning {
    /// Economic scenario has fewer months than the projection horizon.
    ScenarioShorterThanHorizon {
        scenario_months: usize,
        projection_months: u32,
    },
    /// Inner-loop config is missing for a product key (reserves will be skipped).
    MissingInnerLoopConfig { product_key: String },
    /// No blocks have in-force policies.
    NoInforcePolicies,
    /// A block has an empty block_id.
    EmptyBlockId { index: usize },
    /// A block has non-empty rate history at run start.
    NonEmptyRateHistory { block_id: String },
}

impl fmt::Display for AlmValidationWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScenarioShorterThanHorizon {
                scenario_months,
                projection_months,
            } => write!(
                f,
                "economic scenario covers {scenario_months} months but projection runs {projection_months}"
            ),
            Self::MissingInnerLoopConfig { product_key } => {
                write!(f, "no inner-loop config for product key '{product_key}'")
            }
            Self::NoInforcePolicies => write!(f, "no blocks have in-force policies"),
            Self::EmptyBlockId { index } => {
                write!(f, "block at index {index} has an empty block_id")
            }
            Self::NonEmptyRateHistory { block_id } => {
                write!(
                    f,
                    "block '{block_id}' has non-empty rate history at run start"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alm::mbs::{DefaultModel, MbsHolding};

    fn portfolio_with_one_mbs(default_model: Option<DefaultModel>) -> AssetPortfolio {
        let mut h = MbsHolding::new(1_000_000.0, 1_000_000.0, 0.05, 360, 360, "AA", "MBS");
        h.default_model = default_model;
        AssetPortfolio {
            cash: 50_000.0,
            book_value: 1_050_000.0,
            market_value: 1_050_000.0,
            bonds: vec![],
            mbs: vec![h],
            swaps: vec![],
            policy_loans: 25_000.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        }
    }

    #[test]
    fn portfolio_margin_factor_one_is_identity() {
        let p = portfolio_with_one_mbs(Some(DefaultModel::non_agency(0.05, 0.40)));
        let baked = p.with_vm20_credit_default_margin(1.0);
        let baseline = p.mbs[0].default_model.as_ref().unwrap();
        let baked_dm = baked.mbs[0].default_model.as_ref().unwrap();
        assert!((baked_dm.base_cdr - baseline.base_cdr).abs() < 1e-15);
    }

    #[test]
    fn portfolio_margin_uplifts_each_mbs_default_model() {
        let p = portfolio_with_one_mbs(Some(DefaultModel::non_agency(0.05, 0.40)));
        let baked = p.with_vm20_credit_default_margin(1.25);
        let dm = baked.mbs[0].default_model.as_ref().unwrap();
        assert!((dm.base_cdr - 0.0625).abs() < 1e-15);
    }

    #[test]
    fn portfolio_margin_leaves_non_mbs_fields_unchanged() {
        let p = portfolio_with_one_mbs(Some(DefaultModel::non_agency(0.05, 0.40)));
        let baked = p.with_vm20_credit_default_margin(1.25);
        assert_eq!(baked.cash, p.cash);
        assert_eq!(baked.book_value, p.book_value);
        assert_eq!(baked.market_value, p.market_value);
        assert_eq!(baked.bonds.len(), p.bonds.len());
        assert_eq!(baked.swaps.len(), p.swaps.len());
        assert_eq!(baked.policy_loans, p.policy_loans);
    }

    #[test]
    fn portfolio_margin_empty_mbs_returns_clone() {
        let p = AssetPortfolio::new(100_000.0);
        assert!(p.mbs.is_empty());
        let baked = p.with_vm20_credit_default_margin(1.50);
        assert!(baked.mbs.is_empty());
        assert_eq!(baked.cash, p.cash);
    }

    #[test]
    fn portfolio_margin_mbs_without_default_model_passes_through() {
        // Agency pass-throughs (default_model = None) shouldn't trip
        // up the portfolio-level helper.
        let p = portfolio_with_one_mbs(None);
        let baked = p.with_vm20_credit_default_margin(1.25);
        assert!(baked.mbs[0].default_model.is_none());
    }

    #[test]
    fn portfolio_margin_propagates_to_multiple_mbs_holdings() {
        let h1 = {
            let mut h = MbsHolding::new(500_000.0, 500_000.0, 0.05, 360, 360, "AA", "MBS");
            h.default_model = Some(DefaultModel::non_agency(0.05, 0.40));
            h
        };
        let h2 = {
            let mut h = MbsHolding::new(750_000.0, 750_000.0, 0.06, 360, 360, "BBB", "MBS");
            h.default_model = Some(DefaultModel::non_agency(0.08, 0.50));
            h
        };
        let p = AssetPortfolio {
            cash: 0.0,
            book_value: 1_250_000.0,
            market_value: 1_250_000.0,
            bonds: vec![],
            mbs: vec![h1, h2],
            swaps: vec![],
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        };
        let baked = p.with_vm20_credit_default_margin(1.20);
        assert!((baked.mbs[0].default_model.as_ref().unwrap().base_cdr - 0.06).abs() < 1e-15);
        assert!((baked.mbs[1].default_model.as_ref().unwrap().base_cdr - 0.096).abs() < 1e-15);
    }

    #[test]
    fn net_spread_is_earned_minus_credited() {
        let result = MonthlyBlockResult {
            reserve_movements: Default::default(),
            by_product: Default::default(),
            month: 3,
            credited_rate: 0.04,
            earned_rate: 0.0525,
            cash_flows: BlockCashFlows {
                premiums_received: 0.0,
                death_claims_paid: 0.0,
                surrender_benefits_paid: 0.0,
                maturity_benefits_paid: 0.0,
                expenses_paid: 0.0,
                policy_charges_deducted: 0.0,
                acquisition_expense: 0.0,
                maintenance_expense: 0.0,
                net_cash_flow: 0.0,
                items: Default::default(),
            },
            ending_asset_portfolio: AssetPortfolio::new(0.0),
            total_account_value: 0.0,
            total_reserves: std::collections::HashMap::new(),
            total_policy_loans: 0.0,
            policy_count: 0,
            total_eom_inforce: 0.0,
            total_face_amount: 0.0,
            total_surrender_value: 0.0,
            total_guaranteed_cash_value: 0.0,
            total_side_fund: 0.0,
            total_side_fund_owed: 0.0,
            par_wl: Default::default(),
            realized_gains: 0.0,
            va_greeks: None,
            ul_greeks: None,
            hedge_attribution: None,
            reinsurance: None,
        };
        assert!((result.net_spread() - 0.0125).abs() < 1e-12);
    }

    #[test]
    fn greeks_manifest_provenance_and_merge_subgroup_are_order_independent_for_ul_and_va() {
        use actuarial_math::ad::GreeksMethod;
        use actuarial_math::gpu::{DeltaSeedMode, FeeSensitivityTarget, RateRhoMode};
        use actuarial_math::gpvad::{AccumulationMode, ReserveModelTier};

        // UL: one FallbackToBumpAndRevalue (proxy mismatch FE/SK) block + one AdForward (SK/SK) block.
        let ul_ad = UlBlockGreeks {
            block_reserve: 100.0,
            scenario_reserves: vec![100.0],
            sensitivities: Default::default(),
            jump_events: 0,
            binding_tie_scenarios: 0,
            cte_boundary_tie: false,
            chunk_count: 1,
            reserve_model_tier: ReserveModelTier::SimplifiedKernel,
            greeks_model_tier: ReserveModelTier::SimplifiedKernel,
            method: GreeksMethod::AdForward,
            accumulation_mode: AccumulationMode::ExactCpuF64,
        };
        let ul_fb = UlBlockGreeks {
            jump_events: 3,
            reserve_model_tier: ReserveModelTier::FullEngine,
            greeks_model_tier: ReserveModelTier::SimplifiedKernel,
            method: GreeksMethod::BumpAndRevalueFallback,
            accumulation_mode: AccumulationMode::GpuWorkgroupF32Neumaier,
            ..ul_ad.clone()
        };
        let ul_cfg = UlGreeksConfig {
            enabled: true,
            ..Default::default()
        };
        let ul_ab = ul_greeks_manifest_provenance(Some(&ul_cfg), [&ul_ad, &ul_fb]).unwrap();
        let ul_ba = ul_greeks_manifest_provenance(Some(&ul_cfg), [&ul_fb, &ul_ad]).unwrap();
        assert_eq!(
            ul_ab, ul_ba,
            "UL manifest provenance must be order-independent"
        );
        assert_eq!(ul_ab.method, GreeksMethod::BumpAndRevalueFallback);
        assert_eq!(ul_ab.reserve_model_tier, ReserveModelTier::FullEngine);
        assert_eq!(ul_ab.model_tier, ReserveModelTier::SimplifiedKernel);
        assert_eq!(ul_ab.total_jump_events, 3);

        let mut ul_m1 = ul_ad.clone();
        ul_m1.merge_subgroup(&ul_fb);
        let mut ul_m2 = ul_fb.clone();
        ul_m2.merge_subgroup(&ul_ad);
        assert_eq!(ul_m1.method, GreeksMethod::BumpAndRevalueFallback);
        assert_eq!(ul_m2.method, GreeksMethod::BumpAndRevalueFallback);
        assert_eq!(ul_m1.reserve_model_tier, ul_m2.reserve_model_tier);
        assert_eq!(ul_m1.greeks_model_tier, ul_m2.greeks_model_tier);

        // VA: one FullEngineBump (FE/FE) block + one AdForward (SK/SK) block, and proxy (FE/SK).
        let mk_va = |res_t, grk_t, method| VaBlockGreeks {
            month: 0,
            delta_basis: 100.0,
            primal_mean: 10.0,
            primal_cte70: 12.0,
            primal_cte95: 15.0,
            delta_mean: -0.2,
            delta_cte70: -0.25,
            delta_cte95: -0.3,
            rho_mean: -1.0,
            rho_cte70: -1.2,
            rho_cte95: -1.5,
            fee_mean: -0.5,
            fee_cte70: -0.6,
            fee_cte95: -0.7,
            mortality_cte70: None,
            extra_sensitivities: Default::default(),
            krd_profile: Vec::new(),
            krd_pv_base: 0.0,
            krd_covered_policies: 0,
            boundary_tie_cte70: false,
            boundary_tie_cte95: false,
            delta_mode: DeltaSeedMode::EquityOnly,
            rate_rho_mode: RateRhoMode::DiscountOnly,
            fee_target: FeeSensitivityTarget::AllFees,
            model_tier: grk_t,
            reserve_model_tier: res_t,
            method,
            accumulation_mode: AccumulationMode::ExactCpuF64,
        };
        let va_ad = mk_va(
            ReserveModelTier::SimplifiedKernel,
            ReserveModelTier::SimplifiedKernel,
            GreeksMethod::AdForward,
        );
        let va_fe = mk_va(
            ReserveModelTier::FullEngine,
            ReserveModelTier::FullEngine,
            GreeksMethod::FullEngineBump,
        );
        let va_proxy = mk_va(
            ReserveModelTier::FullEngine,
            ReserveModelTier::SimplifiedKernel,
            GreeksMethod::AdForward,
        );
        let va_cfg = VaGreeksConfig {
            enabled: true,
            delta_mode: Some(DeltaSeedMode::EquityOnly),
            ..Default::default()
        };
        let va_ab = VaBlockGreeks::manifest_provenance(Some(&va_cfg), [&va_ad, &va_fe]).unwrap();
        let va_ba = VaBlockGreeks::manifest_provenance(Some(&va_cfg), [&va_fe, &va_ad]).unwrap();
        assert_eq!(
            va_ab, va_ba,
            "VA manifest provenance must be order-independent"
        );
        assert_eq!(va_ab.method, GreeksMethod::FullEngineBump);
        assert_eq!(va_ab.reserve_model_tier, ReserveModelTier::FullEngine);
        assert_eq!(va_ab.model_tier, ReserveModelTier::FullEngine);

        // Proxy mismatch (FE reserve / SK Greeks) dominates FE/FE regardless of order.
        let va_p1 = VaBlockGreeks::manifest_provenance(Some(&va_cfg), [&va_fe, &va_proxy]).unwrap();
        let va_p2 = VaBlockGreeks::manifest_provenance(Some(&va_cfg), [&va_proxy, &va_fe]).unwrap();
        assert_eq!(va_p1, va_p2);
        assert_eq!(va_p1.reserve_model_tier, ReserveModelTier::FullEngine);
        assert_eq!(va_p1.model_tier, ReserveModelTier::SimplifiedKernel);
        assert_eq!(va_p1.method, GreeksMethod::FullEngineBump);

        let mut vm1 = va_ad.clone();
        vm1.merge_subgroup(&va_fe);
        let mut vm2 = va_fe.clone();
        vm2.merge_subgroup(&va_ad);
        assert_eq!(vm1.method, vm2.method);
        assert_eq!(vm1.reserve_model_tier, vm2.reserve_model_tier);
        assert_eq!(vm1.model_tier, vm2.model_tier);
    }

    #[test]
    fn monthly_economic_data_default_is_zeroed() {
        let d = MonthlyEconomicData {
            month: 3,
            risk_free_rate: 0.04,
            ..Default::default()
        };
        assert_eq!(d.month, 3);
        assert_eq!(d.risk_free_rate, 0.04);
        assert_eq!(d.credit_spread, 0.0);
        assert!(d.yield_curve.is_none());
        assert!(d.factor_values.is_none());
        assert!(d.derived.is_empty());
        assert!(d.equity_return.is_none());
    }
}
