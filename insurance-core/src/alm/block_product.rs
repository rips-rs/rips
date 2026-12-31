//! What a block holds: a product, which is a UL product or a fixed one.
//!
//! The block path used to name `UniversalLifeProduct` everywhere a product was
//! meant, which is why term and whole life could not be projected at all
//! (issue #133). This enum is the product as the block sees it. The block
//! matches on it in a handful of places — whether the product credits
//! interest, how one month is stepped — and takes the UL arm where UL
//! mechanics are actually invoked: COI tables, no-lapse guarantees, §7702,
//! separate-account returns, the inner-loop reserve walk. A fixed product
//! never reaches those, because it has none of them.
//!
//! An enum rather than a trait object because the UL-only sites need the
//! concrete type, and two arms let the compiler list every site that has to
//! decide (spec `fixed-products-in-blocks` D-3).

use std::collections::HashMap;

use actuarial_math::annuity::{DeferredAnnuitySpec, DeferredAnnuityTemplate};
use actuarial_math::fixed::{
    FixedProductRef, FixedProductSpec, FixedProductTemplate, NetLevelReserves,
};
use actuarial_math::policy_month::MonthStep;
use actuarial_math::policy_month::deferred_annuity::DeferredAnnuityFlows;
use actuarial_math::policy_month::iswl::{IswlFlows, IswlSpec, IswlSpecRef};
use actuarial_math::policy_month::iswl_template::{IswlCell, IswlTemplate};
use actuarial_math::policy_month::par_wl::{
    Election, ParWlCell, ParWlFlows, ParWlSpec, ParWlSpecRef,
};
use actuarial_math::policy_month::par_wl_template::ParWlTemplate;
use flexible_engine::{MonthlyPeriod, UniversalLifeProduct};

/// A fixed product as one affinity group holds it: the declared template plus
/// the group's issue age and demographic cell. Face and premium are per
/// policy and arrive through `PolicyOverrides`.
#[derive(Debug, Clone)]
pub struct FixedBlockProduct {
    /// The mapping code, which for a fixed product is also its inforce
    /// `product_id` — the three names UL carries collapse to one (D-6).
    pub product_code: String,
    pub issue_age: u32,
    pub template: FixedProductTemplate,
    /// `Gender` / `Risk_Class`, for categorical mortality resolution — the
    /// same map a built UL product carries.
    pub characteristics: HashMap<String, String>,
    /// The share of the loan value a loaned policy borrows, from the
    /// `best_estimate` bundle's `[behavior.loans] utilization`
    /// (`spec/policy-loans` REQ-504); 0.0 when it states none.
    pub loan_utilization: f64,
}

impl FixedBlockProduct {
    /// A fixed product has no TOML `default_premium_mode`. Annual, because
    /// that is the annual engine's convention and the one the equivalence
    /// tests hold against; a policy's own mode on the inforce row overrides
    /// it as it does for UL.
    pub const DEFAULT_PREMIUM_MODE: u32 = 1;

    pub fn spec_for(
        &self,
        face_amount: f64,
        annual_premium: f64,
        issue_year: Option<u32>,
    ) -> FixedProductSpec {
        self.template.spec_for(
            &self.product_code,
            self.issue_age,
            face_amount,
            annual_premium,
            issue_year,
        )
    }

    #[inline]
    pub fn spec_ref_for(
        &self,
        face_amount: f64,
        annual_premium: f64,
        issue_year: Option<u32>,
    ) -> FixedProductRef<'_> {
        self.template.spec_ref_for(
            &self.product_code,
            self.issue_age,
            face_amount,
            annual_premium,
            issue_year,
        )
    }
}

/// An ISWL product as one affinity group holds it (`spec/iswl` D-7): the
/// declared template, the cell's rates resolved once (D-5), the issue age and
/// the demographic cell. Face, premium and the offset election are per
/// policy.
#[derive(Debug, Clone)]
pub struct IswlBlockProduct {
    pub product_code: String,
    pub issue_age: u32,
    pub template: IswlTemplate,
    pub cell: IswlCell,
    pub characteristics: HashMap<String, String>,
    /// The share of the loan value a loaned policy borrows, from the
    /// `best_estimate` bundle's `[behavior.loans] utilization`
    /// (`spec/policy-loans` REQ-504); 0.0 when it states none.
    pub loan_utilization: f64,
}

impl IswlBlockProduct {
    /// Annual, as for the fixed products; the policy's own mode overrides it.
    pub const DEFAULT_PREMIUM_MODE: u32 = 1;

    pub fn spec_for(
        &self,
        face_amount: f64,
        issue_year: Option<u32>,
        offset_elected: bool,
    ) -> IswlSpec {
        self.template.spec_for(
            &self.cell,
            &self.product_code,
            self.issue_age,
            issue_year,
            face_amount,
            offset_elected,
        )
    }

    #[inline]
    pub fn spec_ref_for(
        &self,
        face_amount: f64,
        issue_year: Option<u32>,
        offset_elected: bool,
        guaranteed_rate_monthly: f64,
    ) -> IswlSpecRef<'_> {
        self.template.spec_ref_for(
            &self.cell,
            &self.product_code,
            self.issue_age,
            issue_year,
            face_amount,
            offset_elected,
            guaranteed_rate_monthly,
        )
    }
}

/// A par WL product as one affinity group holds it (`spec/par-wl` D-13):
/// the declared template, the issue age and the demographic cell. Face,
/// premium and the election are per policy; the cell's bases are on its
/// [`ParWlReserveSchedule`], keyed by product key and cohort as ISWL's
/// schedules are, so the dividend and the booked reserve read one object.
#[derive(Debug, Clone)]
pub struct ParWlBlockProduct {
    pub product_code: String,
    pub issue_age: u32,
    pub template: ParWlTemplate,
    pub characteristics: HashMap<String, String>,
    /// The share of the loan value a loaned policy borrows, from the
    /// `best_estimate` bundle's `[behavior.loans] utilization`
    /// (`spec/policy-loans` REQ-504); 0.0 when it states none.
    pub loan_utilization: f64,
}

impl ParWlBlockProduct {
    /// Annual, as for the fixed products; the policy's own mode overrides it.
    pub const DEFAULT_PREMIUM_MODE: u32 = 1;

    pub fn spec_for(
        &self,
        cell: &std::sync::Arc<ParWlCell>,
        face_amount: f64,
        issue_year: Option<u32>,
        election: Election,
        underwriting: Option<std::sync::Arc<actuarial_math::mortality::UnderwritingAdjustments>>,
    ) -> ParWlSpec {
        self.template.spec_for(
            cell,
            &self.product_code,
            self.issue_age,
            issue_year,
            face_amount,
            election,
            underwriting,
        )
    }

    #[inline]
    pub fn spec_ref_for<'a>(
        &'a self,
        cell: &'a ParWlCell,
        face_amount: f64,
        issue_year: Option<u32>,
        election: Election,
        underwriting: Option<&'a actuarial_math::mortality::UnderwritingAdjustments>,
    ) -> ParWlSpecRef<'a> {
        self.template.spec_ref_for(
            cell,
            &self.product_code,
            self.issue_age,
            issue_year,
            face_amount,
            election,
            underwriting,
        )
    }
}

/// The product a block holds.
///
/// The UL arm is several hundred bytes and the fixed arm is not. Every
/// `BlockProduct` lives behind an `Arc` in the product map and is read per
/// policy-month, so boxing the UL arm would add a pointer chase on the hot
/// path to save memory that is not being spent: there is one product per
/// affinity group, not per policy.
/// A deferred annuity as one affinity group holds it (`spec/variable-annuity`
/// D-3, `spec/fixed-annuity` D-7): the declared template, variable or fixed,
/// plus the group's issue age and demographic cell. The consideration is per
/// policy and arrives through `PolicyOverrides.annual_premium`; a VA's
/// allocation is per policy and rides on `PolicyStateEntry.vul_returns`.
#[derive(Debug, Clone)]
pub struct DeferredAnnuityBlockProduct {
    /// The mapping code, which is also the inforce `product_id`.
    pub product_code: String,
    pub issue_age: u32,
    pub template: DeferredAnnuityTemplate,
    pub characteristics: HashMap<String, String>,
    /// Pre-built `DeferredAnnuitySpec` for this affinity cell's fixed
    /// `(template, issue_age)`, avoiding per-policy-month `String` and `Vec`
    /// clones on the ALM hot path.
    cached_spec: DeferredAnnuitySpec,
}

impl DeferredAnnuityBlockProduct {
    /// The consideration is single: one payment, at issue.
    pub const PREMIUM_MODE: u32 = 1;

