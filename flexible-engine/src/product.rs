//! Product definitions: Universal Life, Variable Universal Life.

use std::collections::HashMap;
use std::sync::Arc;

use actuarial_math::error::{ActuarialError, ActuarialResult};
use serde::{Deserialize, Serialize};

use super::charges::{
    BandedCoiSpec, Charge, ExpenseCharges, SurrenderChargeSchedule, TieredCoiSpec,
};
use super::loans::{PolicyLoanSpec, WithdrawalSpec};
use super::nlg::NoLapseGuaranteeSpec;
use super::tax7702::TaxQualificationSpec;
use super::types::{AssetClass, CoiRateConvention, CycleStep, DeathBenefitOption, ProjectionBasis};

/// VM-20 §2.A / §6.A.2.b.iv reserving category used to partition policies
/// into homogeneous risk groups for Stochastic Exclusion Ratio Test (`SERT`)
/// evaluation (never mixing contract types with distinct risk profiles).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum Vm20ReservingCategory {
    /// Term life insurance policies (VM-20 §2.A.1).
    Term,
    /// Universal Life with Secondary Guarantees (`ULSG`) / non-trivial NLG (VM-20 §2.A.2).
    Ulsg,
    /// All other life insurance policies (non-ULSG UL, IUL without SG, VUL, etc., VM-20 §2.A.3).
    #[default]
    AllOther,
}

/// Universal Life product specification
#[derive(Debug, Clone)]
pub struct UniversalLifeProduct {
    /// Product identifier
    pub product_id: String,
    /// Issue age of the insured
    pub issue_age: u32,
    /// Initial face amount
    pub face_amount: f64,
    /// Target premium amount (annual)
    pub target_premium: f64,
    /// Minimum premium required to keep policy in force (annual)
    pub minimum_premium: f64,
    /// Death benefit option
    pub db_option: DeathBenefitOption,
    /// Corridor factors by attained age for 7702 compliance (DEFRA/TEFRA)
    /// Index 0 = attained age 0, index N = attained age N.
    /// Wrapped in `Arc` so product clones share the same allocation.
    pub corridor_factors: Arc<[f64]>,
    /// COI rate table reference (legacy — prefer `resolved_tables_current["coi"]`)
    pub coi_table_name: String,
    /// Resolved table names for current (non-guaranteed) projection basis.
    /// Populated by `ProductConfigFile::build()` from rate table mappings.
    pub resolved_tables_current: HashMap<String, String>,
    /// Resolved table names for guaranteed projection basis.
    /// Falls back to current tables for roles without separate guaranteed mappings.
    pub resolved_tables_guaranteed: HashMap<String, String>,
    /// Expense charge structure (legacy convenience — prefer `charges`)
    pub expense_charges: ExpenseCharges,
    /// Product charges (policy fees, premium loads, unit loads, etc.)
    /// Each charge carries its own frequency and basis.
    pub charges: Vec<Charge>,
    /// Surrender charge schedule
    pub surrender_schedule: SurrenderChargeSchedule,
    /// Guaranteed minimum interest rate (annual)
    pub guaranteed_interest_rate: f64,
    /// Pre-computed monthly equivalent of `guaranteed_interest_rate`
    /// (`(1 + r)^(1/12) - 1`). Cached at construction so the engine's
    /// `build_cycle_context_impl` doesn't recompute the powf per
    /// policy-month — profiler-driven optimization, eliminates
    /// ~600 powf calls per policy in the hot path.
    pub guaranteed_rate_monthly: f64,
    /// How to convert annual COI rates to monthly
    pub coi_rate_convention: CoiRateConvention,
    /// Premium payment mode (1=annual, 12=monthly)
    pub premium_mode: u32,
    /// Processing cycle steps
    pub cycle_steps: Vec<CycleStep>,
    /// Policy characteristics used during table resolution (e.g., gender, risk_class).
    /// Preserved from `PolicyInputs` so the registry can select categorical sub-tables.
    pub characteristics: HashMap<String, String>,
    /// No-lapse guarantee specification. `None` means NLG is not applicable.
    pub nlg: Option<NoLapseGuaranteeSpec>,
    /// Basic no-lapse guarantee (Minimum Monthly Premium provision, at most
    /// 60 months). Independent of `nlg`, which is the enhanced guarantee.
    pub basic_nlg: Option<super::nlg::BasicNoLapseGuaranteeSpec>,
    /// Policy loan specification. `None` means loans are not modeled.
    pub loan_spec: Option<PolicyLoanSpec>,
    /// Maturity age (attained age at which policy matures). Defaults to 121.
    pub maturity_age: u32,
    /// Withdrawal specification. `None` means withdrawals are not modeled.
    pub withdrawal_spec: Option<WithdrawalSpec>,
    /// IRC §7702 tax qualification specification. `None` means no 7702 testing.
    pub tax_qualification: Option<TaxQualificationSpec>,
    /// Tiered (ratcheted) COI band schedule. `None` means flat COI (existing behavior).
    pub tiered_coi: Option<TieredCoiSpec>,
    /// Banded (NAAR-selected) COI schedule. `None` means flat COI (existing behavior).
    /// Mutually exclusive with `tiered_coi` — validated at product build time.
    pub banded_coi: Option<BandedCoiSpec>,
    /// VUL separate-account investment-option menu — per option: asset class,
    /// M&E + fund-fee expense, and the deterministic gross return. Empty for
    /// non-VUL products. The policy's allocation (from its inforce
    /// SeparateAccount buckets) selects among these; the ALM builds a per-policy
    /// `VulReturnAssumption` from `net_returns_by_class()`.
    /// VUL separate-account investment options (empty for non-VUL products).
    pub separate_account_options: Vec<VulSeparateAccountOption>,
    /// Required default rate-derived proxy for VUL products (VR-4): used when an
    /// inner-loop scenario carries no asset-class returns. `None` for non-VUL;
    /// product build requires `Some` when `separate_account_options` is non-empty.
    pub vul_default_proxy: Option<VulProxy>,
    /// Indexed crediting on the fund-bucket ladder (`[indexed_crediting]`;
    /// spec/iul-indexed-crediting). `Some` makes the product an IUL: a
    /// new-business policy opens with a bucketed account value whose holding
    /// credits monthly and whose index segments credit once, at the end of
    /// their own term, on the cap / participation / floor declared here.
    pub indexed_crediting: Option<IndexedCrediting>,
    /// VM-20 reserving category (`Term`, `Ulsg`, `AllOther`) for group-level
    /// SERT partitioning (`REQ-024`). Defaults for UL products to `Ulsg` when
    /// the product carries an NLG schedule, basic NLG MMP, or shadow account,
    /// and `AllOther` otherwise; overridable via `vm20_reserving_category` in
    /// `ProductConfigFile`.
    pub vm20_reserving_category: Vm20ReservingCategory,
    /// Tracks whether `vm20_reserving_category` was explicitly set so programmatic
    /// callers mutating `product.nlg` / `product.basic_nlg` after `new()` still
    /// infer `Ulsg` automatically unless overridden.
    pub(crate) vm20_category_overridden: bool,
}

