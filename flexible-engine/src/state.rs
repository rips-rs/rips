//! Policy state tracked during projection.

use serde::{Deserialize, Serialize};

use super::charges::MAX_BANDED_COI_BANDS;
use super::fund_bucket;
use super::loans::{LoanState, WithdrawalState};
use super::nlg::{CgBucketState, MAX_SHADOW_ACCOUNTS, ShadowAccountState};
use super::product::UniversalLifeProduct;

/// Per-policy-year cached monthly rates for shadow accounts and banded COI,
/// boxed behind `Option` on [`PolicyState`] so plain UL policies pay only 8
/// bytes (and zero heap allocations) while GUL/banded products skip 11/12
/// `powf(1/12)` conversions per policy year.
#[derive(Debug, Clone, Default)]
pub struct YearlyExtraRateCache {
    pub policy_year: u32,
    pub shadow_coi_rates: [f64; MAX_SHADOW_ACCOUNTS],
    pub shadow_interest_rates: [f64; MAX_SHADOW_ACCOUNTS],
    pub banded_coi_rates: [f64; MAX_BANDED_COI_BANDS],
}

use super::tax7702::TaxQualificationState;
use super::types::DeathBenefitOption;
/// The survivorship below which a policy is off the books: a floating-point
/// floor, not a business rule (`spec/inforce-threshold` FR-1). Stated once, in
/// the policy-month driver's conventions (ADR-005, issue #226).
use actuarial_math::policy_month::conventions::INFORCE_FLOOR;

// ============================================================================
// Policy State
// ============================================================================