    pub fn new(
        product_code: String,
        issue_age: u32,
        template: DeferredAnnuityTemplate,
        characteristics: HashMap<String, String>,
    ) -> Self {
        let cached_spec = template.spec_for(issue_age);
        Self {
            product_code,
            issue_age,
            template,
            characteristics,
            cached_spec,
        }
    }

    #[inline]
    pub fn spec(&self) -> &DeferredAnnuitySpec {
        &self.cached_spec
    }
}

/// The basis name a variable annuity's liability is reported under
/// (`spec/variable-annuity` FR-6): the account value, not a reserve.
pub const ACCOUNT_VALUE_BASIS: &str = "account_value";

#[derive(Debug, Clone)]
pub enum BlockProduct {
    UniversalLife(UniversalLifeProduct),
    Fixed(FixedBlockProduct),
    /// A variable annuity on the deferred chassis (`spec/variable-annuity`).
    DeferredAnnuity(DeferredAnnuityBlockProduct),
    /// Excess-interest ISWL on the policy-month driver (`spec/iswl`).
    Iswl(IswlBlockProduct),
    /// Participating whole life on the policy-month driver (`spec/par-wl`).
    ParWl(ParWlBlockProduct),
}

impl From<UniversalLifeProduct> for BlockProduct {
    fn from(p: UniversalLifeProduct) -> Self {
        Self::UniversalLife(p)
    }
}

impl BlockProduct {
    /// The UL arm, for the sites that invoke UL mechanics. `None` means the
    /// site is not reached for this product, not that something is missing.
    pub fn as_universal_life(&self) -> Option<&UniversalLifeProduct> {
        match self {
            Self::UniversalLife(p) => Some(p),
            Self::Fixed(_) | Self::DeferredAnnuity(_) | Self::Iswl(_) | Self::ParWl(_) => None,
        }
    }

    /// The variable-annuity arm.
    pub fn as_deferred_annuity(&self) -> Option<&DeferredAnnuityBlockProduct> {
        match self {
            Self::DeferredAnnuity(v) => Some(v),
            Self::UniversalLife(_) | Self::Fixed(_) | Self::Iswl(_) | Self::ParWl(_) => None,
        }
    }

    /// Whether the block's credited-rate phase applies. A fixed product has
    /// no account value to credit, so it is not asked for a strategy and
    /// carries no rate (REQ-302). A variable annuity's growth is the fund's,
    /// not the general account's, so it takes no rate either (FR-3). ISWL's
    /// side fund is credited the general account's current rate, through the
    /// product's strategy as UL's is (`spec/iswl` REQ-305, O-2). Par WL's
    /// deposits take the block's earned rate less a spread, set once a
    /// calendar year (`spec/par-wl` D-10), not a strategy's rate. A deferred
    /// annuity answers from its declared crediting (`spec/fixed-annuity`
    /// D-7): a fixed annuity's declared rate renews at the strategy's rate
    /// after its guarantee period, and a VA's separate account takes none.
    pub fn credits_interest(&self) -> bool {
        match self {
            Self::UniversalLife(_) | Self::Iswl(_) => true,
            Self::DeferredAnnuity(d) => d.template.is_declared(),
            Self::Fixed(_) | Self::ParWl(_) => false,
        }
    }

    pub fn characteristics(&self) -> &HashMap<String, String> {
        match self {
            Self::UniversalLife(p) => &p.characteristics,
            Self::Fixed(f) => &f.characteristics,
            Self::DeferredAnnuity(v) => &v.characteristics,
            Self::Iswl(i) => &i.characteristics,
            Self::ParWl(p) => &p.characteristics,
        }
    }

    /// The block's loan utilization (`spec/policy-loans` REQ-504) on a
    /// whole-life family; any other product has no whole-life loan and is
    /// returned as it is.
    pub fn with_loan_utilization(mut self, utilization: f64) -> Self {
        match &mut self {
            Self::Fixed(p) => p.loan_utilization = utilization,
            Self::Iswl(p) => p.loan_utilization = utilization,
            Self::ParWl(p) => p.loan_utilization = utilization,
            Self::UniversalLife(_) | Self::DeferredAnnuity(_) => {}
        }
        self
    }

    /// Payments per year when the policy states none.
    pub fn premium_mode(&self) -> u32 {
        match self {
            Self::UniversalLife(p) => p.premium_mode,
            Self::Fixed(_) => FixedBlockProduct::DEFAULT_PREMIUM_MODE,
            Self::DeferredAnnuity(_) => DeferredAnnuityBlockProduct::PREMIUM_MODE,
            Self::Iswl(_) => IswlBlockProduct::DEFAULT_PREMIUM_MODE,
            Self::ParWl(_) => ParWlBlockProduct::DEFAULT_PREMIUM_MODE,
        }
    }
}

/// The variable annuities' liability across a set of policies: `Σ AV ×
/// in force` under [`ACCOUNT_VALUE_BASIS`] (`spec/variable-annuity` FR-6).
/// Read from each policy's state, so it serves the opening row and every
/// marched month alike; a policy of another product adds nothing.
pub fn accumulate_account_value_liability(
    products: &HashMap<String, std::sync::Arc<BlockProduct>>,
    policies: &[crate::alm::types::PolicyStateEntry],
    total: &mut HashMap<String, f64>,
) {
    if !products.values().any(|p| p.as_deferred_annuity().is_some()) {
        return;
    }
    let mut sum = 0.0;
    for entry in policies {
        if !entry.state.is_inforce() {
            continue;
        }
        if !products
            .get(&entry.product_key)
            .is_some_and(|p| p.as_deferred_annuity().is_some())
        {
            continue;
        }
        let liability = entry.state.fund() * entry.state.inforce;
        if liability != 0.0 {
            sum += liability;
        }
    }
    if sum != 0.0 {
        if let Some(slot) = total.get_mut(ACCOUNT_VALUE_BASIS) {
            *slot += sum;
        } else {
            total.insert(ACCOUNT_VALUE_BASIS.to_string(), sum);
        }
    }
}

/// One variable-annuity month as a `MonthlyPeriod` (`spec/variable-annuity`
/// D-3): the consideration as premium, the signed fund growth as interest
/// credited, the contract charges and GMDB fee as expense charges, the
/// withdrawal and its charge, the benefits, and the account value released
/// on death and surrender (gross, as the UL cycle reports it). Every UL-only
/// field is zero, a value not an absence.
pub fn deferred_annuity_monthly_period(step: &MonthStep<DeferredAnnuityFlows>) -> MonthlyPeriod {
    let va = &step.contract;
    let (deaths, lapses) = step.realized_deaths_and_lapses();
    MonthlyPeriod {
        month: step.policy_month,
        bom_inforce: step.bom_inforce,
        bom_account_value: va.bom_account_value,
        premium: step.premium,
        interest_credited: va.fund_growth,
        // M&E and administration only. The GMDB rider fee is charged on the
        // death-benefit base, not on the account value, and posts to the
        // rider-fee account under its own item (spec/glwb-rider FR-7).
        expense_charges: va.contract_charges,
        gmdb_fee: va.gmdb_fee,
        glwb_fee: va.glwb_fee,
        glwb_payment: va.glwb_payment,
        gmab_fee: va.gmab_fee,
        gmmb_fee: va.gmmb_fee,
        gmib_fee: va.gmib_fee,
        gmab_topup: va.gmab_topup,
        gmib_payment: va.gmib_payment,
        withdrawal_amount: va.withdrawal,
        withdrawal_surrender_charge: va.withdrawal_surrender_charge,
        death_benefit: step.death_benefit,
        death_claims: step.death_claims,
        av_released_at_death: deaths * va.eom_account_value.max(0.0),
        surrender_value: step.surrender_value,
        surrender_benefits: step.surrender_benefits,
        // A fixed annuity whose withdrawals empty the account while its MGSV
        // is above zero is paid the floor and retired (`spec/fixed-annuity`
        // DQ-2). The account is empty, so nothing is released with it. Zero
        // for a VA.
        maturity_benefit: step.maturity_benefit,
        av_released_at_lapse: lapses * va.eom_account_value.max(0.0),
        av_released_at_maturity: va.av_released_at_maturity,
        // On a `GmibSettlement::LifeAnnuityStream` annuitization month, survivors
        // stay in force (`eom_inforce > 0`) after releasing their AV into the
        // life-annuity payout stream, so closing AV is 0 while death/lapse
        // releases above still read pre-annuitization `va.eom_account_value`.
        eom_account_value: if va.av_released_at_maturity > 0.0 && step.eom_inforce > 0.0 {
            0.0
        } else {
            va.eom_account_value
        },
        eom_inforce: step.eom_inforce,
        mortality_rate: step.mortality_rate,
        lapse_rate: step.lapse_rate,
        realized_decrement: step.realized_decrement,
        // Not §7702-tested. `MonthlyPeriod::default()` says false, which the
        // block reads as a failed test (`record_per_policy_diagnostics`).
        tax_7702_qualifies: true,
        ..Default::default()
    }
}