/// A rate-derived VUL return proxy: the risk-free yield at `tenor_months` plus
/// `spread` (annual, signed). Used when an inner-loop scenario carries no
/// asset-class returns — the policy credits at this proxy instead of the bare
/// risk-free rate (VR-4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VulProxy {
    /// Yield-curve tenor (months) to read the risk-free rate from.
    pub tenor_months: u32,
    /// Annual spread added to the tenor rate (may be negative).
    pub spread: f64,
}

/// Net a gross return down by an expense, both expressed for the SAME period:
/// `(1 + gross) / (1 + expense) − 1`. Multiplicative so the convention is
/// period-consistent — a monthly net compounds exactly to the annual net
/// (`[(1+g_m)/(1+e_m)]^12 = (1+g_a)/(1+e_a)`). Used for VUL M&E netting on both
/// the outer (annual) and inner (monthly) paths so they agree exactly.
pub fn vul_net_rate(gross: f64, expense: f64) -> f64 {
    (1.0 + gross) / (1.0 + expense) - 1.0
}

/// One VUL separate-account investment option on a product's menu: wraps the
/// canonical [`actuarial_math::annuity::SeparateAccountOption`] with an
/// optional VUL-specific rate-derived proxy override.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VulSeparateAccountOption {
    /// Canonical separate-account option (`class`, `expense_annual`,
    /// `gross_return_annual`) shared with VA / deferred-annuity products.
    pub option: actuarial_math::annuity::SeparateAccountOption,
    /// Optional per-option rate-derived proxy (overrides the product default).
    pub proxy: Option<VulProxy>,
}

impl VulSeparateAccountOption {
    /// Construct a VUL separate-account option.
    pub fn new(
        class: AssetClass,
        expense_annual: f64,
        gross_return_annual: f64,
        proxy: Option<VulProxy>,
    ) -> Self {
        Self {
            option: actuarial_math::annuity::SeparateAccountOption {
                class,
                expense_annual,
                gross_return_annual,
            },
            proxy,
        }
    }
}

impl std::ops::Deref for VulSeparateAccountOption {
    type Target = actuarial_math::annuity::SeparateAccountOption;

    fn deref(&self) -> &Self::Target {
        &self.option
    }
}

/// The built form of `[indexed_crediting]` (spec/iul-indexed-crediting FR-1).
#[derive(Debug, Clone)]
pub struct IndexedCrediting {
    /// Annual declared rate on the fixed holding bucket; the ladder credits
    /// `max(declared, guaranteed)` monthly.
    pub holding_rate_annual: f64,
    /// Months a premium waits in the holding before the sweep into segments.
    pub buy_in_delay_months: u32,
    /// How charges are deducted across the buckets.
    pub charge_strategy: crate::fund_bucket::ChargeDeductionStrategy,
    /// One entry per declared strategy: the segment terms and that strategy's
    /// share of every sweep. Shares sum to one.
    pub strategies: Vec<(crate::fund_bucket::IndexSegmentConfig, f64)>,
    /// Strategy index id → scenario asset-class name (PR-2); empty means the
    /// id is used as is.
    pub index_map: HashMap<String, String>,
}

impl IndexedCrediting {
    /// The scenario asset class a strategy index reads
    /// (spec/iul-indexed-crediting FR-6 source 2): `index_map` names it,
    /// else the index id itself is the class name. Matching is
    /// case-insensitive, so `"equity"` and `"Equity"` both bind
    /// `AssetClass::Equity`. `None` when the name is not an asset class.
    pub fn asset_class_for(&self, index_id: &str) -> Option<AssetClass> {
        let name = self
            .index_map
            .get(index_id)
            .map_or(index_id, String::as_str);
        AssetClass::ALL
            .into_iter()
            .find(|c| c.as_str().eq_ignore_ascii_case(name))
    }

    /// The distinct strategy index ids, in declaration order.
    pub fn index_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = Vec::new();
        for (cfg, _) in &self.strategies {
            if !ids.contains(&cfg.index_id.as_str()) {
                ids.push(&cfg.index_id);
            }
        }
        ids
    }
}

impl UniversalLifeProduct {
    /// Whether the product credits on the indexed ladder
    /// (`[indexed_crediting]` present).
    pub fn is_iul(&self) -> bool {
        self.indexed_crediting.is_some()
    }

    /// Resolve the effective [`Vm20ReservingCategory`] for group-level SERT:
    /// uses the explicit category when overridden (via `ProductConfigFile` or
    /// [`Self::with_vm20_reserving_category`] or direct field assignment away
    /// from `AllOther`), otherwise defaults to `Ulsg` if the product carries an
    /// active NLG / basic NLG MMP / shadow account and `AllOther` otherwise.
    pub fn effective_vm20_category(&self) -> Vm20ReservingCategory {
        if self.vm20_category_overridden
            || self.vm20_reserving_category != Vm20ReservingCategory::AllOther
        {
            return self.vm20_reserving_category;
        }
        if self.nlg.as_ref().is_some_and(|n| n.enabled) || self.basic_nlg.is_some() {
            Vm20ReservingCategory::Ulsg
        } else {
            Vm20ReservingCategory::AllOther
        }
    }

    /// Resolve the rate-derived proxy for an asset class: the option's own proxy
    /// if set, else the product default. `None` only for non-VUL products.
    pub fn proxy_for_class(&self, class: AssetClass) -> Option<VulProxy> {
        self.separate_account_options
            .iter()
            .find(|o| o.class == class)
            .and_then(|o| o.proxy)
            .or(self.vul_default_proxy)
    }

    /// Annual M&E + fund-fee expense for an asset class's investment option
    /// (`0.0` when the class is not on the product's menu). Used to net the
    /// inner-loop scenario/proxy gross returns down to the credited rate.
    pub fn expense_for_class(&self, class: AssetClass) -> f64 {
        self.separate_account_options
            .iter()
            .find(|o| o.class == class)
            .map(|o| o.expense_annual)
            .unwrap_or(0.0)
    }

    /// Refuse a product whose maturity lies past the end of `mortality`: the
    /// table must have a rate for every policy year up to maturity at this
    /// issue age. Such a product is a configuration error, not a projection
    /// that fails part way (actuary, 2026-10-13).
    pub fn check_mortality_covers_maturity(
        &self,
        mortality: &actuarial_math::mortality::MortalityAssumptionSet,
    ) -> ActuarialResult<()> {
        self.check_mortality_reaches(mortality, self.maturity_age.saturating_sub(self.issue_age))
    }