/// Policy state that evolves through the projection
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PolicyState {
    /// Current account value
    pub account_value: f64,
    /// What a bucketed (IUL) fund owes beyond its buckets, which cannot go
    /// negative: charges they could not pay. The account value is the buckets
    /// less this, so it goes negative like any other UL fund, and lapses with
    /// no value unless a no-lapse guarantee holds it (actuary, 2026-09-30).
    /// Premium repays it before reaching a bucket.
    #[serde(default)]
    pub bucket_deficit: f64,
    /// Cumulative premiums paid
    pub cumulative_premiums: f64,
    /// Premium paid across policy year 1, frozen when that year closes.
    ///
    /// `PercentOfFirstYearPremium` expense rows resolve against this. On a
    /// flexible-premium contract the year-1 total is not knowable at issue and
    /// is not the scheduled premium, so it has to be observed: while year 1 is
    /// open this tracks premium-to-date, which is the only honest answer
    /// before the year closes, and it stops moving at month 12.
    #[serde(default)]
    pub first_year_premium: f64,
    /// Tax basis for gain calculations
    pub tax_basis: f64,
    /// Current death benefit
    pub death_benefit: f64,
    /// Current surrender value
    pub surrender_value: f64,
    /// In-force indicator (1.0 = in force, 0.0 = terminated)
    pub inforce: f64,
    /// Current policy month
    pub policy_month: u32,
    /// Current attained age (months)
    pub attained_age_months: u32,
    /// Bucketed account value for IUL, VUL, and bucketed UL products.
    /// When `Some`, the engine uses bucket mechanics; when `None`, it falls
    /// back to the single `account_value` path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buckets: Option<fund_bucket::BucketedAccountValue>,

    // --- No-Lapse Guarantee state ---
    /// Whether the no-lapse guarantee is currently active (passing the funding test).
    /// Defaults to `true` — policies start with NLG in force if the product has one.
    #[serde(default = "default_true")]
    pub nlg_active: bool,
    /// Latched flag: `true` once the NLG test has ever failed.
    /// When `catch_up_allowed = false`, `nlg_active` can never restore after this is set.
    #[serde(default)]
    pub nlg_ever_failed: bool,
    /// Accumulated premium value for the NLG test.
    /// Equals cumulative premiums paid, possibly with interest accumulation.
    #[serde(default)]
    pub nlg_accumulated_value: f64,
    /// Shadow account states (one per shadow account spec on the product).
    /// Empty when the product has no shadow accounts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadow_account_states: Vec<ShadowAccountState>,
    /// CG bucket state (3-bucket continuation guarantee system).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cg_bucket_state: Option<CgBucketState>,
    /// Basic no-lapse guarantee (Minimum Monthly Premium) test state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basic_nlg: Option<super::nlg::BasicNlgState>,
    /// Policy loan state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loan_state: Option<LoanState>,
    /// Withdrawal state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawal_state: Option<WithdrawalState>,
    /// IRC §7702 tax qualification state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_qualification_state: Option<TaxQualificationState>,
    /// The policy's issue year, for a generational mortality table
    /// (`spec/generational-mortality-improvement`): the calendar year of
    /// policy year `d` is `issue_year + d − 1`. Set by the engine binary from
    /// the contract's issue date; `None` on the standalone paths that have
    /// no date, which is fine until a table carries an improvement scale.
    #[serde(default)]
    pub issue_year: Option<u32>,

    // --- Per-policy-year rate cache (perf-fix, profile-driven) ---
    //
    // The mortality and lapse rates fed to the engine come from
    // (issue_age, policy_year)-keyed tables — the annual rate is
    // constant for 12 consecutive cycles, but the monthly equivalent
    // (`1 - (1 - q_annual)^(1/12)`) was being recomputed every cycle.
    // These four fields cache the annual/monthly rates for the active policy
    // year; `build_cycle_context_impl` checks `rate_cache_policy_year`
    // and only triggers the powf when the year changes (≈11/12 of
    // cycles avoid the recomputation). Plain f64/u32 (not Cell<…>)
    // so PolicyState stays `Sync` for Rayon parallelism — the
    // build_cycle_context_impl call site takes `&mut PolicyState` and
    // mutates the cache directly.
    #[serde(skip)]
    pub annual_qx_cache: f64,
    #[serde(skip)]
    pub mortality_rate_cache: f64,
    #[serde(skip)]
    pub lapse_rate_cache: f64,
    /// `0` when the cache is uninitialized — every real `policy_year`
    /// is `>= 1`, so this is a safe sentinel.
    #[serde(skip)]
    pub rate_cache_policy_year: u32,
    /// Optional per-policy-year cache for shadow-account and banded-COI
    /// monthly rates (allocated only for products that use them).
    #[serde(skip)]
    pub yearly_extra_cache: Option<Box<YearlyExtraRateCache>>,
    /// The driver's rate memo for this policy, carried between months by the
    /// block for every family it steps on the driver (`spec/ul-driver` D-5).
    /// Not serialized: a fresh memo is already correct.
    #[serde(skip)]
    pub rate_memo: actuarial_math::policy_month::conventions::RateMemo,
}

impl std::fmt::Debug for PolicyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Omit internal-only caches (`annual_qx_cache`, `yearly_extra_cache`)
        // so debug renderings and `valuation_loops_are_pinned` stay invariant
        // to cache layout changes.
        f.debug_struct("PolicyState")
            .field("account_value", &self.account_value)
            .field("bucket_deficit", &self.bucket_deficit)
            .field("cumulative_premiums", &self.cumulative_premiums)
            .field("first_year_premium", &self.first_year_premium)
            .field("tax_basis", &self.tax_basis)
            .field("death_benefit", &self.death_benefit)
            .field("surrender_value", &self.surrender_value)
            .field("inforce", &self.inforce)
            .field("policy_month", &self.policy_month)
            .field("attained_age_months", &self.attained_age_months)
            .field("buckets", &self.buckets)
            .field("nlg_active", &self.nlg_active)
            .field("nlg_ever_failed", &self.nlg_ever_failed)
            .field("nlg_accumulated_value", &self.nlg_accumulated_value)
            .field("shadow_account_states", &self.shadow_account_states)
            .field("cg_bucket_state", &self.cg_bucket_state)
            .field("basic_nlg", &self.basic_nlg)
            .field("loan_state", &self.loan_state)
            .field("withdrawal_state", &self.withdrawal_state)
            .field("tax_qualification_state", &self.tax_qualification_state)
            .field("issue_year", &self.issue_year)
            .field("mortality_rate_cache", &self.mortality_rate_cache)
            .field("lapse_rate_cache", &self.lapse_rate_cache)
            .field("rate_cache_policy_year", &self.rate_cache_policy_year)
            .field("rate_memo", &self.rate_memo)
            .finish()
    }
}