/// A fixed product's reserve schedule on one valuation basis, per unit of
/// face, for one affinity cell — the terminal reserves at the end of each
/// policy year, computed once at setup (spec fixed-products-in-blocks DEC-6).
///
/// The block month sits between anniversaries, so the reserve at `k` months
/// past the end of year `t` is the linear interpolation
/// `((12 − k) V_t + k V_{t+1}) / 12` — DEC-6's convention, accepted over a
/// mean-reserve or net-premium-adjusted refinement until this one foots.
#[derive(Debug, Clone, PartialEq)]
pub struct FixedReserveSchedule {
    /// The basis the schedule was computed on, which is also the key it
    /// lands under in `MonthlyBlockResult.total_reserves` — `statutory`.
    pub basis: String,
    pub reserves: NetLevelReserves,
}

impl FixedReserveSchedule {
    /// The reserve per unit of face `months_completed` months after issue.
    /// Zero beyond the schedule: no one is in force there.
    pub fn per_unit_at(&self, months_completed: u32) -> f64 {
        interpolate_terminal(&self.reserves.terminal, months_completed)
    }

    /// A policy's reserve: per unit × face × expected in-force. The state is
    /// read AFTER the month's step, so `policy_month − 1` months are complete.
    pub fn policy_reserve(&self, face_amount: f64, state: &flexible_engine::PolicyState) -> f64 {
        if !state.is_inforce() {
            return 0.0;
        }
        self.per_unit_at(state.policy_month.saturating_sub(1)) * face_amount * state.inforce
    }
}

/// DEC-6's rule: the terminal reserves per unit, linear between
/// anniversaries, zero beyond the schedule.
fn interpolate_terminal(terminal: &[f64], months_completed: u32) -> f64 {
    let t = (months_completed / 12) as usize;
    let k = (months_completed % 12) as f64;
    let v_t = terminal.get(t).copied().unwrap_or(0.0);
    let v_next = terminal.get(t + 1).copied().unwrap_or(0.0);
    ((12.0 - k) * v_t + k * v_next) / 12.0
}

/// An ISWL product's statutory reserve schedule for one affinity cell
/// (`spec/iswl` D-9): the whole-life CRVM terminal reserves per unit of face,
/// with r = 1, and the GCV factors its floor reads. Kept apart from
/// [`FixedReserveSchedule`], whose `policy_reserve` reads only the policy
/// state and so cannot see the fund.
#[derive(Debug, Clone, PartialEq)]
pub struct IswlReserveSchedule {
    /// The basis it was computed on and lands under — `statutory`.
    pub basis: String,
    /// CRVM terminal reserves per unit of face, index = completed years.
    pub crvm_terminal: Vec<f64>,
    /// The product's GCV per unit of face by policy year.
    pub cash_value_factors: Vec<f64>,
}

/// One ISWL policy's statutory reserve, read after the month's step:
/// `max(CRVM per unit × face, max(GCV, fund)) × in force` (REQ-401,
/// REQ-402). The CRVM term interpolates as the fixed products' does; the
/// GCV and the fund are those of the last completed month. The one function
/// every read site calls, so the period and the block totals agree (D-9).
pub fn iswl_policy_reserve(
    schedule: &IswlReserveSchedule,
    entry: &crate::alm::types::PolicyStateEntry,
) -> f64 {
    let state = &entry.state;
    if !state.is_inforce() {
        return 0.0;
    }
    let fund = match &entry.contract {
        crate::alm::types::ContractState::Iswl { fund, .. } => fund.value,
        crate::alm::types::ContractState::None
        | crate::alm::types::ContractState::ParWl { .. }
        | crate::alm::types::ContractState::WholeLife { .. }
        | crate::alm::types::ContractState::DeferredAnnuity { .. } => 0.0,
    };
    let face = entry.overrides.face_amount;
    let completed = state.policy_month.saturating_sub(1);
    let gcv = iswl_guaranteed_cash_value(schedule, entry);
    let crvm = interpolate_terminal(&schedule.crvm_terminal, completed) * face;
    crvm.max(gcv.max(fund)) * state.inforce
}

/// The guaranteed cash value of one ISWL policy, per policy (not weighted by
/// inforce), at the point `iswl_policy_reserve` reads it.
pub fn iswl_guaranteed_cash_value(
    schedule: &IswlReserveSchedule,
    entry: &crate::alm::types::PolicyStateEntry,
) -> f64 {
    let completed = entry.state.policy_month.saturating_sub(1);
    let year = completed.saturating_sub(1) / 12 + 1;
    actuarial_math::policy_month::schedule::cash_value(
        entry.overrides.face_amount,
        Some(&schedule.cash_value_factors),
        year,
    )
}

/// ISWL's guaranteed cash value in force across a set of policies, weighted
/// by inforce: the opening row's `total_guaranteed_cash_value`.
pub fn iswl_guaranteed_cash_value_in_force(
    schedules: &HashMap<String, std::sync::Arc<IswlReserveSchedule>>,
    policies: &[crate::alm::types::PolicyStateEntry],
) -> f64 {
    if schedules.is_empty() {
        return 0.0;
    }
    let has_cohort_keys = schedules_have_cohort_keys(schedules);
    policies
        .iter()
        .filter(|e| e.state.is_inforce())
        .filter_map(|e| {
            fixed_reserve_for_checked(schedules, e, has_cohort_keys)
                .map(|s| iswl_guaranteed_cash_value(s, e) * e.state.inforce)
        })
        .sum()
}

/// ISWL's reserves across a set of policies, accumulated by basis into
/// `total`: the opening row, every marched month, and asset seeding alike.
pub fn accumulate_iswl_reserves(
    schedules: &HashMap<String, std::sync::Arc<IswlReserveSchedule>>,
    policies: &[crate::alm::types::PolicyStateEntry],
    total: &mut HashMap<String, f64>,
) {
    if schedules.is_empty() {
        return;
    }
    let has_cohort_keys = schedules.keys().any(|k| k.contains('@'));
    for entry in policies {
        let Some(schedule) = fixed_reserve_for_checked(schedules, entry, has_cohort_keys) else {
            continue;
        };
        let reserve = iswl_policy_reserve(schedule, entry);
        if reserve != 0.0 {
            if let Some(slot) = total.get_mut(schedule.basis.as_str()) {
                *slot += reserve;
            } else {
                total.insert(schedule.basis.clone(), reserve);
            }
        }
    }
}

/// Par WL's opening liabilities outside its statutory reserve, in force
/// (`spec/par-wl` T-207 sweep): the two deposits and the dividend earned so
/// far. Asset seeding reads the account value, which a par WL policy does not
/// carry, so without this a par WL block would open short of them.
pub fn par_wl_opening_liabilities(
    schedules: &HashMap<String, std::sync::Arc<ParWlReserveSchedule>>,
    policies: &[crate::alm::types::PolicyStateEntry],
) -> f64 {
    let has_cohort_keys = schedules_have_cohort_keys(schedules);
    policies
        .iter()
        .filter(|e| e.state.is_inforce())
        .map(|e| match &e.contract {
            crate::alm::types::ContractState::ParWl { state, .. } => {
                let deposits =
                    (state.accumulate.value + state.premium_reduction.value) * e.state.inforce;
                let liability = fixed_reserve_for_checked(schedules, e, has_cohort_keys)
                    .map_or(0.0, |s| par_wl_policy_reserve(s, e).dividend_liability);
                deposits + liability
            }
            _ => 0.0,
        })
        .sum()
}