    /// Refuse a run to `policy_year` at this issue age when `mortality` has
    /// no rate there. The grid is contiguous, so the last year stands for
    /// every year before it.
    pub fn check_mortality_reaches(
        &self,
        mortality: &actuarial_math::mortality::MortalityAssumptionSet,
        policy_year: u32,
    ) -> ActuarialResult<()> {
        if policy_year == 0 {
            return Ok(());
        }
        let params =
            actuarial_math::mortality::MortalityLookupParams::new(self.issue_age, policy_year);
        if mortality.base_table.base_rate(&params).is_some() {
            return Ok(());
        }
        Err(ActuarialError::FlexibleProduct(format!(
            "product '{}' (issue age {}, maturity age {}) runs to policy year {policy_year}, \
             past the end of the mortality table",
            self.product_id, self.issue_age, self.maturity_age
        )))
    }

    /// Exhaustive allow-list mapping this product's active features to the set
    /// of GPU [`actuarial_math::gpu::MechanicId`]s required to project it with
    /// full fidelity, or `Err(reason)` when an unmodeled feature or cycle step
    /// requires the full CPU engine.
    ///
    /// Destructures `self` without `..` and matches enums exhaustively so
    /// adding any new product feature or `CycleStep` fails compilation here
    /// until GPU eligibility is explicitly decided.
    pub fn required_gpu_mechanics(
        &self,
    ) -> Result<Vec<actuarial_math::gpu::MechanicId>, &'static str> {
        use actuarial_math::gpu::MechanicId;

        let Self {
            // Identity / sizing / table-reference metadata (no unmodeled branch mechanics).
            product_id: _,
            issue_age: _,
            face_amount: _,
            target_premium: _,
            minimum_premium: _,
            maturity_age: _,
            characteristics: _,
            vm20_reserving_category: _,
            vm20_category_overridden: _,
            corridor_factors: _,
            coi_table_name,
            resolved_tables_current: _,
            resolved_tables_guaranteed: _,
            guaranteed_interest_rate: _,
            guaranteed_rate_monthly: _,
            coi_rate_convention,
            // Explicitly classified allow-list fields:
            expense_charges,
            charges,
            basic_nlg,
            db_option,
            surrender_schedule,
            premium_mode,
            cycle_steps,
            nlg,
            loan_spec,
            withdrawal_spec,
            tax_qualification,
            tiered_coi,
            banded_coi,
            separate_account_options,
            vul_default_proxy,
            indexed_crediting,
        } = self;

        let mut required = vec![
            MechanicId::CoreAccountValue,
            MechanicId::ModalPremium,
            MechanicId::CreditingFloorSpread,
            MechanicId::DeathBenefitCorridor,
            MechanicId::MortalityAndMaturity,
        ];

        // Nested inspection of SurrenderChargeSchedule (exhaustive destructuring).
        {
            let super::charges::SurrenderChargeSchedule {
                charges: sc_charges,
                is_percentage,
            } = surrender_schedule;
            if !sc_charges.is_empty() {
                if !*is_percentage {
                    return Err("flat-dollar surrender charge schedule");
                }
                if sc_charges.iter().any(|r| !r.is_finite() || *r < 0.0) {
                    return Err("negative or non-finite surrender charge rate");
                }
                required.push(MechanicId::SurrenderCharge);
            }
        }