fn default_true() -> bool {
    true
}

impl PolicyState {
    /// Create a new policy state with initial account value
    pub fn new(account_value: f64) -> Self {
        Self {
            account_value,
            inforce: 1.0,
            ..Default::default()
        }
    }

    /// Create a new policy state with full initialization.
    ///
    /// `policy_month` is set to 1 (issue month, 1-based) to match `new_ul` and
    /// `with_buckets`. The derived `Default` would leave it at 0, which the ALM
    /// orchestrator's setup path (`alm_setup.rs`) used to inherit — producing a
    /// 0-based march for plain UL inconsistent with IUL and the standalone path.
    /// Other `..Default` fields (`cumulative_premiums`, `tax_basis`,
    /// `nlg_accumulated_value` = 0) are intentional for inforce carry-in:
    /// prospective trackers start at zero so the first month's premium is not
    /// double-counted (see `alm_setup.rs`).
    pub fn with_details(account_value: f64, death_benefit: f64, issue_age: u32) -> Self {
        Self {
            account_value,
            death_benefit,
            inforce: 1.0,
            policy_month: 1,
            attained_age_months: issue_age * 12,
            ..Default::default()
        }
    }

    /// Create initial state from a UL product
    pub fn from_ul_product(product: &UniversalLifeProduct, initial_premium: f64) -> Self {
        Self::from_ul_product_with_face(product, initial_premium, product.face_amount)
    }

    /// Create initial state from a UL product using an explicit per-policy face amount
    /// (preserves IUL `BucketedAccountValue` initialization without cloning `product`).
    pub fn from_ul_product_with_face(
        product: &UniversalLifeProduct,
        initial_premium: f64,
        face_amount: f64,
    ) -> Self {
        // spec/iul-indexed-crediting FR-2: an IUL product opens on the ladder.
        if let Some(ic) = product.indexed_crediting.as_ref() {
            return Self::with_buckets(
                initial_premium,
                face_amount,
                product.issue_age,
                fund_bucket::BucketedAccountValue::for_product(
                    ic.holding_rate_annual,
                    ic.charge_strategy.clone(),
                    &ic.strategies,
                    initial_premium,
                ),
            );
        }
        Self::new_ul(initial_premium, face_amount, product.issue_age)
    }

    /// Create initial UL state with explicit parameters (no product clone needed).
    pub fn new_ul(initial_premium: f64, face_amount: f64, issue_age: u32) -> Self {
        Self {
            account_value: initial_premium,
            bucket_deficit: 0.0,
            cumulative_premiums: initial_premium,
            first_year_premium: 0.0,
            tax_basis: initial_premium,
            death_benefit: face_amount,
            surrender_value: 0.0,
            inforce: 1.0,
            policy_month: 1,
            attained_age_months: issue_age * 12,
            buckets: None,
            nlg_active: false,
            nlg_ever_failed: false,
            nlg_accumulated_value: initial_premium,
            shadow_account_states: Vec::new(),
            cg_bucket_state: None,
            basic_nlg: None,
            loan_state: None,
            withdrawal_state: None,
            tax_qualification_state: None,
            issue_year: None,
            annual_qx_cache: 0.0,
            mortality_rate_cache: 0.0,
            lapse_rate_cache: 0.0,
            rate_cache_policy_year: 0,
            yearly_extra_cache: None,
            rate_memo: Default::default(),
        }
    }

    /// Whether a guarantee keeps the policy in force on a negative account
    /// value: the enhanced guarantee, or the basic Minimum Monthly Premium
    /// guarantee. The one predicate every negative-AV termination reads.
    pub fn lapse_protected(&self) -> bool {
        self.nlg_active
            || self
                .basic_nlg
                .as_ref()
                .is_some_and(|b| b.protects(self.loan_owed()))
    }