/// Par WL's two block levels the ledger posts (`spec/par-wl` T-301), read
/// from the policies as the opening row and every month find them: the
/// dividend earned so far and the PUA face in force, both weighted by
/// inforce. The flows are left at zero for the caller to add.
pub fn par_wl_block_levels(
    schedules: &HashMap<String, std::sync::Arc<ParWlReserveSchedule>>,
    policies: &[crate::alm::types::PolicyStateEntry],
) -> crate::alm::types::ParWlBlockTotals {
    let mut totals = crate::alm::types::ParWlBlockTotals::default();
    if schedules.is_empty() {
        return totals;
    }
    let has_cohort_keys = schedules.keys().any(|k| k.contains('@'));
    for e in policies.iter().filter(|e| e.state.is_inforce()) {
        let crate::alm::types::ContractState::ParWl { state, .. } = &e.contract else {
            continue;
        };
        totals.pua_face_in_force += state.pua_face * e.state.inforce;
        if let Some(s) = fixed_reserve_for_checked(schedules, e, has_cohort_keys) {
            totals.dividend_liability += par_wl_policy_reserve(s, e).dividend_liability;
        }
    }
    totals
}

/// Par WL's statutory reserves (base, PUA, OYT) across a set of policies,
/// accumulated by basis into `total`, as `accumulate_iswl_reserves`. The
/// dividend liability is not a reserve basis; it is read per policy.
pub fn accumulate_par_wl_reserves(
    schedules: &HashMap<String, std::sync::Arc<ParWlReserveSchedule>>,
    policies: &[crate::alm::types::PolicyStateEntry],
    total: &mut HashMap<String, f64>,
) {
    if schedules.is_empty() {
        return;
    }
    let has_cohort_keys = schedules.keys().any(|k| k.contains('@'));
    for entry in policies {
        let Some(schedule) = fixed_reserve_for_checked(schedules, entry, has_cohort_keys) else {
            continue;
        };
        let reserve = par_wl_policy_reserve(schedule, entry).statutory();
        if reserve != 0.0 {
            if let Some(slot) = total.get_mut(schedule.basis.as_str()) {
                *slot += reserve;
            } else {
                total.insert(schedule.basis.clone(), reserve);
            }
        }
    }
}

/// Fused single-pass computation of Par WL statutory reserves AND block levels
/// (`pua_face_in_force` + `dividend_liability`), avoiding double-calling
/// `fixed_reserve_for` and `par_wl_policy_reserve` on every par WL policy.
pub fn accumulate_par_wl_reserves_and_levels(
    schedules: &HashMap<String, std::sync::Arc<ParWlReserveSchedule>>,
    policies: &[crate::alm::types::PolicyStateEntry],
    total: &mut HashMap<String, f64>,
) -> crate::alm::types::ParWlBlockTotals {
    let mut totals = crate::alm::types::ParWlBlockTotals::default();
    if schedules.is_empty() {
        return totals;
    }
    let has_cohort_keys = schedules.keys().any(|k| k.contains('@'));
    for entry in policies {
        if !entry.state.is_inforce() {
            continue;
        }
        let crate::alm::types::ContractState::ParWl { state, .. } = &entry.contract else {
            continue;
        };
        totals.pua_face_in_force += state.pua_face * entry.state.inforce;
        if let Some(schedule) = fixed_reserve_for_checked(schedules, entry, has_cohort_keys) {
            let pr = par_wl_policy_reserve(schedule, entry);
            totals.dividend_liability += pr.dividend_liability;
            let reserve = pr.statutory();
            if reserve != 0.0 {
                if let Some(slot) = total.get_mut(schedule.basis.as_str()) {
                    *slot += reserve;
                } else {
                    total.insert(schedule.basis.clone(), reserve);
                }
            }
        }
    }
    totals
}

/// The fixed products' reserves across a set of policies, accumulated by
/// basis into `total`. Read from each policy's state — so it serves the
/// opening row, every marched month, and the asset seeding at setup alike —
/// and a policy whose product has no schedule adds nothing.
pub fn accumulate_fixed_reserves(
    schedules: &HashMap<String, std::sync::Arc<FixedReserveSchedule>>,
    policies: &[crate::alm::types::PolicyStateEntry],
    total: &mut HashMap<String, f64>,
) {
    if schedules.is_empty() {
        return;
    }
    let has_cohort_keys = schedules.keys().any(|k| k.contains('@'));
    for entry in policies {
        let Some(schedule) = fixed_reserve_for_checked(schedules, entry, has_cohort_keys) else {
            continue;
        };
        let reserve = schedule.policy_reserve(entry.overrides.face_amount, &entry.state);
        if reserve != 0.0 {
            if let Some(slot) = total.get_mut(schedule.basis.as_str()) {
                *slot += reserve;
            } else {
                total.insert(schedule.basis.clone(), reserve);
            }
        }
    }
}

/// The key a fixed product's reserve schedule is held under.
///
/// One schedule per product cell, except on a basis that declares a
/// generational mortality improvement scale: the rate a duration carries then
/// depends on the calendar year the policy reaches it, so two cohorts of one
/// product no longer share a schedule and the issue year joins the key
/// (`spec/generational-mortality-improvement`, OQ-A).
pub fn fixed_reserve_schedule_key(product_key: &str, issue_year: Option<u32>) -> String {
    match issue_year {
        Some(year) => format!("{product_key}@{year}"),
        None => product_key.to_string(),
    }
}

/// Whether any key in `schedules` carries a cohort suffix (`"{product_key}@{year}"`).
/// Compute once per block-month and pass to [`fixed_reserve_for_checked`] instead
/// of scanning all schedule keys on every policy-month.
#[inline]
pub fn schedules_have_cohort_keys<S>(schedules: &HashMap<String, std::sync::Arc<S>>) -> bool {
    schedules.keys().any(|k| k.contains('@'))
}

/// The schedule that values one policy: its own cohort's when the basis built
/// per-cohort schedules, the product's otherwise. Fixed and ISWL schedules
/// are keyed alike.
pub fn fixed_reserve_for<'a, S>(
    schedules: &'a HashMap<String, std::sync::Arc<S>>,
    entry: &crate::alm::types::PolicyStateEntry,
) -> Option<&'a std::sync::Arc<S>> {
    // Fast path: skip `format!("{product_key}@{year}")` when no cohort keys exist.
    fixed_reserve_for_checked(schedules, entry, schedules_have_cohort_keys(schedules))
}

pub fn fixed_reserve_for_checked<'a, S>(
    schedules: &'a HashMap<String, std::sync::Arc<S>>,
    entry: &crate::alm::types::PolicyStateEntry,
    has_cohort_keys: bool,
) -> Option<&'a std::sync::Arc<S>> {
    if !has_cohort_keys {
        return schedules.get(&entry.product_key);
    }
    use chrono::Datelike;
    let issue_year = entry.issue_date.year().max(0) as u32;
    schedules
        .get(&fixed_reserve_schedule_key(
            &entry.product_key,
            Some(issue_year),
        ))
        .or_else(|| schedules.get(&entry.product_key))
}

/// One fixed month as a `MonthlyPeriod`, which is the shape everything
/// downstream of the policy step reads: the cash-flow aggregator, the item
/// vocabulary, the `first_year_premium` / `renewal_premium` split, the
/// tracestore row and the transaction generator. Every UL-only field is zero
/// — a value, not an absence, so the item totality test still holds and a
/// zero charge sums to zero and posts nothing (D-5).
pub fn fixed_monthly_period(step: &MonthStep<()>) -> MonthlyPeriod {
    MonthlyPeriod {
        month: step.policy_month,
        bom_inforce: step.bom_inforce,
        premium: step.premium,
        death_benefit: step.death_benefit,
        death_claims: step.death_claims,
        surrender_value: step.surrender_value,
        surrender_benefits: step.surrender_benefits,
        maturity_benefit: step.maturity_benefit,
        eom_inforce: step.eom_inforce,
        mortality_rate: step.mortality_rate,
        lapse_rate: step.lapse_rate,
        realized_decrement: step.realized_decrement,
        // Not §7702-tested. `MonthlyPeriod::default()` says false, which the
        // block reads as a failed test (`record_per_policy_diagnostics`).
        tax_7702_qualifies: true,
        ..Default::default()
    }
}

/// A par WL product cell's statutory schedule and dividend bases
/// (`spec/par-wl` D-12): the whole-life CRVM terminals per unit and the GCV
/// factors the base reserve is built from, and the cell the family reads.
/// One per product key and cohort, as ISWL's.
#[derive(Debug, Clone)]
pub struct ParWlReserveSchedule {
    /// The basis it lands under — `statutory`.
    pub basis: String,
    /// CRVM terminal reserves per unit of face, index = completed years.
    pub crvm_terminal: Vec<f64>,
    /// The product's GCV per unit of face by policy year.
    pub cash_value_factors: Vec<f64>,
    /// The dividend's bases; its `base_reserve` is built from the two
    /// vectors above by `base_reserve_per_unit`, so the dividend's `R_t` is
    /// the booked base reserve (T-108).
    pub cell: std::sync::Arc<ParWlCell>,
    /// The dividend bundle's expenses: the expected expense (D-9).
    pub expected_expenses: std::sync::Arc<flexible_engine::assumptions::resolved::ResolvedExpenses>,
}