        // Nested inspection of ExpenseCharges and structured Charge entries
        // (exhaustive destructuring so new nested fields fail compilation here).
        {
            let super::charges::ExpenseCharges {
                per_policy_monthly,
                premium_load_percent,
                per_unit_monthly,
            } = expense_charges;
            if [
                *per_policy_monthly,
                *premium_load_percent,
                *per_unit_monthly,
            ]
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0)
            {
                return Err("negative or non-finite expense charge");
            }
            for charge in charges {
                let super::charges::Charge {
                    name: _,
                    amount,
                    guaranteed_amount,
                    frequency,
                    basis,
                    schedule,
                    guaranteed_schedule,
                } = charge;
                if !amount.is_finite()
                    || *amount < 0.0
                    || !guaranteed_amount.is_finite()
                    || *guaranteed_amount < 0.0
                    || schedule
                        .as_ref()
                        .is_some_and(|s| s.iter().any(|v| !v.is_finite() || *v < 0.0))
                    || guaranteed_schedule
                        .as_ref()
                        .is_some_and(|s| s.iter().any(|v| !v.is_finite() || *v < 0.0))
                {
                    return Err("negative or non-finite structured charge");
                }
                // GPU charge tables only multiply `PercentOfPremium` by `premium_per_unit`;
                // `PerPremium` on flat/unit/AV bases would fire even in non-premium months.
                match (frequency, basis) {
                    (
                        super::charges::ChargeFrequency::PerPremium,
                        super::charges::ChargeBasis::Flat
                        | super::charges::ChargeBasis::PerThousand
                        | super::charges::ChargeBasis::PercentOfAV,
                    ) => {
                        return Err("per-premium non-PercentOfPremium structured charge");
                    }
                    (
                        super::charges::ChargeFrequency::Monthly
                        | super::charges::ChargeFrequency::Annual
                        | super::charges::ChargeFrequency::PerPremium,
                        super::charges::ChargeBasis::Flat
                        | super::charges::ChargeBasis::PerThousand
                        | super::charges::ChargeBasis::PercentOfPremium
                        | super::charges::ChargeBasis::PercentOfAV,
                    ) => {}
                }
            }
            if !charges.is_empty()
                || *per_policy_monthly != 0.0
                || *per_unit_monthly != 0.0
                || *premium_load_percent != 0.0
            {
                required.push(MechanicId::StructuredExpenses);
            }
        }

        if let Some(super::nlg::BasicNoLapseGuaranteeSpec {
            period_months: _,
            rate_table_name: _,
        }) = basic_nlg
        {
            required.push(MechanicId::BasicNlgMmp);
        }

        match db_option {
            DeathBenefitOption::LevelA | DeathBenefitOption::IncreasingB => {}
            DeathBenefitOption::ReturnOfPremiumC => {
                return Err("ReturnOfPremium (Option C) death benefit");
            }
        }

        // Nested inspection of NoLapseGuaranteeSpec and ShadowAccountSpec
        // (exhaustive destructuring).
        if let Some(super::nlg::NoLapseGuaranteeSpec {
            enabled: true,
            nlg_type,
            catch_up_allowed: _,
            test_frequency,
            accumulate_with_interest,
            accumulation_rate_monthly,
            schedule_table_name: _,
            shadow_accounts,
            cg_buckets,
            guarantee_months,
        }) = nlg
        {
            if cg_buckets.is_some() {
                return Err("CG-bucket NLG");
            }
            match nlg_type {
                super::nlg::NlgType::ShadowAccount => {
                    if shadow_accounts.len() != 1 {
                        return Err("multi-shadow-account NLG");
                    }
                    if guarantee_months.is_some() {
                        return Err("shadow account finite guarantee period");
                    }
                    let super::nlg::ShadowAccountSpec {
                        name: _,
                        charges: shadow_charges,
                        coi_table_name: shadow_coi_table,
                        coi_rate_convention: shadow_coi_conv,
                        credited_rate_schedule,
                        grace_period_months,
                    } = &shadow_accounts[0];
                    if !shadow_charges.is_empty() {
                        return Err("shadow account custom charges");
                    }
                    if !shadow_coi_table.is_empty() && shadow_coi_table != coi_table_name {
                        return Err("shadow account separate COI table");
                    }
                    if shadow_coi_conv != coi_rate_convention {
                        return Err("shadow account distinct COI rate convention");
                    }
                    if credited_rate_schedule.iter().any(|r| !r.is_finite()) {
                        return Err("non-finite shadow account credited rate");
                    }
                    if credited_rate_schedule.len() > 1
                        && credited_rate_schedule
                            .windows(2)
                            .any(|w| (w[0] - w[1]).abs() > 1e-12)
                    {
                        return Err("shadow account graded credited rate schedule");
                    }
                    if *grace_period_months > 0 {
                        return Err("shadow account grace period");
                    }
                    required.push(MechanicId::ShadowAccountNlg);
                }
                super::nlg::NlgType::PremiumFunding => {
                    if !shadow_accounts.is_empty() {
                        return Err("shadow accounts attached to PremiumFunding NLG");
                    }
                    match test_frequency {
                        super::product_config::NlgTestFrequency::Monthly
                        | super::product_config::NlgTestFrequency::PremiumDate => {}
                    }
                    if *accumulate_with_interest && !accumulation_rate_monthly.is_finite() {
                        return Err("non-finite PremiumFunding NLG accumulation rate");
                    }
                    required.push(MechanicId::PremiumFundingNlg);
                }
                super::nlg::NlgType::Hybrid { .. } => {
                    return Err("hybrid NLG");
                }
            }
        }

        // Nested inspection of PolicyLoanSpec (exhaustive destructuring).
        if let Some(super::loans::PolicyLoanSpec {
            loan_interest_rate_monthly,
            loan_credited_rate_monthly,
            interest_convention,
            preferred_loan_after_year,
            preferred_interest_rate_monthly,
            preferred_credited_rate_monthly,
        }) = loan_spec
        {
            if [
                *loan_interest_rate_monthly,
                *loan_credited_rate_monthly,
                *preferred_interest_rate_monthly,
                *preferred_credited_rate_monthly,
            ]
            .iter()
            .any(|r| !r.is_finite())
            {
                return Err("non-finite policy loan rate");
            }
            match interest_convention {
                super::product_config::LoanInterestConvention::Advance
                | super::product_config::LoanInterestConvention::Arrears => {}
            }
            required.push(MechanicId::PolicyLoans);
            if *preferred_loan_after_year > 0 {
                required.push(MechanicId::PreferredLoans);
            }
        }
        if withdrawal_spec.is_some() {
            return Err("partial withdrawal specification");
        }
        if *premium_mode == 0 || !12u32.is_multiple_of(*premium_mode) {
            return Err("non-divisible premium mode");
        }
        if tiered_coi.is_some() {
            return Err("tiered COI schedule");
        }
        if let Some(super::charges::BandedCoiSpec { bands }) = banded_coi {
            let mut prev_upper = 0.0_f64;
            let valid_shape = !bands.is_empty()
                && bands.last().and_then(|b| b.upper_naar).is_none()
                && bands.iter().enumerate().all(|(i, b)| {
                    if i + 1 < bands.len() {
                        match b.upper_naar {
                            Some(upper) if upper.is_finite() && upper > prev_upper => {
                                prev_upper = upper;
                                true
                            }
                            _ => false,
                        }
                    } else {
                        b.upper_naar.is_none()
                    }
                });
            if !valid_shape {
                return Err("malformed banded COI schedule");
            }
            let all_multiply = bands.iter().all(|b| {
                matches!(
                    b.rate_basis,
                    super::charges::BandedCoiRateBasis::MultiplyBaseRate
                ) && b.rate_multiplier.is_finite()
                    && b.rate_multiplier >= 0.0
            });
            if !all_multiply {
                return Err("non-MultiplyBaseRate banded COI schedule");
            }
            required.push(MechanicId::BandedCoi);
        }
        if !separate_account_options.is_empty() || vul_default_proxy.is_some() {
            return Err("VUL separate-account options");
        }
        if indexed_crediting.is_some() {
            return Err("IUL indexed crediting");
        }

        // Exhaustively classify every CycleStep variant (no catch-all wildcard).
        let mut core_steps: Vec<CycleStep> = Vec::with_capacity(cycle_steps.len());
        let mut has_enforce_tax_limits = false;
        for &step in cycle_steps {
            match step {
                CycleStep::ApplyLapse
                | CycleStep::ApplyPremium
                | CycleStep::EvaluateNoLapseGuarantee
                | CycleStep::DeductExpenseCharges
                | CycleStep::CalculateDeathBenefit
                | CycleStep::CalculateNAAR
                | CycleStep::DeductCOI
                | CycleStep::CreditInterest
                | CycleStep::MaintainPolicyLoan
                | CycleStep::ApplyMortality
                | CycleStep::ProcessWithdrawal => core_steps.push(step),
                // EnforceTaxLimits is a no-op when `tax_qualification` is None,
                // approximates corridor enforcement for CVAT (modeled via
                // `corridor_schedule`), and caps/refunds premiums for GPT
                // (unmodeled on GPU).
                CycleStep::EnforceTaxLimits => has_enforce_tax_limits = true,
                // Diagnostic / bookkeeping steps that do not mutate cash flows.
                CycleStep::CalculateSurrenderValue
                | CycleStep::Evaluate7702
                | CycleStep::RecordEndOfPeriod => {}
                // Unmodeled cash-flow / decrement steps must reject.
                CycleStep::DeductSurrenderCharges | CycleStep::ApplyOtherDecrements => {
                    return Err("unmodeled cycle step");
                }
            }
        }
        if let Some(super::tax7702::TaxQualificationSpec {
            test,
            statutory_interest_rate: _,
            mortality_basis: _,
        }) = tax_qualification
        {
            match test {
                super::tax7702::TaxQualificationTest::CVAT => {}
                super::tax7702::TaxQualificationTest::GPT => {
                    if has_enforce_tax_limits {
                        return Err("IRC 7702 GPT premium cap");
                    }
                }
            }
        }

        let has_pf_nlg = nlg.as_ref().is_some_and(|n| {
            n.enabled && matches!(n.nlg_type, super::nlg::NlgType::PremiumFunding)
        });
        let mut expected_steps = Vec::with_capacity(10);
        expected_steps.push(CycleStep::ApplyLapse);
        expected_steps.push(CycleStep::ApplyPremium);
        if has_pf_nlg {
            expected_steps.push(CycleStep::EvaluateNoLapseGuarantee);
        }
        expected_steps.extend_from_slice(&[
            CycleStep::DeductExpenseCharges,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::CreditInterest,
        ]);
        if loan_spec.is_some() {
            expected_steps.push(CycleStep::MaintainPolicyLoan);
        }
        expected_steps.push(CycleStep::ApplyMortality);
        if core_steps != expected_steps {
            return Err("non-standard cycle step order");
        }
        Ok(required)
    }

    /// Check whether this product can run on a specific compiled kernel in
    /// [`actuarial_math::gpu::KernelRegistry`], returning `None` only when
    /// [`Self::required_gpu_mechanics`] succeeds AND every required mechanic is
    /// supported by `kernel_id`.
    pub fn gpu_kernel_unsupported_reason_for(
        &self,
        kernel_id: actuarial_math::gpu::KernelId,
    ) -> Option<&'static str> {
        let required = match self.required_gpu_mechanics() {
            Ok(req) => req,
            Err(reason) => return Some(reason),
        };
        if actuarial_math::gpu::KernelRegistry::supports_all_mechanics(kernel_id, &required)
            .is_err()
        {
            return Some("required mechanic not supported by target GPU kernel");
        }
        None
    }

    /// Exhaustive allow-list compatibility gate for the default `UlStandard`
    /// GPU kernel, backed by [`Self::required_gpu_mechanics`] and
    /// [`actuarial_math::gpu::KernelRegistry`].
    pub fn gpu_kernel_unsupported_reason(&self) -> Option<&'static str> {
        self.gpu_kernel_unsupported_reason_for(actuarial_math::gpu::KernelId::UlStandard)
    }

    /// Exhaustive compile-time allow-list returning the [`actuarial_math::gpu::MechanicId`]s
    /// required to value an Indexed Universal Life product on `KernelId::Iul`
    /// (`#446` D6).
    ///
    /// Destructures `UniversalLifeProduct`, `IndexedCrediting`, and every
    /// `IndexSegmentConfig` without wildcards so newly added product or IUL
    /// features fail compilation until GPU eligibility is explicitly decided.
    pub fn iul_required_gpu_mechanics(
        &self,
    ) -> Result<Vec<actuarial_math::gpu::MechanicId>, &'static str> {
        use crate::fund_bucket::{
            ChargeDeductionStrategy, EligibleValueMethod, IndexSegmentConfig,
        };
        use actuarial_math::gpu::{IUL_MAX_TERM_MONTHS, MechanicId};

        let Self {
            product_id: _,
            issue_age: _,
            face_amount: _,
            target_premium: _,
            minimum_premium: _,
            maturity_age: _,
            characteristics: _,
            vm20_reserving_category: _,
            vm20_category_overridden: _,
            corridor_factors,
            coi_table_name: _,
            resolved_tables_current: _,
            resolved_tables_guaranteed: _,
            guaranteed_interest_rate: _,
            guaranteed_rate_monthly: _,
            coi_rate_convention: _,
            expense_charges,
            charges,
            basic_nlg,
            db_option,
            surrender_schedule,
            premium_mode,
            cycle_steps,
            nlg,
            loan_spec,
            withdrawal_spec,
            tax_qualification,
            tiered_coi,
            banded_coi,
            separate_account_options,
            vul_default_proxy,
            indexed_crediting,
        } = self;

        let Some(ic) = indexed_crediting.as_ref() else {
            return Err("KernelId::Iul requires [indexed_crediting]");
        };
        let IndexedCrediting {
            holding_rate_annual,
            buy_in_delay_months,
            charge_strategy,
            strategies,
            index_map: _,
        } = ic;

        if !holding_rate_annual.is_finite() || *holding_rate_annual < 0.0 {
            return Err("negative or non-finite IUL holding_rate_annual");
        }
        if *buy_in_delay_months > 1 {
            return Err("IUL buy_in_delay_months > 1 not supported on KernelId::Iul");
        }
        match charge_strategy {
            ChargeDeductionStrategy::FixedFirst | ChargeDeductionStrategy::ProRata => {}
            ChargeDeductionStrategy::Ordered
            | ChargeDeductionStrategy::Fifo
            | ChargeDeductionStrategy::Lifo => {
                return Err("unsupported IUL ChargeDeductionStrategy for KernelId::Iul");
            }
        }
        if strategies.is_empty() || strategies.len() > 2 {
            return Err("KernelId::Iul supports 1 or 2 indexed segment strategies");
        }
        let mut alloc_sum = 0.0_f64;
        let mut first_elig: Option<EligibleValueMethod> = None;
        for (
            IndexSegmentConfig {
                term_months,
                cap,
                par_rate,
                floor,
                index_id,
                buy_in_delay_months: seg_delay,
                eligible_value_method,
            },
            share,
        ) in strategies
        {
            // F9 / E7: `KernelId::Iul` feeds a single `AssetClass::Equity`
            // return stream; reject any strategy whose `index_id` (via
            // `index_map` or directly) does not resolve to `AssetClass::Equity`.
            if ic.asset_class_for(index_id) != Some(AssetClass::Equity) {
                return Err("non-equity IUL index_id/index_map not supported on KernelId::Iul");
            }
            if *term_months == 0 || *term_months > IUL_MAX_TERM_MONTHS {
                return Err("IUL segment term_months outside GPU range (1..=24)");
            }
            if !cap.is_finite()
                || !par_rate.is_finite()
                || !floor.is_finite()
                || *par_rate < 0.0
                || *floor > *cap
            {
                return Err("invalid IUL segment cap/par/floor parameters");
            }
            if *seg_delay != *buy_in_delay_months {
                return Err("per-strategy buy_in_delay_months mismatch on KernelId::Iul");
            }
            if !share.is_finite() || *share < 0.0 {
                return Err("negative or non-finite IUL strategy allocation");
            }
            alloc_sum += *share;
            match eligible_value_method {
                EligibleValueMethod::DepositAmount | EligibleValueMethod::AverageMonthly => {}
            }
            if let Some(prev) = first_elig {
                if prev != *eligible_value_method {
                    return Err("mixed EligibleValueMethod across strategies on KernelId::Iul");
                }
            } else {
                first_elig = Some(*eligible_value_method);
            }
        }
        if (alloc_sum - 1.0).abs() > 1e-6 {
            return Err("IUL strategy allocations must sum to 1.0");
        }

        if corridor_factors.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return Err("negative or non-finite corridor_factors on KernelId::Iul");
        }
        if corridor_factors
            .windows(2)
            .any(|w| (w[0] - w[1]).abs() > 1e-12)
        {
            return Err("age-varying corridor_factors table unmodeled on KernelId::Iul");
        }

        match db_option {
            DeathBenefitOption::LevelA | DeathBenefitOption::IncreasingB => {}
            DeathBenefitOption::ReturnOfPremiumC => {
                return Err("ReturnOfPremium (Option C) death benefit unmodeled on KernelId::Iul");
            }
        }
        {
            let super::charges::SurrenderChargeSchedule {
                charges: sc_charges,
                is_percentage,
            } = surrender_schedule;
            if !sc_charges.is_empty() {
                if !*is_percentage {
                    return Err("flat-dollar surrender charge schedule unmodeled on KernelId::Iul");
                }
                if sc_charges.iter().any(|r| !r.is_finite() || *r < 0.0) {
                    return Err("negative or non-finite surrender charge rate");
                }
                if sc_charges.iter().skip(8).any(|&r| r > 0.0) {
                    return Err("surrender charge schedule exceeds 8-year KernelId::Iul slots");
                }
            }
        }
        {
            let super::charges::ExpenseCharges {
                per_policy_monthly,
                premium_load_percent,
                per_unit_monthly,
            } = expense_charges;
            if [
                *per_policy_monthly,
                *premium_load_percent,
                *per_unit_monthly,
            ]
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0)
            {
                return Err("negative or non-finite expense charge");
            }
            for charge in charges {
                let super::charges::Charge {
                    name: _,
                    amount,
                    guaranteed_amount,
                    frequency,
                    basis,
                    schedule,
                    guaranteed_schedule,
                } = charge;
                if !amount.is_finite()
                    || *amount < 0.0
                    || !guaranteed_amount.is_finite()
                    || *guaranteed_amount < 0.0
                    || schedule
                        .as_ref()
                        .is_some_and(|s| s.iter().any(|v| !v.is_finite() || *v < 0.0))
                    || guaranteed_schedule
                        .as_ref()
                        .is_some_and(|s| s.iter().any(|v| !v.is_finite() || *v < 0.0))
                {
                    return Err("negative or non-finite structured charge");
                }
                if schedule.as_ref().is_some_and(|s| s.len() > 1)
                    || guaranteed_schedule.as_ref().is_some_and(|s| s.len() > 1)
                {
                    return Err("duration-varying IUL charge schedule requires FullEngine");
                }
                match (frequency, basis) {
                    (super::charges::ChargeFrequency::Annual, _) => {
                        return Err("annual-frequency IUL structured charge requires FullEngine");
                    }
                    (
                        super::charges::ChargeFrequency::PerPremium,
                        super::charges::ChargeBasis::Flat
                        | super::charges::ChargeBasis::PerThousand
                        | super::charges::ChargeBasis::PercentOfAV,
                    ) => {
                        return Err("per-premium non-PercentOfPremium structured charge");
                    }
                    (
                        super::charges::ChargeFrequency::Monthly,
                        super::charges::ChargeBasis::Flat
                        | super::charges::ChargeBasis::PerThousand
                        | super::charges::ChargeBasis::PercentOfPremium
                        | super::charges::ChargeBasis::PercentOfAV,
                    )
                    | (
                        super::charges::ChargeFrequency::PerPremium,
                        super::charges::ChargeBasis::PercentOfPremium,
                    ) => {}
                }
            }
        }
        if *premium_mode == 0 || !12u32.is_multiple_of(*premium_mode) {
            return Err("non-divisible premium mode");
        }
        if loan_spec.is_some()
            || withdrawal_spec.is_some()
            || nlg.as_ref().is_some_and(|n| n.enabled)
            || basic_nlg.is_some()
            || tax_qualification.is_some()
            || tiered_coi.is_some()
            || banded_coi.is_some()
            || !separate_account_options.is_empty()
            || vul_default_proxy.is_some()
        {
            return Err(
                "loans/withdrawals/NLG/7702/banded-COI/VUL riders not yet modeled on KernelId::Iul",
            );
        }

        let mut core_steps: Vec<CycleStep> = Vec::with_capacity(cycle_steps.len());
        for &step in cycle_steps {
            match step {
                CycleStep::ApplyLapse
                | CycleStep::ApplyPremium
                | CycleStep::DeductExpenseCharges
                | CycleStep::CalculateDeathBenefit
                | CycleStep::CalculateNAAR
                | CycleStep::DeductCOI
                | CycleStep::CreditInterest
                | CycleStep::ApplyMortality => core_steps.push(step),
                CycleStep::EnforceTaxLimits
                | CycleStep::CalculateSurrenderValue
                | CycleStep::Evaluate7702
                | CycleStep::RecordEndOfPeriod => {}
                CycleStep::EvaluateNoLapseGuarantee
                | CycleStep::MaintainPolicyLoan
                | CycleStep::ProcessWithdrawal
                | CycleStep::DeductSurrenderCharges
                | CycleStep::ApplyOtherDecrements => {
                    return Err("unmodeled cycle step on KernelId::Iul");
                }
            }
        }
        let standard_cycle = [
            CycleStep::ApplyLapse,
            CycleStep::ApplyPremium,
            CycleStep::DeductExpenseCharges,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::CreditInterest,
            CycleStep::ApplyMortality,
        ];
        let accumulation_cycle = [
            CycleStep::ApplyPremium,
            CycleStep::DeductExpenseCharges,
            CycleStep::CreditInterest,
            CycleStep::CalculateDeathBenefit,
            CycleStep::CalculateNAAR,
            CycleStep::DeductCOI,
            CycleStep::ApplyMortality,
            CycleStep::ApplyLapse,
        ];
        if core_steps != standard_cycle && core_steps != accumulation_cycle {
            return Err("non-standard cycle step order on KernelId::Iul");
        }

        Ok(MechanicId::ALL_IUL.to_vec())
    }

    /// Exhaustive allow-list compatibility gate for `KernelId::Iul` (`#446` D6).
    pub fn iul_gpu_kernel_unsupported_reason(&self) -> Option<&'static str> {
        let required = match self.iul_required_gpu_mechanics() {
            Ok(req) => req,
            Err(reason) => return Some(reason),
        };
        if actuarial_math::gpu::KernelRegistry::supports_all_mechanics(
            actuarial_math::gpu::KernelId::Iul,
            &required,
        )
        .is_err()
        {
            return Some("required IUL mechanic not supported by KernelId::Iul");
        }
        None
    }
}