    /// Whether this policy carries a no-lapse guarantee: a basic one with a
    /// known Minimum Monthly Premium, or the product's enhanced one. Such a
    /// policy's valuation-date reserve projections pay the recipe's
    /// `guaranteed_policy_premium`; any other pays its planned premium.
    pub fn carries_no_lapse_guarantee(
        &self,
        nlg: Option<&super::nlg::NoLapseGuaranteeSpec>,
    ) -> bool {
        self.basic_nlg.is_some() || nlg.is_some_and(|n| n.enabled)
    }

    /// Engage the product's enhanced no-lapse guarantee on this state: the
    /// guarantee starts in force, and each shadow account and the CG bucket
    /// system open at the accumulated premium value. No-op when the product
    /// has none or it is disabled. Every march — the engine's own loops and
    /// the ALM setup — engages through here, so they cannot diverge.
    pub fn engage_enhanced_nlg(&mut self, nlg: Option<&super::nlg::NoLapseGuaranteeSpec>) {
        let Some(nlg) = nlg.filter(|n| n.enabled) else {
            return;
        };
        self.enable_nlg();
        self.shadow_account_states = nlg
            .shadow_accounts
            .iter()
            .map(|_| ShadowAccountState {
                account_value: self.nlg_accumulated_value,
                consecutive_negative_months: 0,
                passing: true,
            })
            .collect();
        if nlg.cg_buckets.is_some() {
            self.cg_bucket_state = Some(CgBucketState {
                cg1: self.nlg_accumulated_value,
                cg2: 0.0,
                cg3: 0.0,
                negative_at_last_anniversary: false,
            });
        }
    }

    /// Enable NLG on this policy state (called when product has NLG enabled).
    pub fn enable_nlg(&mut self) {
        self.nlg_active = true;
    }

    /// Create initial state with bucketed account value.
    ///
    /// Works for any UL product that uses fund buckets — IUL (index segments),
    /// VUL (sub-account allocations), or traditional UL with vintage-based
    /// new money rate buckets.
    pub fn with_buckets(
        initial_premium: f64,
        face_amount: f64,
        issue_age: u32,
        bucketed_av: fund_bucket::BucketedAccountValue,
    ) -> Self {
        let total = bucketed_av.total_value();
        Self {
            account_value: total,
            bucket_deficit: 0.0,
            cumulative_premiums: initial_premium,
            first_year_premium: 0.0,
            tax_basis: initial_premium,
            death_benefit: face_amount,
            surrender_value: 0.0,
            inforce: 1.0,
            policy_month: 1,
            attained_age_months: issue_age * 12,
            buckets: Some(bucketed_av),
            nlg_active: false,
            nlg_ever_failed: false,
            nlg_accumulated_value: initial_premium,
            shadow_account_states: Vec::new(),
            cg_bucket_state: None,
            basic_nlg: None,
            loan_state: None,
            withdrawal_state: None,
            tax_qualification_state: None,
            issue_year: None,
            annual_qx_cache: 0.0,
            mortality_rate_cache: 0.0,
            lapse_rate_cache: 0.0,
            rate_cache_policy_year: 0,
            yearly_extra_cache: None,
            rate_memo: Default::default(),
        }
    }

    /// Sync `account_value` from the bucketed total. No-op when `buckets` is `None`.
    pub fn sync_from_buckets(&mut self) {
        if let Some(ref buckets) = self.buckets {
            self.account_value = buckets.total_value() - self.bucket_deficit;
        }
    }