/// One par WL policy's reserve after its month, in force (`spec/par-wl`
/// D-12). `base + pua + oyt` is the statutory reserve; the dividend
/// liability posts to its own account (REQ-508).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ParWlReserve {
    pub base: f64,
    pub pua: f64,
    pub oyt: f64,
    pub dividend_liability: f64,
}

impl ParWlReserve {
    /// The statutory reserve: base, PUA and OYT.
    pub fn statutory(&self) -> f64 {
        self.base + self.pua + self.oyt
    }
}

/// The par WL reserve of one policy at the point it is read: after its
/// month, or at the opening row before any (`spec/par-wl` D-12, REQ-601 to
/// REQ-603). The one function every read site calls.
/// - **Base:** CRVM per unit interpolated, floored at the GCV, times the face
///   (`base_reserve_per_unit`, the rule ISWL's floor reads).
/// - **PUA:** the PUA face times `A` on the valuation basis, interpolated
///   between terminals as CRVM is.
/// - **OYT:** half the year's cost, `½ × amount × v q`, at the duration it
///   was bought, flat in the year (REQ-254).
/// - **Dividend liability:** the year's dividend earned so far, `m / 12` of
///   it, with m the months of the year completed (REQ-603, Q-9).
pub fn par_wl_policy_reserve(
    schedule: &ParWlReserveSchedule,
    entry: &crate::alm::types::PolicyStateEntry,
) -> ParWlReserve {
    let state = &entry.state;
    let crate::alm::types::ContractState::ParWl { state: par, .. } = &entry.contract else {
        return ParWlReserve::default();
    };
    if !state.is_inforce() {
        return ParWlReserve::default();
    }
    let face = entry.overrides.face_amount;
    let completed = state.policy_month.saturating_sub(1);
    let inforce = state.inforce;
    let base = actuarial_math::policy_month::par_wl::base_reserve_per_unit(
        &schedule.crvm_terminal,
        &schedule.cash_value_factors,
        completed,
    ) * face;
    let pua = par.pua_face * interpolate_terminal(&schedule.cell.valuation.a, completed);
    // The year the last completed month fell in, and its duration.
    let duration = (completed.saturating_sub(1) / 12) as usize;
    let oyt = 0.5
        * par.oyt_amount
        * schedule
            .cell
            .valuation
            .one_year_term(duration)
            .unwrap_or(0.0);
    let months_of_year = if completed == 0 {
        0
    } else {
        (completed - 1) % 12 + 1
    };
    let dividend_liability = par
        .year
        .map_or(0.0, |y| y.total(face) * months_of_year as f64 / 12.0);
    ParWlReserve {
        base: base * inforce,
        pua: pua * inforce,
        oyt: oyt * inforce,
        dividend_liability: dividend_liability * inforce,
    }
}

/// One month's company expense on one basis, split as the period carries it
/// (`spec/par-wl` D-9).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExpenseSplit {
    pub acquisition: f64,
    pub maintenance: f64,
    pub by_category: flexible_engine::CategoryMap,
}

impl ExpenseSplit {
    pub fn total(&self) -> f64 {
        self.acquisition + self.maintenance
    }
}

/// One par WL month's expense on `expenses` (the projection's, for the
/// actual; the dividend bundle's, for the expected). The same public
/// primitives UL's `book_projected_expense` calls, on the same two clocks:
/// policy time for the row model and an `issue`-anchored column, the block
/// clock for a `calendar` one (`ExpenseBooking::AtAlmMonth`). UL's own code
/// is not called or changed (NFR-001).
pub fn par_wl_expense(
    expenses: &flexible_engine::assumptions::resolved::ResolvedExpenses,
    drivers: &flexible_engine::expenses::ExpenseDrivers,
    calendar_month: u32,
) -> Result<ExpenseSplit, String> {
    let issue =
        flexible_engine::expenses::inflation_factor(&expenses.inflation, drivers.policy_month)
            .map_err(|e| e.to_string())?;
    let calendar = flexible_engine::expenses::inflation_factor(&expenses.inflation, calendar_month)
        .map_err(|e| e.to_string())?;
    let mut out = ExpenseSplit::default();
    let factors = flexible_engine::expense_category::InflationFactors { calendar, issue };
    if let Some(schema) = expenses.category_schema()
        && schema.config_len() == expenses.categories.len()
    {
        let mut stack = [0.0_f64; 8];
        let mut heap: Vec<f64>;
        let buf: &mut [f64] = if schema.len() <= stack.len() {
            &mut stack[..schema.len()]
        } else {
            heap = vec![0.0_f64; schema.len()];
            &mut heap
        };
        let mapping = schema.config_to_sorted();
        for (idx, sheet) in expenses.categories.iter().enumerate() {
            let amount = sheet
                .monthly_amount(drivers, &factors)
                .map_err(|e| e.to_string())?;
            buf[mapping[idx]] = amount;
            if sheet.deferrable {
                out.acquisition += amount;
            } else {
                out.maintenance += amount;
            }
        }
        out.by_category = flexible_engine::CategoryMap::from_schema_values(schema, buf);
    } else {
        for sheet in &expenses.categories {
            let amount = sheet
                .monthly_amount(drivers, &factors)
                .map_err(|e| e.to_string())?;
            out.by_category
                .insert(std::sync::Arc::clone(&sheet.name), amount);
            if sheet.deferrable {
                out.acquisition += amount;
            } else {
                out.maintenance += amount;
            }
        }
    }
    Ok(out)
}

/// One par WL month as a `MonthlyPeriod` (`spec/par-wl` D-11).
///
/// - **The deposits** fill the account-value fields, pool-level, as ISWL's
///   fund does: opening on the opening in-force, closing on the closing
///   in-force (zero at maturity, when they are paid out). `deposits_eom` is
///   both deposits per policy after the month.
/// - **What leaves with terminating lives** is `deposit_paid`, cash on top of
///   the claim. It is not `av_released_*`, which for UL and ISWL is a
///   non-cash release the claim already contains.
/// - **The premium the premium-reduction deposit paid** is
///   `premium_from_fund`, so the assets do not receive it as cash.
/// - **The dividends** fill the five items and the detail record; the
///   expected expense and the reserve parts are set by the step after it.
pub fn par_wl_monthly_period(step: &MonthStep<ParWlFlows>, deposits_eom: f64) -> MonthlyPeriod {
    let c = &step.contract;
    let matured = step.maturity_benefit > 0.0;
    let detail = flexible_engine::output::ParWlPeriodDetail {
        dividend_cash_at_anniversary: c.applied.cash,
        dividend_at_death: c.dividend_at_death,
        dividend_at_maturity: c.dividend_at_maturity,
        dividend_to_premium_reduction: c.applied.premium_reduction,
        dividend_to_accumulate: c.applied.accumulate,
        deposit_paid_at_death: c.deposits_released_at_death,
        deposit_paid_at_lapse: c.deposits_released_at_lapse,
        deposit_paid_at_maturity: c.deposits_released_at_maturity,
        pua_face_bought: c.pua_face_bought,
        oyt_bought: c.oyt_bought,
        interest_component: c.paid_components.interest,
        mortality_component: c.paid_components.mortality,
        expense_component: c.paid_components.expense,
        interest_component_floored: c.paid_components_floored.interest,
        mortality_component_floored: c.paid_components_floored.mortality,
        expense_component_floored: c.paid_components_floored.expense,
        scale_interest_rate: c.scale.interest_rate,
        scale_expense_per_unit: c.scale.expense_per_unit,
        pua_face_in_force: c.pua_face,
        pua_cash_value: c.pua_cash_value,
        oyt_in_force: c.oyt_amount,
        ..Default::default()
    };
    MonthlyPeriod {
        month: step.policy_month,
        bom_inforce: step.bom_inforce,
        bom_account_value: c.deposits_bom,
        premium: step.premium,
        premium_from_fund: c.premium_from_deposit,
        guaranteed_cash_value: c.guaranteed_cash_value,
        interest_credited: c.deposit_interest,
        death_benefit: step.death_benefit,
        death_claims: step.death_claims,
        surrender_value: step.surrender_value,
        surrender_benefits: step.surrender_benefits,
        maturity_benefit: step.maturity_benefit,
        eom_account_value: if matured {
            0.0
        } else {
            deposits_eom * step.eom_inforce
        },
        eom_inforce: step.eom_inforce,
        mortality_rate: step.mortality_rate,
        lapse_rate: step.lapse_rate,
        realized_decrement: step.realized_decrement,
        dividend_paid_cash: detail.dividend_cash_at_anniversary
            + detail.dividend_at_death
            + detail.dividend_at_maturity,
        dividend_to_deposit: detail.dividend_to_premium_reduction + detail.dividend_to_accumulate,
        dividend_to_pua: c.applied.pua,
        dividend_to_oyt: c.applied.oyt,
        deposit_paid: detail.deposit_paid_at_death
            + detail.deposit_paid_at_lapse
            + detail.deposit_paid_at_maturity,
        par_wl: Some(Box::new(detail)),
        tax_7702_qualifies: true,
        ..Default::default()
    }
}