impl UniversalLifeProduct {
    /// Create a new Universal Life product with required fields
    pub fn new(
        product_id: impl Into<String>,
        issue_age: u32,
        face_amount: f64,
        target_premium: f64,
    ) -> Self {
        Self {
            product_id: product_id.into(),
            issue_age,
            face_amount,
            target_premium,
            minimum_premium: target_premium * 0.5,
            db_option: DeathBenefitOption::LevelA,
            corridor_factors: Arc::from(vec![2.5; 122]), // default uniform factor, ages 0-121
            coi_table_name: String::new(),
            resolved_tables_current: HashMap::new(),
            resolved_tables_guaranteed: HashMap::new(),
            expense_charges: ExpenseCharges::default(),
            charges: Vec::new(),
            surrender_schedule: SurrenderChargeSchedule::default(),
            guaranteed_interest_rate: 0.04,
            guaranteed_rate_monthly: actuarial_math::common::det_math::compound_monthly_rate(0.04),
            coi_rate_convention: CoiRateConvention::default(),
            premium_mode: 12,
            cycle_steps: CycleStep::standard_ul_cycle(),
            characteristics: HashMap::new(),
            nlg: None,
            basic_nlg: None,
            loan_spec: None,
            maturity_age: 121,
            withdrawal_spec: None,
            tax_qualification: None,
            tiered_coi: None,
            banded_coi: None,
            separate_account_options: Vec::new(),
            vul_default_proxy: None,
            indexed_crediting: None,
            vm20_reserving_category: Vm20ReservingCategory::AllOther,
            vm20_category_overridden: false,
        }
    }