    /// Create a snapshot of the current state for inner loop projection.
    ///
    /// Resets `inforce` to 1.0 because inner loops project a single policy
    /// (not a pool), and resets `policy_month` to 1 so that the inner loop
    /// starts a fresh projection from the current financial state.
    pub fn for_inner_loop(&self) -> Self {
        Self {
            account_value: self.account_value,
            bucket_deficit: self.bucket_deficit,
            cumulative_premiums: self.cumulative_premiums,
            first_year_premium: 0.0,
            tax_basis: self.tax_basis,
            death_benefit: self.death_benefit,
            surrender_value: self.surrender_value,
            inforce: 1.0,
            policy_month: self.policy_month,
            attained_age_months: self.attained_age_months,
            buckets: self.buckets.as_ref().map(|b| b.for_inner_loop()),
            nlg_active: self.nlg_active,
            nlg_ever_failed: self.nlg_ever_failed,
            nlg_accumulated_value: self.nlg_accumulated_value,
            shadow_account_states: self.shadow_account_states.clone(),
            cg_bucket_state: self.cg_bucket_state.clone(),
            // Reserves honour no-lapse guarantees (actuary, 2026-09-29): the
            // basic guarantee's test state carries into the projection like
            // the enhanced one above.
            basic_nlg: self.basic_nlg.clone(),
            loan_state: self.loan_state.clone(),
            withdrawal_state: self.withdrawal_state.clone(),
            tax_qualification_state: self.tax_qualification_state.clone(),
            issue_year: self.issue_year,
            // Inner loop is a fresh projection over a snapshot — start
            // with empty rate cache (the inner loop's first cycle will
            // populate it). Don't carry the parent's cache: the inner
            // loop typically uses different assumptions (alt-min,
            // prescribed) and the same policy_year would produce
            // different monthly rates.
            annual_qx_cache: 0.0,
            mortality_rate_cache: 0.0,
            lapse_rate_cache: 0.0,
            rate_cache_policy_year: 0,
            yearly_extra_cache: None,
            rate_memo: Default::default(),
        }
    }