/// One ISWL month as a `MonthlyPeriod` (`spec/iswl` D-8). The fund fills
/// the account-value fields UL's does, pool-level as UL's are: the opening
/// fund on the opening in-force, the closing fund (signed, as UL's) on the
/// closing in-force, and the fund released on death and surrender floored at
/// zero. The COI and loads are what was assessed; what a negative fund could
/// not recognize is the shortfall, so `item_amount` posts only the income
/// (REQ-106). `eom_fund` is the closing fund per policy.
pub fn iswl_monthly_period(step: &MonthStep<IswlFlows>, eom_fund: f64) -> MonthlyPeriod {
    let f = &step.contract.fund;
    MonthlyPeriod {
        month: step.policy_month,
        bom_inforce: step.bom_inforce,
        bom_account_value: f.bom,
        premium: step.premium,
        premium_from_fund: f.premium_from_fund,
        premium_to_fund: f.premium,
        // The excess leaves the fund for an account that is not income; a
        // negative fund leaving with a dying or lapsing life comes back out of
        // it, so the uncollected charges never reach P&L. The releases below
        // stay floored, and between them the fund liability holds the fund.
        //
        // A later month that pays down what the fund owes collects it out of
        // the same account and into income, as UL's catch-up does
        // (`uncollectable_charges_collected`; actuary, 2026-11-03).
        uncollected_fund_charges: f.coi_excess + f.load_excess - f.charges_collected
            + step.contract.fund_released_at_death.min(0.0)
            + step.contract.fund_released_at_lapse.min(0.0),
        uncollectable_charges_collected: f.charges_collected,
        guaranteed_cash_value: step.contract.guaranteed_cash_value,
        coi_charge: f.coi,
        coi_charge_shortfall: f.coi_excess,
        expense_charges: f.loads,
        expense_charges_shortfall: f.load_excess,
        interest_credited: f.interest,
        death_benefit: step.death_benefit,
        death_claims: step.death_claims,
        surrender_value: step.surrender_value,
        surrender_benefits: step.surrender_benefits,
        maturity_benefit: step.maturity_benefit,
        av_released_at_death: step.contract.fund_released_at_death.max(0.0),
        av_released_at_lapse: step.contract.fund_released_at_lapse.max(0.0),
        eom_account_value: eom_fund * step.eom_inforce,
        eom_inforce: step.eom_inforce,
        mortality_rate: step.mortality_rate,
        lapse_rate: step.lapse_rate,
        realized_decrement: step.realized_decrement,
        // Not tested, which the block reads as qualifying; the derived
        // default, `false`, reads as a failed test every month.
        tax_7702_qualifies: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `spec/iswl` REQ-402/503: `max(CRVM × face, max(GCV, fund)) × in
    /// force`, read after the step. Figures by hand:
    /// - 18 months completed: CRVM per unit = (6 × 0.02 + 6 × 0.05) / 12 =
    ///   0.035, × 100,000 = 3,500; GCV is year 2's factor, 0.03 × 100,000 =
    ///   3,000. A fund of 1,000 leaves CRVM governing: 3,500 × 0.9 = 3,150.
    /// - The same month with a fund of 4,200: the floor governs, 4,200 × 0.9
    ///   = 3,780.
    /// - A fund below a GCV above CRVM: 18 months, factors raised so year 2
    ///   is 0.04 → 4,000 > 3,500, fund 1,000: 4,000 × 0.9 = 3,600.
    /// - Opening an inforce policy at policy month 37 (36 completed): CRVM
    ///   is V_3 = 0.08 → 8,000; the fund of 9,000 governs: 9,000 × 1.0.
    #[test]
    fn the_iswl_reserve_is_crvm_floored_at_the_gcv_and_the_fund() {
        use crate::alm::types::{ContractState, PolicyStateEntry};
        use actuarial_math::policy_month::fund::Fund;
        let schedule = |factors: Vec<f64>| IswlReserveSchedule {
            basis: "statutory".into(),
            crvm_terminal: vec![0.0, 0.02, 0.05, 0.08, 0.11],
            cash_value_factors: factors,
        };
        let entry = |policy_month: u32, inforce: f64, fund: f64| {
            let mut state = flexible_engine::PolicyState::with_details(0.0, 100_000.0, 45);
            state.policy_month = policy_month;
            state.inforce = inforce;
            PolicyStateEntry {
                policy_id: "I".into(),
                state,
                product_key: "ISWL".into(),
                product_id: "ISWL".into(),
                overrides: flexible_engine::PolicyOverrides {
                    face_amount: 100_000.0,
                    annual_premium: 2_400.0,
                    premium_mode: Some(12),
                    minimum_monthly_premium: None,
                },
                issue_date: chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
                vul_returns: None,
                contract: ContractState::Iswl {
                    fund: Fund { value: fund },
                    charge_excess_total: 0.0,
                    offset_elected: false,
                    loan: None,
                },
            }
        };
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        let s = schedule(vec![0.0, 0.03, 0.06, 0.09]);
        assert!(close(
            iswl_policy_reserve(&s, &entry(19, 0.9, 1_000.0)),
            3_150.0
        ));
        assert!(close(
            iswl_policy_reserve(&s, &entry(19, 0.9, 4_200.0)),
            3_780.0
        ));
        let s_gcv = schedule(vec![0.0, 0.04, 0.06, 0.09]);
        assert!(close(
            iswl_policy_reserve(&s_gcv, &entry(19, 0.9, 1_000.0)),
            3_600.0
        ));
        assert!(close(
            iswl_policy_reserve(&s, &entry(37, 1.0, 9_000.0)),
            9_000.0
        ));
        // A negative fund floors nothing below the GCV or CRVM.
        assert!(close(
            iswl_policy_reserve(&s, &entry(19, 0.9, -500.0)),
            3_150.0
        ));
        let mut gone = entry(19, 0.9, 1_000.0);
        gone.state.inforce = 0.0;
        assert_eq!(iswl_policy_reserve(&s, &gone), 0.0);
    }

    /// `spec/iswl` T-205: a month whose fund is negative after its charges
    /// recognizes the loads in full and the COI only up to the premium; the
    /// excess posts as income nowhere (REQ-106, DQ-3). The period carries the
    /// fund-paid premium and the GCV through.
    #[test]
    fn an_iswl_capped_month_posts_only_the_charges_the_premium_covers() {
        use actuarial_math::policy_month::fund::FundMonth;
        use actuarial_math::product::ProjectionItem as I;
        // Premium 50 with loads 5 and COI 70 on a fund already negative:
        // the premium covers the loads and 45 of the COI; 25 is excess.
        let step = MonthStep {
            policy_month: 30,
            bom_inforce: 0.9,
            premium: 50.0,
            death_benefit: 100_000.0,
            death_claims: 1.0,
            surrender_value: 400.0,
            surrender_benefits: 2.0,
            maturity_benefit: 0.0,
            eom_inforce: 0.89,
            mortality_rate: 0.001,
            lapse_rate: 0.01,
            realized_decrement: Default::default(),
            contract: IswlFlows {
                fund: FundMonth {
                    bom: -900.0,
                    premium: 50.0,
                    premium_from_fund: 0.0,
                    loads: 5.0,
                    coi: 70.0,
                    load_excess: 0.0,
                    coi_excess: 25.0,
                    charges_collected: 0.0,
                    interest: 0.0,
                    eom: -925.0,
                },
                guaranteed_cash_value: 400.0,
                fund_released_at_death: -1.0,
                fund_released_at_lapse: -9.0,
            },
        };
        let p = iswl_monthly_period(&step, -925.0 / 0.9);
        assert_eq!(p.item_amount(I::CoiCharge), 70.0 - 25.0);
        assert_eq!(p.item_amount(I::ExpenseCharges), 5.0);
        assert_eq!(p.item_amount(I::InterestCredited), 0.0);
        assert_eq!(p.item_amount(I::PremiumFromFund), 0.0);
        assert_eq!(p.guaranteed_cash_value, 400.0);
        assert_eq!(
            p.av_released_at_death, 0.0,
            "a negative fund releases nothing"
        );
        assert_eq!(p.av_released_at_lapse, 0.0);
        assert!(p.tax_7702_qualifies, "not tested is not failed");

        let mut offset = step.clone();
        offset.contract.fund.premium_from_fund = 50.0;
        let p = iswl_monthly_period(&offset, -925.0 / 0.9);
        assert_eq!(p.item_amount(I::PremiumFromFund), 50.0);

        // A month that pays down what the fund owed: the collection is income
        // and comes off the uncollected charges, so the fund does not move.
        let mut collecting = step.clone();
        collecting.contract.fund.coi_excess = 0.0;
        collecting.contract.fund.charges_collected = 30.0;
        let p = iswl_monthly_period(&collecting, -925.0 / 0.9);
        assert_eq!(p.item_amount(I::UncollectableChargesCollected), 30.0);
        assert_eq!(p.item_amount(I::UncollectedFundCharges), -30.0 - 1.0 - 9.0);
    }

    /// OQ-A of `spec/generational-mortality-improvement`: a cell that holds
    /// two cohorts gets one schedule each under a generational basis, and a
    /// policy finds its own. Without cohort schedules every policy falls back
    /// to the cell's one schedule, which is what a run declaring no scale does
    /// and is byte-identical to the behaviour before the key existed.
    #[test]
    fn a_policy_finds_its_cohorts_reserve_schedule() {
        use crate::alm::types::PolicyStateEntry;
        use chrono::NaiveDate;
        use flexible_engine::PolicyOverrides;

        let entry = |issue_year: i32| PolicyStateEntry {
            policy_id: format!("P{issue_year}"),
            state: flexible_engine::PolicyState::with_details(0.0, 100_000.0, 45),
            product_key: "TERM20_M_NS_age45".to_string(),
            product_id: "TERM20".to_string(),
            overrides: PolicyOverrides {
                face_amount: 100_000.0,
                annual_premium: 500.0,
                premium_mode: None,
                minimum_monthly_premium: None,
            },
            issue_date: NaiveDate::from_ymd_opt(issue_year, 6, 1).unwrap(),
            vul_returns: None,
            contract: crate::alm::ContractState::None,
        };
        let schedule = |per_unit: f64| {
            std::sync::Arc::new(FixedReserveSchedule {
                basis: "statutory".to_string(),
                reserves: actuarial_math::fixed::NetLevelReserves {
                    net_premium: 0.0,
                    terminal: vec![per_unit; 12],
                },
            })
        };

        // No scale: one schedule, under the bare product key.
        let mut one = HashMap::new();
        one.insert(
            fixed_reserve_schedule_key("TERM20_M_NS_age45", None),
            schedule(0.01),
        );
        for year in [2019, 2024] {
            let found = fixed_reserve_for(&one, &entry(year)).expect("the cell's schedule");
            assert_eq!(found.reserves.terminal[0], 0.01);
        }

        // A generational basis: one per issue year, and each policy finds its own.
        let mut per_cohort = HashMap::new();
        per_cohort.insert(
            fixed_reserve_schedule_key("TERM20_M_NS_age45", Some(2019)),
            schedule(0.02),
        );
        per_cohort.insert(
            fixed_reserve_schedule_key("TERM20_M_NS_age45", Some(2024)),
            schedule(0.03),
        );
        assert_eq!(
            fixed_reserve_for(&per_cohort, &entry(2019))
                .unwrap()
                .reserves
                .terminal[0],
            0.02
        );
        assert_eq!(
            fixed_reserve_for(&per_cohort, &entry(2024))
                .unwrap()
                .reserves
                .terminal[0],
            0.03
        );
        // A cohort with no schedule of its own has none — the cell's schedule
        // is absent too, so nothing is valued on another cohort's rates.
        assert!(fixed_reserve_for(&per_cohort, &entry(2030)).is_none());
    }

    /// `spec/variable-annuity` D-3: the VA step lands on the period fields
    /// the ledger vocabulary reads, with the releases gross of charges.
    #[test]
    fn a_va_step_becomes_a_period_on_the_ledger_vocabulary() {
        let step = MonthStep {
            policy_month: 3,
            bom_inforce: 1.0,
            premium: 0.0,
            death_benefit: 100_000.0,
            death_claims: 100.0,
            surrender_value: 91_000.0,
            surrender_benefits: 200.0,
            maturity_benefit: 0.0,
            eom_inforce: 0.996,
            mortality_rate: 0.001,
            lapse_rate: 0.003,
            realized_decrement: Default::default(),
            contract: DeferredAnnuityFlows {
                bom_account_value: 100_000.0,
                withdrawal: 1_000.0,
                withdrawal_surrender_charge: 35.0,
                fund_growth: -500.0,
                contract_charges: 110.0,
                gmdb_fee: 30.0,
                glwb_fee: 0.0,
                gmab_fee: 0.0,
                gmmb_fee: 0.0,
                gmib_fee: 0.0,
                gmab_topup: 0.0,
                glwb_payment: 0.0,
                gmib_payment: 0.0,
                av_released_at_maturity: 0.0,
                surrender_charge_income: 15.0,
                eom_account_value: 98_360.0,
            },
        };
        let p = deferred_annuity_monthly_period(&step);
        assert_eq!(p.interest_credited, -500.0, "signed fund growth");
        // The contract charges and the rider fee are separate items: one is
        // charged on the account value, the other on the death-benefit base,
        // and they post to different accounts (spec/glwb-rider FR-7). Until
        // 2026-09-17 this field carried their sum, 140.
        assert_eq!(p.expense_charges, 110.0, "M&E and admin only");
        assert_eq!(p.gmdb_fee, 30.0, "the rider fee, on its own item");
        assert_eq!(p.glwb_fee, 0.0, "no GLWB rider on this step");
        assert_eq!(p.glwb_payment, 0.0);
        assert_eq!(p.withdrawal_amount, 1_000.0);
        assert_eq!(p.withdrawal_surrender_charge, 35.0);
        assert_eq!(p.death_claims, 100.0);
        assert!((p.av_released_at_death - 0.001 * 98_360.0).abs() < 1e-9);
        assert!((p.av_released_at_lapse - 0.999 * 0.003 * 98_360.0).abs() < 1e-9);
        assert_eq!(p.surrender_benefits, 200.0);
        assert_eq!(p.eom_account_value, 98_360.0);
        assert_eq!(p.coi_charge, 0.0);
        assert_eq!(p.maturity_benefit, 0.0);
        assert_eq!(p.loan_interest, 0.0);
        assert!(
            p.tax_7702_qualifies,
            "a VA is not §7702-tested, so it never fails"
        );
    }

    #[test]
    fn a_fixed_step_becomes_a_period_with_every_ul_item_at_zero() {
        let step = MonthStep {
            policy_month: 7,
            bom_inforce: 0.9,
            premium: 100.0,
            death_benefit: 50_000.0,
            death_claims: 12.5,
            surrender_value: 0.0,
            surrender_benefits: 0.0,
            maturity_benefit: 0.0,
            eom_inforce: 0.89,
            mortality_rate: 0.0003,
            lapse_rate: 0.004,
            realized_decrement: Default::default(),
            contract: (),
        };
        let p = fixed_monthly_period(&step);
        assert_eq!(p.month, 7);
        assert_eq!(p.premium, 100.0);
        assert_eq!(p.death_claims, 12.5);
        assert_eq!(p.eom_inforce, 0.89);
        assert_eq!(p.coi_charge, 0.0);
        assert_eq!(p.expense_charges, 0.0);
        assert_eq!(p.interest_credited, 0.0);
        assert_eq!(p.bom_account_value, 0.0);
        assert_eq!(p.eom_account_value, 0.0);
        assert!(p.reserves.is_empty());
        assert!(
            p.tax_7702_qualifies,
            "an untested product never fails §7702"
        );
    }

    #[test]
    fn a_schedule_interpolates_linearly_between_terminal_reserves() {
        let s = FixedReserveSchedule {
            basis: "statutory".into(),
            reserves: NetLevelReserves {
                net_premium: 0.01,
                terminal: vec![0.0, 0.12, 0.36, 0.0],
            },
        };
        assert_eq!(s.per_unit_at(0), 0.0);
        assert_eq!(s.per_unit_at(12), 0.12);
        assert!(
            (s.per_unit_at(6) - 0.06).abs() < 1e-15,
            "half way through year one"
        );
        assert!((s.per_unit_at(15) - (0.12 * 9.0 + 0.36 * 3.0) / 12.0).abs() < 1e-15);
        assert_eq!(s.per_unit_at(36), 0.0, "the last terminal reserve");
        assert_eq!(s.per_unit_at(48), 0.0, "beyond the schedule");

        let mut state = flexible_engine::PolicyState::with_details(0.0, 100_000.0, 40);
        state.policy_month = 13; // twelve months complete
        state.inforce = 0.8;
        assert!((s.policy_reserve(100_000.0, &state) - 0.12 * 100_000.0 * 0.8).abs() < 1e-9);
        // The reserve follows survivorship all the way down, because the
        // lives are still there and still owed one. Until 2026-09-17 this
        // asserted ZERO at 0.4, following `PolicyState::is_inforce`'s `> 0.5`
        // — the threshold of `spec/inforce-threshold`, which was zeroing the
        // reserve of every fixed policy past half survivorship as well as
        // dropping it from the march.
        state.inforce = 0.4;
        assert!((s.policy_reserve(100_000.0, &state) - 0.12 * 100_000.0 * 0.4).abs() < 1e-9);
        // Only a policy genuinely off the books carries none.
        state.inforce = 0.0;
        assert_eq!(s.policy_reserve(100_000.0, &state), 0.0);
    }

    /// `spec/fixed-annuity` T-303: a deferred annuity answers from its
    /// crediting. The fixed annuity's declared rate renews at the strategy's,
    /// so it is credited; the VA's separate account is not, as before.
    #[test]
    fn a_deferred_annuity_credits_interest_by_its_crediting() {
        use actuarial_math::annuity::{FixedAnnuityTemplate, VaProductTemplate};
        let annuity = |template| {
            BlockProduct::DeferredAnnuity(DeferredAnnuityBlockProduct::new(
                "A".into(),
                60,
                template,
                HashMap::new(),
            ))
        };
        let fa = annuity(DeferredAnnuityTemplate::Fixed(FixedAnnuityTemplate {
            product_code: "A".into(),
            declared_rate: 0.0445,
            gmir: 0.0025,
            guarantee_years: 5,
            nonforfeiture_rate: 0.028,
            surrender_charge: vec![0.09, 0.08, 0.07, 0.06, 0.05],
            free_withdrawal_pct: 0.10,
        }));
        assert!(fa.credits_interest());
        let fa_spec = fa.as_deferred_annuity().unwrap().spec();
        assert!(
            fa_spec.crediting.is_declared(),
            "the template agrees with its spec"
        );
        let va = annuity(DeferredAnnuityTemplate::Variable(Box::new(
            VaProductTemplate {
                product_code: "A".into(),
                me_rate: 0.012,
                admin_rate: 0.0015,
                surrender_charge: vec![0.07],
                free_withdrawal_pct: 0.10,
                gmdb: None,
                glwb: None,
                gmab: None,
                gmmb: None,
                gmib: None,
                options: Vec::new(),
                rebalancing: Default::default(),
                default_allocation: HashMap::new(),
            },
        )));
        assert!(!va.credits_interest());
    }

    #[test]
    fn a_fixed_product_does_not_credit_and_pays_annually_by_default() {
        let fixed = BlockProduct::Fixed(FixedBlockProduct {
            product_code: "TERM_20".into(),
            issue_age: 40,
            template: FixedProductTemplate::Term {
                term_years: 20,
                premium_term: None,
                is_decreasing: false,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        });
        assert!(!fixed.credits_interest());
        assert!(fixed.as_universal_life().is_none());
        assert_eq!(fixed.premium_mode(), 1);

        let ul = BlockProduct::from(UniversalLifeProduct::new("UL", 35, 250_000.0, 3_000.0));
        assert!(ul.credits_interest());
        assert!(ul.as_universal_life().is_some());
        assert_eq!(
            ul.premium_mode(),
            ul.as_universal_life().unwrap().premium_mode
        );
    }

    #[test]
    fn deferred_annuity_spec_is_cached_and_matches_template() {
        use actuarial_math::annuity::FixedAnnuityTemplate;
        let tpl = DeferredAnnuityTemplate::Fixed(FixedAnnuityTemplate {
            product_code: "FA_CACHE".into(),
            declared_rate: 0.045,
            gmir: 0.01,
            guarantee_years: 5,
            nonforfeiture_rate: 0.025,
            surrender_charge: vec![0.08, 0.07, 0.06, 0.05, 0.04],
            free_withdrawal_pct: 0.10,
        });
        let da =
            DeferredAnnuityBlockProduct::new("FA_CACHE".into(), 62, tpl.clone(), HashMap::new());
        let first = da.spec();
        let second = da.spec();
        assert!(
            std::ptr::eq(first, second),
            "DeferredAnnuityBlockProduct::spec() must return a cached reference"
        );
        assert_eq!(first, &tpl.spec_for(62));
    }

    #[test]
    fn borrowed_fixed_and_iswl_specs_match_owned_specs_bit_identically() {
        use actuarial_math::fixed::ProjectionAssumptions;
        use actuarial_math::mortality::{
            MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
        };
        use actuarial_math::policy_month::fund::{CoiMode, Fund};
        use actuarial_math::policy_month::iswl::CoiRateBasis;
        use actuarial_math::policy_month::iswl_template::LoadDesign;
        use actuarial_math::policy_month::{PolicyMonthState, PremiumTerms, step_month};

        let table = MortalityTable::new(vec![0.002; 80 * 50], 20, 99, 50, 0);
        let mortality = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
        );
        let assumptions = ProjectionAssumptions::new(&mortality, 0.04);

        // Fixed Whole Life: borrowed vs owned
        let fixed = FixedBlockProduct {
            product_code: "WL_PARITY".into(),
            issue_age: 40,
            template: FixedProductTemplate::WholeLife {
                premium_years: 20,
                cash_value_factors: Some(vec![0.0, 0.02, 0.05, 0.09]),
                loan: None,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let owned_fixed = fixed.spec_for(100_000.0, 1_800.0, Some(2025));
        let ref_fixed = fixed.spec_ref_for(100_000.0, 1_800.0, Some(2025));
        let mut s_owned = PolicyMonthState::at_issue(40);
        let mut s_ref = PolicyMonthState::at_issue(40);
        let prem = PremiumTerms {
            annual: 1_800.0,
            mode: 1,
        };
        for _ in 0..24 {
            let a = step_month(&owned_fixed, &mut s_owned, &assumptions, prem, &())
                .unwrap()
                .unwrap();
            let b = step_month(&ref_fixed, &mut s_ref, &assumptions, prem, &())
                .unwrap()
                .unwrap();
            assert_eq!(a, b);
        }

        // ISWL: borrowed vs owned
        let iswl = IswlBlockProduct {
            product_code: "ISWL_PARITY".into(),
            issue_age: 40,
            template: IswlTemplate {
                premium_years: 20,
                cash_value_factors: vec![0.0, 0.02, 0.05, 0.09],
                guaranteed_rate: 0.03,
                coi_rates: "coi".into(),
                coi_rate_basis: CoiRateBasis::Monthly,
                coi_mode: CoiMode::Monthly,
                load_design: LoadDesign::UlLike {
                    per_unit_annual: 2.0,
                    percent_of_premium: 0.05,
                    flat_fee_annual: 60.0,
                },
                loan: None,
            },
            cell: IswlCell {
                coi_rates_monthly_per_1000: vec![0.15; 80],
                net_premium_per_unit: 0.0,
            },
            characteristics: HashMap::new(),
            loan_utilization: 0.0,
        };
        let owned_iswl = iswl.spec_for(100_000.0, Some(2025), false);
        let guar_m = iswl.template.guaranteed_rate_monthly();
        let ref_iswl = iswl.spec_ref_for(100_000.0, Some(2025), false, guar_m);
        let mut i_owned = PolicyMonthState::<Fund>::at_issue(40);
        let mut i_ref = PolicyMonthState::<Fund>::at_issue(40);
        let rate_m = (1.0 + 0.045_f64).powf(1.0 / 12.0) - 1.0;
        for _ in 0..24 {
            let a = step_month(&owned_iswl, &mut i_owned, &assumptions, prem, &rate_m)
                .unwrap()
                .unwrap();
            let b = step_month(&ref_iswl, &mut i_ref, &assumptions, prem, &rate_m)
                .unwrap()
                .unwrap();
            assert_eq!(a, b);
        }
    }
}