    /// Explicitly set the product's [`Vm20ReservingCategory`] override.
    pub fn with_vm20_reserving_category(mut self, category: Vm20ReservingCategory) -> Self {
        self.vm20_reserving_category = category;
        self.vm20_category_overridden = true;
        self
    }

    /// Net-of-expense annual return per asset class from the separate-account
    /// menu (`vul_net_rate(gross, expense) = (1+gross)/(1+expense)−1`). Empty for
    /// non-VUL products. The ALM folds the per-option expense into these net
    /// returns so the cycle's `weighted_monthly_return` needs no per-option
    /// expense knowledge. Multiplicative so the outer (annual) and inner (monthly)
    /// netting agree exactly.
    pub fn net_returns_by_class(&self) -> HashMap<AssetClass, f64> {
        self.separate_account_options
            .iter()
            .map(|o| {
                (
                    o.class,
                    vul_net_rate(o.gross_return_annual, o.expense_annual),
                )
            })
            .collect()
    }

    /// Set minimum premium
    pub fn with_minimum_premium(mut self, amount: f64) -> Self {
        self.minimum_premium = amount;
        self
    }

    /// Set death benefit option
    pub fn with_db_option(mut self, option: DeathBenefitOption) -> Self {
        self.db_option = option;
        self
    }