    /// Generate a serializable state snapshot for checkpointing and persistence.
    ///
    /// Captures the minimal state needed to restart a projection from this month
    /// or answer point-in-time queries.
    pub fn snapshot(&self) -> super::output::PeriodSnapshot {
        use super::output::{BucketSnapshotEntry, PeriodSnapshot};

        let (loan_balance, loaned_av) = self
            .loan_state
            .as_ref()
            .map(|ls| (ls.loan_balance, ls.loaned_av))
            .unwrap_or((0.0, 0.0));

        let (tq_qualifies, tq_glp) = self
            .tax_qualification_state
            .as_ref()
            .map(|tq| (tq.qualifies, tq.cumulative_glp_limit))
            .unwrap_or((true, 0.0));

        let bucket_values = self
            .buckets
            .as_ref()
            .map(|bav| {
                bav.buckets()
                    .iter()
                    .map(|b| BucketSnapshotEntry {
                        bucket_id: b.bucket_id().to_string(),
                        kind: format!("{:?}", b.kind()),
                        value: b.value(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        PeriodSnapshot {
            policy_month: self.policy_month,
            attained_age_months: self.attained_age_months,
            account_value: self.account_value,
            cumulative_premiums: self.cumulative_premiums,
            tax_basis: self.tax_basis,
            death_benefit: self.death_benefit,
            surrender_value: self.surrender_value,
            inforce: self.inforce,
            loan_balance,
            loaned_av,
            nlg_active: self.nlg_active,
            nlg_ever_failed: self.nlg_ever_failed,
            nlg_accumulated_value: self.nlg_accumulated_value,
            tax_7702_qualifies: tq_qualifies,
            tax_7702_cumulative_glp: tq_glp,
            bucket_values,
            issue_year: self.issue_year,
        }
    }

    /// Is the policy still on the books?
    ///
    /// `inforce` is **survivorship** on the ALM path — a fraction that decays
    /// as the decrements run — and 1 or 0 on the standalone and inner-loop
    /// paths. The test is therefore a floating-point floor and nothing more.
    ///
    /// It was `> 0.5` until 2026-09-17, written as a tolerance for the flag
    /// case and left to act as a business rule on the survivorship case: a
    /// policy was dropped the month half its lives had gone, silently, with
    /// nothing paid and nothing released. On the medium run that understated
    /// the account value at month 360 by 42% and death claims over the run by
    /// 44% (`spec/inforce-threshold`). The two chassis written since — fixed
    /// and deferred-annuity — both use this floor already.
    pub fn is_inforce(&self) -> bool {
        self.inforce >= INFORCE_FLOOR
    }

    /// Apply a premium payment
    pub fn apply_premium(&mut self, premium: f64) {
        self.account_value += premium;
        self.cumulative_premiums += premium;
        self.tax_basis += premium;
    }

    /// Deduct a charge from account value.
    ///
    /// AV is allowed to go negative. Returns the full charge amount.
    /// The recognizable income is capped at the pre-charge AV (charges that
    /// push AV below zero cannot be recorded as income).
    pub fn deduct_charge(&mut self, charge: f64) -> f64 {
        self.account_value -= charge;
        charge
    }

    /// Credit interest to account value.
    ///
    /// Interest is floored at zero: negative AV does not generate negative
    /// interest. Most UL contracts guarantee a minimum credited rate of zero.
    pub fn credit_interest(&mut self, rate: f64) {
        let interest = (self.account_value * rate).max(0.0);
        self.account_value += interest;
    }

    /// What the policyholder owes on the loan, per policy, accrued interest
    /// included (`LoanState::owed`); zero without a loan.
    pub fn loan_owed(&self) -> f64 {
        self.loan_state.as_ref().map_or(0.0, LoanState::owed)
    }

    /// The account value as every calculation but the roll-forward sees it:
    /// floored at zero (actuary, 2026-09-29). The state keeps the true
    /// negative value, matching the admin system, but a negative value is
    /// only the roll-forward's business — a death benefit, charge, expense,
    /// loan, reserve or ledger total built on it would manufacture value that
    /// is not there.
    pub fn fund(&self) -> f64 {
        self.account_value.max(0.0)
    }

    /// Advance to the next month
    pub fn advance_month(&mut self) {
        self.policy_month += 1;
        self.attained_age_months += 1;
    }

    /// Calculate current death benefit based on option
    pub fn calculate_death_benefit(
        &self,
        db_option: DeathBenefitOption,
        face_amount: f64,
        corridor_factors: &[f64],
    ) -> f64 {
        let attained_age = self.attained_age_years() as usize;
        let corridor_factor = corridor_factors
            .get(attained_age)
            .copied()
            .unwrap_or(*corridor_factors.last().unwrap_or(&1.0));
        db_option.calculate_death_benefit(
            face_amount,
            self.account_value,
            self.cumulative_premiums,
            corridor_factor,
        )
    }

    /// Get policy year from policy month
    pub fn policy_year(&self) -> u32 {
        if self.policy_month == 0 {
            1
        } else {
            self.policy_month.div_ceil(12)
        }
    }

    /// Get attained age in years
    pub fn attained_age_years(&self) -> u32 {
        self.attained_age_months / 12
    }
}

/// `spec/inforce-threshold` FR-1: the in-force test is a floating-point floor,
/// not a business rule about half a life.
#[cfg(test)]
mod inforce_floor_tests {
    use super::*;

    /// Acceptance 1. The numbers either side of the old threshold are the
    /// point: a policy with four tenths of its lives left is in force, and
    /// was not.
    #[test]
    fn survivorship_is_in_force_all_the_way_down() {
        let mut state = PolicyState::with_details(1_000.0, 100_000.0, 45);

        for inforce in [1.0, 0.9, 0.5000001, 0.5, 0.4, 0.01, 1e-6, INFORCE_FLOOR] {
            state.inforce = inforce;
            assert!(
                state.is_inforce(),
                "{inforce} of a life is still a life on the books"
            );
        }

        // Only nothing is nothing.
        for inforce in [0.0, 1e-13, -1.0] {
            state.inforce = inforce;
            assert!(!state.is_inforce(), "{inforce} is off the books");
        }
    }

    /// Acceptance 7, the half that lives here: on the paths where in force is
    /// a flag rather than survivorship — a standalone projection, an inner
    /// loop — the floor answers exactly as the old threshold did, which is why
    /// changing it moved none of those tests.
    #[test]
    fn the_flag_paths_are_unchanged() {
        let mut state = PolicyState::with_details(1_000.0, 100_000.0, 45);
        state.inforce = 1.0;
        assert!(state.is_inforce());
        state.inforce = 0.0;
        assert!(!state.is_inforce());
    }
}