    /// Set a uniform corridor factor for all attained ages
    pub fn with_corridor_factor(mut self, factor: f64) -> Self {
        self.corridor_factors = Arc::from(vec![factor; 122]);
        self
    }

    /// Set corridor factors by attained age (index 0 = age 0, etc.)
    pub fn with_corridor_factors(mut self, factors: Vec<f64>) -> Self {
        self.corridor_factors = Arc::from(factors);
        self
    }

    /// Set COI table name
    pub fn with_coi_table(mut self, name: impl Into<String>) -> Self {
        self.coi_table_name = name.into();
        self
    }

    /// Set expense charges (legacy convenience).
    ///
    /// Internally converts to `Vec<Charge>` via `to_charges()`.
    pub fn with_expense_charges(mut self, expense_charges: ExpenseCharges) -> Self {
        self.charges = expense_charges.to_charges();
        self.expense_charges = expense_charges;
        self
    }

    /// Set product charges directly.
    ///
    /// Each `Charge` carries its own frequency and basis — this is the
    /// preferred way to define charges for new products.
    pub fn with_charges(mut self, charges: Vec<Charge>) -> Self {
        self.charges = charges;
        self
    }

    /// Set surrender schedule
    pub fn with_surrender_schedule(mut self, schedule: SurrenderChargeSchedule) -> Self {
        self.surrender_schedule = schedule;
        self
    }

    /// Set guaranteed interest rate. Also recomputes the cached
    /// `guaranteed_rate_monthly` so the engine's hot path doesn't need
    /// to re-derive it per cycle.
    pub fn with_guaranteed_rate(mut self, rate: f64) -> Self {
        self.guaranteed_interest_rate = rate;
        self.guaranteed_rate_monthly =
            actuarial_math::common::det_math::compound_monthly_rate(rate);
        self
    }

    /// Set COI rate convention (how annual rates are converted to monthly)
    pub fn with_coi_rate_convention(mut self, convention: CoiRateConvention) -> Self {
        self.coi_rate_convention = convention;
        self
    }

    /// Set premium mode
    pub fn with_premium_mode(mut self, mode: u32) -> Self {
        self.premium_mode = mode;
        self
    }

    /// Set the maturity age (default 121). Policies project until
    ///  reaches this value; the maturity benefit is paid at that point.
    pub fn with_maturity_age(mut self, age: u32) -> Self {
        self.maturity_age = age;
        self
    }

    /// Set custom cycle steps
    pub fn with_cycle_steps(mut self, steps: Vec<CycleStep>) -> Self {
        self.cycle_steps = steps;
        self
    }

    /// Get the resolved table name for a given role and projection basis.
    pub fn resolved_table(&self, role: &str, basis: ProjectionBasis) -> Option<&str> {
        let map = match basis {
            ProjectionBasis::Current => &self.resolved_tables_current,
            ProjectionBasis::Guaranteed => &self.resolved_tables_guaranteed,
        };
        map.get(role).map(|s| s.as_str())
    }
}

// ============================================================================
// Variable Universal Life Product
// ============================================================================

/// Sub-account allocation for VUL
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubAccountAllocation {
    /// Sub-account identifier
    pub account_id: String,
    /// Allocation percentage (0.0 to 1.0)
    pub allocation: f64,
}

/// Variable Universal Life product specification
#[derive(Debug, Clone)]
pub struct VariableUniversalLifeProduct {
    /// Base UL product fields
    pub base: UniversalLifeProduct,
    /// Sub-account allocations (must sum to 1.0)
    pub allocations: Vec<SubAccountAllocation>,
    /// Separate account expense ratio (annual)
    pub separate_account_expense: f64,
    /// Mortality and expense risk charge (annual)
    pub me_risk_charge: f64,
}

impl VariableUniversalLifeProduct {
    /// Create a new VUL product
    pub fn new(
        product_id: impl Into<String>,
        issue_age: u32,
        face_amount: f64,
        target_premium: f64,
    ) -> Self {
        let mut base =
            UniversalLifeProduct::new(product_id, issue_age, face_amount, target_premium);
        base.cycle_steps = CycleStep::standard_vul_cycle();

        Self {
            base,
            allocations: vec![],
            separate_account_expense: 0.0025, // 25 bps
            me_risk_charge: 0.009,            // 90 bps
        }
    }

    /// Add a sub-account allocation
    pub fn with_allocation(mut self, account_id: impl Into<String>, allocation: f64) -> Self {
        self.allocations.push(SubAccountAllocation {
            account_id: account_id.into(),
            allocation,
        });
        self
    }

    /// Set separate account expense
    pub fn with_separate_account_expense(mut self, expense: f64) -> Self {
        self.separate_account_expense = expense;
        self
    }

    /// Set M&E risk charge
    pub fn with_me_risk_charge(mut self, charge: f64) -> Self {
        self.me_risk_charge = charge;
        self
    }

    /// Validate that allocations sum to 1.0
    pub fn validate_allocations(&self) -> ActuarialResult<()> {
        if self.allocations.is_empty() {
            return Ok(()); // Empty allocations is valid (uses general account)
        }

        let total: f64 = self.allocations.iter().map(|a| a.allocation).sum();
        if (total - 1.0).abs() > 1e-6 {
            return Err(ActuarialError::FlexibleProduct(format!(
                "Sub-account allocations must sum to 1.0, got {}",
                total
            )));
        }
        Ok(())
    }

    /// Calculate total annual expense ratio for separate accounts
    pub fn total_expense_ratio(&self) -> f64 {
        self.separate_account_expense + self.me_risk_charge
    }
}

#[cfg(test)]
mod gpu_allowlist_nested_tests {
    use super::*;
    use crate::charges::{Charge, ChargeBasis, ChargeFrequency, SurrenderChargeSchedule};
    use crate::nlg::{NlgType, NoLapseGuaranteeSpec, ShadowAccountSpec};
    use crate::product_config::NlgTestFrequency;
    use crate::types::CoiRateConvention;

    fn base_shadow_product() -> UniversalLifeProduct {
        let mut p = UniversalLifeProduct::new("UL_SHADOW", 45, 250_000.0, 2_400.0);
        let conv = p.coi_rate_convention;
        p.nlg = Some(NoLapseGuaranteeSpec {
            enabled: true,
            nlg_type: NlgType::ShadowAccount,
            catch_up_allowed: false,
            test_frequency: NlgTestFrequency::Monthly,
            accumulate_with_interest: false,
            accumulation_rate_monthly: 0.0,
            schedule_table_name: String::new(),
            shadow_accounts: vec![ShadowAccountSpec {
                name: "primary".to_string(),
                charges: Vec::new(),
                coi_table_name: String::new(),
                coi_rate_convention: conv,
                credited_rate_schedule: vec![0.04, 0.04],
                grace_period_months: 0,
            }],
            cg_buckets: None,
            guarantee_months: None,
        });
        p
    }

    #[test]
    fn nested_shadow_account_specs_are_inspected_and_rejected_when_unmodeled() {
        let flat = base_shadow_product();
        assert_eq!(flat.gpu_kernel_unsupported_reason(), None);

        // Graded shadow account credited rate schedule
        let mut graded = base_shadow_product();
        graded.nlg.as_mut().unwrap().shadow_accounts[0].credited_rate_schedule = vec![0.05, 0.03];
        assert_eq!(
            graded.gpu_kernel_unsupported_reason(),
            Some("shadow account graded credited rate schedule")
        );

        // Shadow account custom charges
        let mut custom_chg = base_shadow_product();
        custom_chg.nlg.as_mut().unwrap().shadow_accounts[0]
            .charges
            .push(Charge::new("shadow_fee", 5.0));
        assert_eq!(
            custom_chg.gpu_kernel_unsupported_reason(),
            Some("shadow account custom charges")
        );

        // Shadow account separate COI table
        let mut sep_coi = base_shadow_product();
        sep_coi.nlg.as_mut().unwrap().shadow_accounts[0].coi_table_name = "shadow_coi".into();
        assert_eq!(
            sep_coi.gpu_kernel_unsupported_reason(),
            Some("shadow account separate COI table")
        );

        // Shadow account distinct COI rate convention
        let mut diff_conv = base_shadow_product();
        diff_conv.nlg.as_mut().unwrap().shadow_accounts[0].coi_rate_convention =
            CoiRateConvention::Compound;
        assert_eq!(
            diff_conv.gpu_kernel_unsupported_reason(),
            Some("shadow account distinct COI rate convention")
        );

        // Shadow account grace period
        let mut grace = base_shadow_product();
        grace.nlg.as_mut().unwrap().shadow_accounts[0].grace_period_months = 2;
        assert_eq!(
            grace.gpu_kernel_unsupported_reason(),
            Some("shadow account grace period")
        );

        // Shadow account finite guarantee period
        let mut finite = base_shadow_product();
        finite.nlg.as_mut().unwrap().guarantee_months = Some(240);
        assert_eq!(
            finite.gpu_kernel_unsupported_reason(),
            Some("shadow account finite guarantee period")
        );
    }

    #[test]
    fn nested_charge_and_surrender_edge_cases_are_rejected() {
        let mut per_prem_flat = UniversalLifeProduct::new("UL_PPF", 45, 250_000.0, 2_400.0);
        per_prem_flat.charges.push(
            Charge::new("per_prem_flat", 10.0)
                .with_frequency(ChargeFrequency::PerPremium)
                .with_basis(ChargeBasis::Flat),
        );
        assert_eq!(
            per_prem_flat.gpu_kernel_unsupported_reason(),
            Some("per-premium non-PercentOfPremium structured charge")
        );

        let mut neg_charge = UniversalLifeProduct::new("UL_NEG_CHG", 45, 250_000.0, 2_400.0);
        neg_charge.charges.push(Charge::new("bonus_credit", -5.0));
        assert_eq!(
            neg_charge.gpu_kernel_unsupported_reason(),
            Some("negative or non-finite structured charge")
        );

        let mut neg_sc = UniversalLifeProduct::new("UL_NEG_SC", 45, 250_000.0, 2_400.0);
        neg_sc.surrender_schedule = SurrenderChargeSchedule::percentage(vec![0.05, -0.01]);
        assert_eq!(
            neg_sc.gpu_kernel_unsupported_reason(),
            Some("negative or non-finite surrender charge rate")
        );
    }
}
