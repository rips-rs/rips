//! The deferred annuity's product declaration (`spec/variable-annuity` D-1):
//! the separate-account menu, the GMDB and GLWB riders, the surrender-charge
//! schedule and the rebalancing cadence, with their validation. The month is
//! `policy_month::deferred_annuity::DeferredAnnuityFamily`, stepped by the policy-month driver
//! (`spec/va-driver`).

use std::collections::HashMap;

use crate::error::{ActuarialError, ActuarialResult};
use crate::scenario::AssetClass;

/// One separate-account investment option on the product's menu (FR-1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeparateAccountOption {
    pub class: AssetClass,
    /// Annual fund expense, inside the option's unit economics.
    pub expense_annual: f64,
    /// Annual gross return on the deterministic menu.
    pub gross_return_annual: f64,
}

/// How a rider's guaranteed benefit base evolves on contract anniversaries or
/// reset cadences (`spec/va-rider-extensions` FR-1).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BenefitBaseGrowth {
    /// Static return-of-premium base (no automatic growth).
    #[default]
    ReturnOfPremium,
    /// Compound annual roll-up: `base *= 1.0 + rate` on each contract
    /// anniversary after year 1 while stop conditions allow.
    RollUp {
        rate: f64,
        /// Optional cap expressed as a multiple of the initial benefit base
        /// (e.g., `2.0` = 200% of initial base).
        cap_multiple: Option<f64>,
        /// Optional attained age at which roll-ups stop.
        stop_age: Option<u32>,
        /// If `true`, roll-ups stop once any withdrawal has been taken.
        stop_on_withdrawal: bool,
    },
    /// Periodic ratchet to account value: `base = base.max(account_value)`.
    StepUp {
        frequency: FeeFrequency,
        /// Optional attained age at which step-ups stop.
        stop_age: Option<u32>,
    },
    /// Greater of compound annual roll-up and annual account-value ratchet.
    GreaterOf {
        rollup_rate: f64,
        cap_multiple: Option<f64>,
        stop_age: Option<u32>,
        stop_on_withdrawal: bool,
    },
}

impl BenefitBaseGrowth {
    /// Validate growth parameters (`spec/va-rider-extensions` FR-1).
    pub fn validate(&self, label: &str) -> ActuarialResult<()> {
        let bad = |msg: String| ActuarialError::Validation(format!("{label}: {msg}"));
        let check_rate = |r: f64| -> ActuarialResult<()> {
            if !r.is_finite() || r < 0.0 || r > 1.0 {
                return Err(bad(format!("growth roll-up rate {r} outside [0, 1]")));
            }
            Ok(())
        };
        let check_cap = |cap: Option<f64>| -> ActuarialResult<()> {
            if let Some(m) = cap
                && (!m.is_finite() || m < 1.0)
            {
                return Err(bad(format!("growth cap_multiple {m} must be >= 1.0")));
            }
            Ok(())
        };
        let check_age = |age: Option<u32>| -> ActuarialResult<()> {
            if let Some(a) = age
                && a > 120
            {
                return Err(bad(format!("growth stop_age {a} is not an age")));
            }
            Ok(())
        };
        match *self {
            Self::ReturnOfPremium => Ok(()),
            Self::RollUp {
                rate,
                cap_multiple,
                stop_age,
                ..
            } => {
                check_rate(rate)?;
                check_cap(cap_multiple)?;
                check_age(stop_age)
            }
            Self::StepUp { stop_age, .. } => check_age(stop_age),
            Self::GreaterOf {
                rollup_rate,
                cap_multiple,
                stop_age,
                ..
            } => {
                check_rate(rollup_rate)?;
                check_cap(cap_multiple)?;
                check_age(stop_age)
            }
        }
    }

    /// Apply this growth rule to `base` in `policy_month`.
    ///
    /// Never fires in policy month 1 (issue month opens the contract; growth
    /// begins at the first cadence/anniversary after issue).
    #[expect(clippy::too_many_arguments)]
    pub fn apply(
        &self,
        base: f64,
        account_value: f64,
        initial_base: f64,
        policy_month: u32,
        is_anniversary: bool,
        attained_age: u32,
        has_withdrawn: bool,
        rate_override: Option<f64>,
    ) -> f64 {
        if policy_month <= 1 {
            return base;
        }
        let apply_rollup = |r: f64,
                            cap_multiple: Option<f64>,
                            stop_age: Option<u32>,
                            stop_on_withdrawal: bool|
         -> f64 {
            if base <= 0.0
                || stop_age.is_some_and(|a| attained_age >= a)
                || (stop_on_withdrawal && has_withdrawn)
            {
                return base;
            }
            let eff = rate_override.filter(|v| *v > 0.0).unwrap_or(r);
            let mut next = base * (1.0 + eff);
            if let Some(m) = cap_multiple
                && initial_base > 0.0
            {
                next = next.min(initial_base * m);
            }
            next.max(base)
        };
        match *self {
            Self::ReturnOfPremium => base,
            Self::RollUp {
                rate,
                cap_multiple,
                stop_age,
                stop_on_withdrawal,
            } => {
                if !is_anniversary {
                    return base;
                }
                apply_rollup(rate, cap_multiple, stop_age, stop_on_withdrawal)
            }
            Self::StepUp {
                frequency,
                stop_age,
            } => {
                if !frequency.falls_due(policy_month) || stop_age.is_some_and(|a| attained_age >= a)
                {
                    return base;
                }
                base.max(account_value)
            }
            Self::GreaterOf {
                rollup_rate,
                cap_multiple,
                stop_age,
                stop_on_withdrawal,
            } => {
                if !is_anniversary {
                    return base;
                }
                let ru = apply_rollup(rollup_rate, cap_multiple, stop_age, stop_on_withdrawal);
                let su = if stop_age.is_some_and(|a| attained_age >= a) {
                    base
                } else {
                    base.max(account_value)
                };
                ru.max(su)
            }
        }
    }
}

/// Which dollar base a rider fee rate is multiplied against
/// (`spec/va-rider-extensions` FR-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FeeBasis {
    /// Charged on the rider's guaranteed benefit base (lifelib / `VA_GLWB` default).
    #[default]
    BenefitBase,
    /// Charged on current account value (VAMC / AV-based rider charges).
    AccountValue,
}

impl FeeBasis {
    /// Parse the mapping file's spelling.
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "benefit_base" => Some(Self::BenefitBase),
            "account_value" => Some(Self::AccountValue),
            _ => None,
        }
    }

    /// The dollar amount the rider fee rate multiplies.
    #[inline]
    pub fn dollar_base(self, benefit_base: f64, account_value: f64) -> f64 {
        match self {
            Self::BenefitBase => benefit_base,
            Self::AccountValue => account_value,
        }
    }
}

/// The GMDB rider, when elected (DEC-6, `spec/va-rider-extensions` FR-1/FR-2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GmdbSpec {
    /// Annual rider fee rate; 0 charges nothing.
    pub fee_rate: f64,
    /// Assessment cadence (default `Monthly` for backward compatibility).
    pub fee_frequency: FeeFrequency,
    /// Fee dollar basis (default `BenefitBase` for backward compatibility).
    pub fee_basis: FeeBasis,
    /// Benefit-base growth rule (default `ReturnOfPremium`).
    pub growth: BenefitBaseGrowth,
}

impl GmdbSpec {
    /// Convenience constructor for a static return-of-premium GMDB billed
    /// monthly on the benefit base (the original `spec/variable-annuity` shape).
    pub const fn rop(fee_rate: f64) -> Self {
        Self {
            fee_rate,
            fee_frequency: FeeFrequency::Monthly,
            fee_basis: FeeBasis::BenefitBase,
            growth: BenefitBaseGrowth::ReturnOfPremium,
        }
    }
}

/// How often a rider fee is assessed (`spec/glwb-rider` FR-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FeeFrequency {
    Monthly,
    #[default]
    Quarterly,
    Annual,
}

impl FeeFrequency {
    /// How many times a year the fee is charged — the divisor on the annual
    /// rate.
    pub const fn per_year(self) -> f64 {
        match self {
            Self::Monthly => 12.0,
            Self::Quarterly => 4.0,
            Self::Annual => 1.0,
        }
    }

    /// Whether this policy month opens one of the periods.
    pub const fn falls_due(self, policy_month: u32) -> bool {
        let since_issue = policy_month.saturating_sub(1);
        match self {
            Self::Monthly => true,
            Self::Quarterly => since_issue.is_multiple_of(3),
            Self::Annual => since_issue.is_multiple_of(12),
        }
    }

    /// Parse the mapping file's spelling.
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "monthly" => Some(Self::Monthly),
            "quarterly" => Some(Self::Quarterly),
            "annual" => Some(Self::Annual),
            _ => None,
        }
    }
}

/// The guaranteed lifetime or finite-balance withdrawal benefit, when elected
/// (`spec/glwb-rider` FR-1, `spec/va-rider-extensions` FR-1..FR-3).
#[derive(Debug, Clone, PartialEq)]
pub struct GlwbSpec {
    /// Annual fee rate on `fee_basis`.
    pub fee_rate: f64,
    pub fee_frequency: FeeFrequency,
    /// Fee dollar basis (default `BenefitBase`).
    pub fee_basis: FeeBasis,
    /// Benefit-base growth rule applied to `gwb` (default `ReturnOfPremium`).
    pub growth: BenefitBaseGrowth,
    /// When `true`, models a finite-balance GMWB (`spec/va-rider-extensions`
    /// FR-3): `gwb` is the withdrawal-rate base while a separate `gmwb_balance`
    /// pool tracks remaining guaranteed cumulative withdrawals.
    pub finite_balance: bool,
    /// Attained age at which the guaranteed stream begins.
    pub withdrawal_start_age: u32,
    /// Issue age at or above which the guarantee runs for life (GLWB mode).
    pub for_life_min_age: u32,
    /// `(age_from, pct)` ascending: the guaranteed percentage is the last row
    /// at or below the attained age at the FIRST withdrawal, and is fixed
    /// there.
    pub gawa_grid: Vec<(u32, f64)>,
}

impl GlwbSpec {
    /// The guaranteed percentage at an attained age: the last band at or below
    /// it, held above the last band.
    pub fn gawa_pct_at(&self, attained_age: u32) -> f64 {
        self.gawa_grid
            .iter()
            .take_while(|(age_from, _)| *age_from <= attained_age)
            .last()
            .map_or(0.0, |(_, pct)| *pct)
    }
}

/// Guaranteed Minimum Accumulation Benefit (`spec/va-rider-extensions` FR-5).
///
/// At `maturity_month`, if `AV < gmab_base`, the insurer credits a top-up
/// (`gmab_topup = gmab_base - AV`) into account value and rescales subaccounts.
/// If `AV >= gmab_base` and `auto_renew` is `true`, `gmab_base` resets to `AV`
/// and `maturity_month` extends by the rider term.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GmabSpec {
    pub fee_rate: f64,
    pub fee_frequency: FeeFrequency,
    pub fee_basis: FeeBasis,
    pub growth: BenefitBaseGrowth,
    /// Fallback guarantee term in years when a policy carries no explicit
    /// `maturity_date`.
    pub default_term_years: u32,
    /// When `true` and `AV >= gmab_base` at maturity, reset `gmab_base = AV`
    /// and extend `maturity_month` by the original rider term.
    pub auto_renew: bool,
}

/// Guaranteed Minimum Maturity Benefit (`spec/va-rider-extensions` FR-6).
///
/// At `maturity_month`, the contract matures paying `max(AV, gmmb_base)`,
/// releases EOM account value via `av_released_at_maturity`, and retires.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GmmbSpec {
    pub fee_rate: f64,
    pub fee_frequency: FeeFrequency,
    pub fee_basis: FeeBasis,
    pub growth: BenefitBaseGrowth,
    /// Fallback maturity term in years when a policy carries no explicit
    /// `maturity_date`.
    pub default_term_years: u32,
}

/// How a GMIB settles at the annuitization/maturity date
/// (`spec/va-rider-extensions` FR-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GmibSettlement {
    /// Pay actuarial present value `max(AV, gmib_base * r_g * a_T)` at
    /// maturity (`AV` via `maturity_benefit` and `(V_IB - AV).max(0.0)` via
    /// `gmib_payment`), release `av_released_at_maturity`, and retire
    /// (exact match to VAMC `PricerIB*`).
    #[default]
    LumpSumPv,
    /// When ITM (`gmib_base * r_g * a_T > AV`), release `AV` via
    /// `av_released_at_maturity` and convert into a life-contingent payout
    /// stream paying `gmib_base * r_g` annually for life on annuitization
    /// anniversaries via `gmib_payment` (zero AV, zero lapse, zero fees
    /// thereafter); when OTM, mature normally paying `AV`.
    LifeAnnuityStream,
}

impl GmibSettlement {
    /// Parse the mapping file's spelling.
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "lump_sum_pv" => Some(Self::LumpSumPv),
            "life_annuity_stream" => Some(Self::LifeAnnuityStream),
            _ => None,
        }
    }
}

/// Guaranteed Minimum Income Benefit (`spec/va-rider-extensions` FR-7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GmibSpec {
    pub fee_rate: f64,
    pub fee_frequency: FeeFrequency,
    pub fee_basis: FeeBasis,
    pub growth: BenefitBaseGrowth,
    /// Fallback maturity term in years when a policy carries no explicit
    /// `maturity_date`.
    pub default_term_years: u32,
    /// Guaranteed annual interest rate used to compute the guaranteed
    /// annuitization rate `r_g = 1 / a_x(guaranteed_rate)` (VAMC: `0.05`).
    pub guaranteed_rate: f64,
    /// Optional fixed annual discount rate for the market annuity factor `a_T`;
    /// when `None`, uses the block's valuation discount rate.
    pub valuation_discount_rate: Option<f64>,
    /// Settlement mode at maturity (`LumpSumPv` or `LifeAnnuityStream`).
    pub settlement: GmibSettlement,
    /// Fraction of in-the-money survivors electing GMIB annuitization at
    /// maturity (`[0.0, 1.0]`, default `1.0` for 100% optimal exercise / VAMC
    /// parity; audit item C8). Fractional values (`0 < p < 1`) are supported
    /// under `LumpSumPv`; `LifeAnnuityStream` requires `0.0` or `1.0`.
    pub election_rate: f64,
}

/// A variable annuity as the block sees it (FR-1).
#[derive(Debug, Clone, PartialEq)]
pub struct DeferredAnnuitySpec {
    pub product_code: String,
    pub issue_age: u32,
    /// Annual contract M&E, on the account value.
    pub me_rate: f64,
    /// Annual administrative charge, on the account value.
    pub admin_rate: f64,
    /// Surrender charge by policy year, a fraction of the chargeable amount;
    /// zero beyond the schedule (DEC-4).
    pub surrender_charge: Vec<f64>,
    /// The free-withdrawal allowance each policy year, a fraction of the
    /// free-withdrawal base (DEC-5).
    pub free_withdrawal_pct: f64,
    /// `None` = not elected.
    pub gmdb: Option<GmdbSpec>,
    /// `None` = not elected.
    pub glwb: Option<GlwbSpec>,
    /// `None` = not elected (`spec/va-rider-extensions` FR-5).
    pub gmab: Option<GmabSpec>,
    /// `None` = not elected (`spec/va-rider-extensions` FR-6).
    pub gmmb: Option<GmmbSpec>,
    /// `None` = not elected (`spec/va-rider-extensions` FR-7).
    pub gmib: Option<GmibSpec>,
    /// How the account is credited (`spec/fixed-annuity` D-2), read from the
    /// product's declaration.
    pub crediting: Crediting,
    /// The Model #805 minimum guaranteed surrender value (`spec/fixed-annuity`
    /// REQ-204). `None` for a variable annuity; required with a declared
    /// rate.
    pub floor: Option<MgsvTerms>,
}

/// The MGSV's term (`spec/fixed-annuity` REQ-204, R-1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MgsvTerms {
    /// The nonforfeiture rate, annual: the product's, overridable per policy.
    pub nonforfeiture_rate: f64,
}

/// Model #805's share of the net consideration that opens the MGSV (R-1).
pub const MGSV_PREMIUM_SHARE: f64 = 0.875;

/// How a deferred annuity's account value is credited each month
/// (`spec/fixed-annuity` D-2, Q-1): the one step of the month whose
/// arithmetic depends on the product.
#[derive(Debug, Clone, PartialEq)]
pub enum Crediting {
    /// The variable annuity: growth on the separate-account options.
    SeparateAccount {
        options: Vec<SeparateAccountOption>,
        /// **`spec/separate-account-rebalancing` D-1** — how often the split
        /// is reset to the target allocation. `Monthly` (the default) keeps
        /// the blended path, so a product that declares nothing is
        /// byte-identical.
        rebalancing: RebalancingCadence,
    },
    /// A fixed annuity (`spec/fixed-annuity` REQ-201, REQ-202): the declared
    /// rate locked at issue for the guarantee period, then the block's
    /// credited rate, floored at the guaranteed minimum. All rates annual.
    Declared {
        declared_rate: f64,
        gmir: f64,
        guarantee_years: u32,
    },
    /// A Registered Index-Linked Annuity (`spec/rila`, issue #158): term-end
    /// Buffer/Floor/Step/Edge index crediting (can be negative) with optional
    /// AG 54 Hypothetical Portfolio interim value.
    IndexLinked(super::rila::RilaCrediting),
}

impl Crediting {
    /// Whether the account takes the block's credited rate.
    pub fn is_declared(&self) -> bool {
        matches!(self, Self::Declared { .. })
    }

    /// Whether the account uses RILA index-linked crediting.
    pub fn is_index_linked(&self) -> bool {
        matches!(self, Self::IndexLinked(_))
    }
}

/// How often a contract rebalances its separate-account split back to the
/// policyholder's target allocation (`spec/separate-account-rebalancing` D-1).
///
/// A **schedule**, not a rule: drift bands ("rebalance when equity is 5 points
/// off target") are deliberately absent, because no cited contract in the
/// lifelib reference states one, and a band would need its own tolerance and
/// its own anchor. Adding a `Band { tolerance }` arm later costs nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RebalancingCadence {
    /// Every month — today's behaviour, and the default, so a product that
    /// says nothing declares what it already did. Runs the BLENDED path and
    /// allocates no per-subaccount state at all (D-2).
    #[default]
    Monthly,
    /// The contract quarter: policy months 1, 4, 7, 10 from issue.
    ///
    /// Contract, not calendar (OQ-B, answered 2026-09-17). The lifelib source
    /// assesses its own quarterly rider charge on the Contract Quarterly
    /// Anniversary, and RIPS dates every other contract event from issue, so a
    /// calendar anchor would be the one exception — and exceptions in date
    /// arithmetic are where the defects live. The cost: a block rebalances on
    /// twelve different month-ends rather than four.
    Quarterly,
    /// The contract anniversary.
    Annual,
    /// The split is set once, at issue, and the market moves it thereafter.
    /// This is lifelib's own behaviour on the shared reference cell.
    Never,
}

impl RebalancingCadence {
    /// Parse from the mapping file's `params.rebalancing`, case-insensitively.
    ///
    /// `None` for anything else, which the caller turns into a refusal naming
    /// the product and the value. A misspelt cadence must not silently become
    /// the default: `rebalancing = "anual"` reading as `Monthly` would give the
    /// author the exact opposite of what they asked for, every month, with no
    /// signal.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "monthly" => Some(Self::Monthly),
            "quarterly" => Some(Self::Quarterly),
            "annual" => Some(Self::Annual),
            "never" => Some(Self::Never),
            _ => None,
        }
    }

    /// The value a mapping file would state for this cadence.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Monthly => "monthly",
            Self::Quarterly => "quarterly",
            Self::Annual => "annual",
            Self::Never => "never",
        }
    }

    /// Whether a reset falls due in this policy month.
    ///
    /// Month 1 is due under EVERY cadence, including `Never`: that is not a
    /// rebalance but the opening split being established, and a contract that
    /// never rebalances still has to start somewhere.
    pub const fn falls_due(self, policy_month: u32) -> bool {
        match self {
            Self::Monthly => true,
            Self::Quarterly => (policy_month - 1).is_multiple_of(3),
            Self::Annual => (policy_month - 1).is_multiple_of(12),
            Self::Never => policy_month == 1,
        }
    }
}

impl DeferredAnnuitySpec {
    /// FR-1's refusals, on the first step.
    pub fn validate(&self) -> ActuarialResult<()> {
        let bad = |m: String| ActuarialError::Validation(format!("{}: {m}", self.product_code));
        let rate_ok = |r: f64| r.is_finite() && r >= 0.0;
        match &self.crediting {
            Crediting::SeparateAccount { options, .. } => {
                if options.is_empty() {
                    return Err(bad("no investment options".into()));
                }
                for o in options {
                    if !rate_ok(o.expense_annual) {
                        return Err(bad(format!(
                            "{:?}: invalid fund expense {}",
                            o.class, o.expense_annual
                        )));
                    }
                }
                if self.floor.is_some() {
                    return Err(bad("a separate-account crediting declares no MGSV".into()));
                }
            }
            Crediting::Declared {
                declared_rate,
                gmir,
                guarantee_years,
            } => {
                if !rate_ok(*declared_rate) {
                    return Err(bad(format!("declared_rate {declared_rate} is not a rate")));
                }
                if !rate_ok(*gmir) {
                    return Err(bad(format!("gmir {gmir} is not a rate")));
                }
                if *guarantee_years == 0 {
                    return Err(bad("guarantee_years is zero".into()));
                }
                if self.me_rate != 0.0 || self.admin_rate != 0.0 {
                    return Err(bad("a fixed annuity declares no contract charge".into()));
                }
                if self.gmdb.is_some()
                    || self.glwb.is_some()
                    || self.gmab.is_some()
                    || self.gmmb.is_some()
                    || self.gmib.is_some()
                {
                    return Err(bad("a fixed annuity declares no rider".into()));
                }
                match &self.floor {
                    None => return Err(bad("a fixed annuity requires its MGSV terms".into())),
                    Some(f) if !rate_ok(f.nonforfeiture_rate) => {
                        return Err(bad(format!(
                            "nonforfeiture_rate {} is not a rate",
                            f.nonforfeiture_rate
                        )));
                    }
                    Some(_) => {}
                }
            }
            Crediting::IndexLinked(rila) => {
                rila.validate(&self.product_code)?;
                if self.me_rate != 0.0 || self.admin_rate != 0.0 {
                    return Err(bad("a RILA declares no contract charge".into()));
                }
                if self.gmdb.is_some()
                    || self.glwb.is_some()
                    || self.gmab.is_some()
                    || self.gmmb.is_some()
                    || self.gmib.is_some()
                {
                    return Err(bad("a RILA declares no living/death rider".into()));
                }
                if let Some(f) = &self.floor
                    && !rate_ok(f.nonforfeiture_rate)
                {
                    return Err(bad(format!(
                        "nonforfeiture_rate {} is not a rate",
                        f.nonforfeiture_rate
                    )));
                }
            }
        }
        if !rate_ok(self.me_rate) || !rate_ok(self.admin_rate) {
            return Err(bad(format!(
                "invalid contract charge (me_rate={}, admin_rate={})",
                self.me_rate, self.admin_rate
            )));
        }
        if !(0.0..=1.0).contains(&self.free_withdrawal_pct) {
            return Err(bad(format!(
                "free_withdrawal_pct {} outside [0, 1]",
                self.free_withdrawal_pct
            )));
        }
        if let Some(sc) = self
            .surrender_charge
            .iter()
            .find(|s| !(0.0..=1.0).contains(*s))
        {
            return Err(bad(format!("surrender charge {sc} outside [0, 1]")));
        }
        if let Some(g) = &self.gmdb {
            if !rate_ok(g.fee_rate) {
                return Err(bad(format!("invalid GMDB fee {}", g.fee_rate)));
            }
            g.growth.validate(&format!("{}: gmdb", self.product_code))?;
        }
        if let Some(g) = &self.glwb {
            if !(0.0..=1.0).contains(&g.fee_rate) {
                return Err(bad(format!("GLWB fee rate {} outside [0, 1]", g.fee_rate)));
            }
            g.growth.validate(&format!("{}: glwb", self.product_code))?;
            if g.gawa_grid.is_empty() {
                return Err(bad("GLWB is elected with no GAWA grid".into()));
            }
            if g.gawa_grid.windows(2).any(|w| w[0].0 >= w[1].0) {
                return Err(bad(
                    "GLWB GAWA grid must be ascending by age, with no repeats".into(),
                ));
            }
            if let Some((age, pct)) = g.gawa_grid.iter().find(|(_, p)| !(0.0..=1.0).contains(p)) {
                return Err(bad(format!(
                    "GLWB GAWA percentage {pct} at age {age} outside [0, 1]"
                )));
            }
            // A grid that starts above the age the stream begins would leave
            // the first withdrawal with no percentage at all.
            if g.gawa_grid[0].0 > g.withdrawal_start_age {
                return Err(bad(format!(
                    "GLWB GAWA grid starts at age {} but withdrawals begin at {}",
                    g.gawa_grid[0].0, g.withdrawal_start_age
                )));
            }
        }
        if let Some(g) = &self.gmab {
            if !(0.0..=1.0).contains(&g.fee_rate) {
                return Err(bad(format!("GMAB fee rate {} outside [0, 1]", g.fee_rate)));
            }
            if g.default_term_years == 0 {
                return Err(bad("GMAB default_term_years must be > 0".into()));
            }
            g.growth.validate(&format!("{}: gmab", self.product_code))?;
        }
        if let Some(g) = &self.gmmb {
            if !(0.0..=1.0).contains(&g.fee_rate) {
                return Err(bad(format!("GMMB fee rate {} outside [0, 1]", g.fee_rate)));
            }
            if g.default_term_years == 0 {
                return Err(bad("GMMB default_term_years must be > 0".into()));
            }
            g.growth.validate(&format!("{}: gmmb", self.product_code))?;
        }
        if let Some(g) = &self.gmib {
            if !(0.0..=1.0).contains(&g.fee_rate) {
                return Err(bad(format!("GMIB fee rate {} outside [0, 1]", g.fee_rate)));
            }
            if g.default_term_years == 0 {
                return Err(bad("GMIB default_term_years must be > 0".into()));
            }
            if !g.guaranteed_rate.is_finite() || g.guaranteed_rate < 0.0 || g.guaranteed_rate > 0.50
            {
                return Err(bad(format!(
                    "GMIB guaranteed_rate {} outside [0, 0.5]",
                    g.guaranteed_rate
                )));
            }
            if let Some(vr) = g.valuation_discount_rate
                && (!vr.is_finite() || vr < -0.10 || vr > 0.50)
            {
                return Err(bad(format!(
                    "GMIB valuation_discount_rate {vr} outside [-0.1, 0.5]"
                )));
            }
            if !g.election_rate.is_finite() || !(0.0..=1.0).contains(&g.election_rate) {
                return Err(bad(format!(
                    "GMIB election_rate {} outside [0, 1]",
                    g.election_rate
                )));
            }
            if matches!(g.settlement, GmibSettlement::LifeAnnuityStream)
                && g.election_rate > 0.0
                && g.election_rate < 1.0
            {
                return Err(bad(format!(
                    "GMIB fractional election_rate {} requires settlement = \"lump_sum_pv\"; \
                     life_annuity_stream transitions the whole cohort (use 0.0 or 1.0)",
                    g.election_rate
                )));
            }
            g.growth.validate(&format!("{}: gmib", self.product_code))?;
        }
        // C14: GMAB, GMMB, GMIB, and finite-balance GMWB all share a single
        // `DeferredAnnuityState::maturity_month` slot; allowing more than one
        // on the same spec silently shadows the others at maturity.
        let maturity_rider_count = usize::from(self.gmab.is_some())
            + usize::from(self.gmmb.is_some())
            + usize::from(self.gmib.is_some())
            + usize::from(self.glwb.as_ref().is_some_and(|g| g.finite_balance));
        if maturity_rider_count > 1 {
            return Err(bad(
                "at most one maturity-event rider (gmab, gmmb, gmib, or finite-balance gmwb) \
                 may be declared on a single product"
                    .into(),
            ));
        }
        Ok(())
    }

    /// A policy's allocation must sum to one over classes on the menu.
    pub fn validate_allocation(
        &self,
        allocation: &HashMap<AssetClass, f64>,
    ) -> ActuarialResult<()> {
        let bad = |m: String| ActuarialError::Validation(format!("{}: {m}", self.product_code));
        let total: f64 = allocation.values().sum();
        if !total.is_finite() || (total - 1.0).abs() > 1e-9 {
            return Err(bad(format!("allocation sums to {total}, not 1")));
        }
        for (class, share) in allocation {
            if !share.is_finite() || *share < 0.0 {
                return Err(bad(format!("{class:?}: invalid allocation {share}")));
            }
            let Crediting::SeparateAccount { options, .. } = &self.crediting else {
                return Err(bad(
                    "an allocation is for a separate-account crediting".into()
                ));
            };
            if !options.iter().any(|o| o.class == *class) {
                return Err(bad(format!("{class:?}: allocated but not on the menu")));
            }
        }
        Ok(())
    }

    /// The surrender charge rate in a policy year (DEC-4).
    pub fn surrender_charge_rate(&self, policy_year: u32) -> f64 {
        self.surrender_charge
            .get(policy_year.saturating_sub(1) as usize)
            .copied()
            .unwrap_or(0.0)
    }

    /// Exhaustive compile-time allow-list returning the [`crate::gpu::MechanicId`]s
    /// required to value this deferred annuity on `KernelId::VariableAnnuity`
    /// (Issue #455, mirroring `UniversalLifeProduct::required_gpu_mechanics`).
    ///
    /// Destructures `DeferredAnnuitySpec` and every nested rider spec without
    /// wildcards so adding any new field fails compilation here until GPU
    /// eligibility is explicitly decided.
    pub fn required_gpu_mechanics(&self) -> Result<Vec<crate::gpu::MechanicId>, &'static str> {
        use crate::gpu::MechanicId;

        let Self {
            product_code: _,
            issue_age,
            me_rate,
            admin_rate,
            surrender_charge,
            free_withdrawal_pct,
            gmdb,
            glwb,
            gmab,
            gmmb,
            gmib,
            crediting,
            floor,
        } = self;

        if *issue_age > 255 {
            return Err("issue_age exceeds 8-bit VA GPU packed field (> 255)");
        }
        if !me_rate.is_finite()
            || *me_rate < 0.0
            || !admin_rate.is_finite()
            || *admin_rate < 0.0
            || !free_withdrawal_pct.is_finite()
            || *free_withdrawal_pct < 0.0
        {
            return Err("negative or non-finite VA contract rate");
        }
        if floor.is_some() {
            return Err("MGSV nonforfeiture floor unmodeled in VA GPU kernel");
        }
        if surrender_charge.iter().any(|r| !r.is_finite() || *r < 0.0) {
            return Err("negative or non-finite surrender charge rate");
        }
        if surrender_charge.iter().skip(8).any(|&r| r > 0.0) {
            return Err("surrender charge schedule extends beyond 8-year VA GPU packed slots");
        }

        match crediting {
            Crediting::SeparateAccount {
                options,
                rebalancing,
            } => {
                if options.is_empty() {
                    return Err("empty separate-account options");
                }
                for opt in options {
                    let SeparateAccountOption {
                        class: _,
                        expense_annual,
                        gross_return_annual: _,
                    } = opt;
                    if !expense_annual.is_finite() || *expense_annual < 0.0 {
                        return Err("negative or non-finite separate-account fund expense");
                    }
                }
                match rebalancing {
                    RebalancingCadence::Monthly
                    | RebalancingCadence::Quarterly
                    | RebalancingCadence::Annual
                    | RebalancingCadence::Never => {}
                }
            }
            Crediting::Declared { .. } => {
                return Err("Declared fixed-annuity crediting not supported by VA GPU kernel");
            }
            Crediting::IndexLinked(_) => {
                return Err("IndexLinked RILA crediting not supported by VA GPU kernel");
            }
        }

        let validate_growth = |g: BenefitBaseGrowth| -> Result<(), &'static str> {
            match g {
                BenefitBaseGrowth::ReturnOfPremium => Ok(()),
                BenefitBaseGrowth::RollUp {
                    rate,
                    cap_multiple,
                    stop_age,
                    stop_on_withdrawal: _,
                } => {
                    if !rate.is_finite() || rate < 0.0 {
                        return Err("negative or non-finite benefit-base roll-up rate");
                    }
                    if let Some(c) = cap_multiple
                        && (!c.is_finite() || c <= 0.0)
                    {
                        return Err("invalid benefit-base cap_multiple");
                    }
                    if stop_age.is_some_and(|a| a > 255) {
                        return Err("benefit-base stop_age exceeds 8-bit VA GPU packed field");
                    }
                    Ok(())
                }
                BenefitBaseGrowth::StepUp {
                    frequency,
                    stop_age,
                } => {
                    match frequency {
                        FeeFrequency::Monthly | FeeFrequency::Quarterly | FeeFrequency::Annual => {}
                    }
                    if stop_age.is_some_and(|a| a > 255) {
                        return Err("benefit-base stop_age exceeds 8-bit VA GPU packed field");
                    }
                    Ok(())
                }
                BenefitBaseGrowth::GreaterOf {
                    rollup_rate,
                    cap_multiple,
                    stop_age,
                    stop_on_withdrawal: _,
                } => {
                    if !rollup_rate.is_finite() || rollup_rate < 0.0 {
                        return Err("negative or non-finite GreaterOf roll-up rate");
                    }
                    if let Some(c) = cap_multiple
                        && (!c.is_finite() || c <= 0.0)
                    {
                        return Err("invalid GreaterOf cap_multiple");
                    }
                    if stop_age.is_some_and(|a| a > 255) {
                        return Err("benefit-base stop_age exceeds 8-bit VA GPU packed field");
                    }
                    Ok(())
                }
            }
        };

        let validate_fee =
            |rate: f64, freq: FeeFrequency, basis: FeeBasis| -> Result<(), &'static str> {
                if !rate.is_finite() || rate < 0.0 {
                    return Err("negative or non-finite rider fee rate");
                }
                match freq {
                    FeeFrequency::Monthly | FeeFrequency::Quarterly | FeeFrequency::Annual => {}
                }
                match basis {
                    FeeBasis::BenefitBase | FeeBasis::AccountValue => {}
                }
                Ok(())
            };

        let mut required = vec![MechanicId::VaSeparateAccount];

        if let Some(GmdbSpec {
            fee_rate,
            fee_frequency,
            fee_basis,
            growth,
        }) = gmdb
        {
            validate_fee(*fee_rate, *fee_frequency, *fee_basis)?;
            validate_growth(*growth)?;
            required.push(MechanicId::VaGmdb);
        }

        let lb_count = usize::from(glwb.is_some())
            + usize::from(gmab.is_some())
            + usize::from(gmmb.is_some())
            + usize::from(gmib.is_some());
        if lb_count > 1 {
            return Err("multiple simultaneous living benefits unmodeled in VA GPU kernel");
        }

        if let Some(GlwbSpec {
            fee_rate,
            fee_frequency,
            fee_basis,
            growth,
            finite_balance,
            withdrawal_start_age,
            for_life_min_age,
            gawa_grid,
        }) = glwb
        {
            validate_fee(*fee_rate, *fee_frequency, *fee_basis)?;
            validate_growth(*growth)?;
            if *withdrawal_start_age > 255 || *for_life_min_age > 255 {
                return Err("GLWB age parameter exceeds 8-bit VA GPU packed field");
            }
            if gawa_grid
                .iter()
                .any(|(_, pct)| !pct.is_finite() || *pct < 0.0)
            {
                return Err("negative or non-finite GLWB gawa_grid rate");
            }
            if *finite_balance {
                required.push(MechanicId::VaFiniteGmwb);
            } else {
                required.push(MechanicId::VaLifetimeGlwb);
            }
        }

        if let Some(GmabSpec {
            fee_rate,
            fee_frequency,
            fee_basis,
            growth,
            default_term_years,
            auto_renew: _,
        }) = gmab
        {
            validate_fee(*fee_rate, *fee_frequency, *fee_basis)?;
            validate_growth(*growth)?;
            if default_term_years.saturating_mul(12) > 0x0FFF {
                return Err("GMAB term exceeds 12-bit VA GPU packed rider_term_months");
            }
            required.push(MechanicId::VaGmab);
        }

        if let Some(GmmbSpec {
            fee_rate,
            fee_frequency,
            fee_basis,
            growth,
            default_term_years,
        }) = gmmb
        {
            validate_fee(*fee_rate, *fee_frequency, *fee_basis)?;
            validate_growth(*growth)?;
            if default_term_years.saturating_mul(12) > 0x0FFF {
                return Err("GMMB term exceeds 12-bit VA GPU packed rider_term_months");
            }
            required.push(MechanicId::VaGmmb);
        }

        if let Some(GmibSpec {
            fee_rate,
            fee_frequency,
            fee_basis,
            growth,
            default_term_years,
            guaranteed_rate,
            valuation_discount_rate,
            settlement,
            election_rate,
        }) = gmib
        {
            validate_fee(*fee_rate, *fee_frequency, *fee_basis)?;
            validate_growth(*growth)?;
            if default_term_years.saturating_mul(12) > 0x0FFF {
                return Err("GMIB term exceeds 12-bit VA GPU packed rider_term_months");
            }
            if !guaranteed_rate.is_finite() || *guaranteed_rate < 0.0 {
                return Err("negative or non-finite GMIB guaranteed_rate");
            }
            if valuation_discount_rate.is_some_and(|v| !v.is_finite()) {
                return Err("non-finite GMIB valuation_discount_rate");
            }
            if !election_rate.is_finite() || (*election_rate - 1.0).abs() > 1e-12 {
                return Err("non-100% GMIB election_rate requires FullEngine");
            }
            match settlement {
                GmibSettlement::LumpSumPv | GmibSettlement::LifeAnnuityStream => {}
            }
            required.push(MechanicId::VaGmib);
        }

        Ok(required)
    }

    /// Check whether this deferred annuity can run on a specific compiled kernel
    /// in [`crate::gpu::KernelRegistry`].
    pub fn gpu_kernel_unsupported_reason_for(
        &self,
        kernel_id: crate::gpu::KernelId,
    ) -> Option<&'static str> {
        let required = match self.required_gpu_mechanics() {
            Ok(req) => req,
            Err(reason) => return Some(reason),
        };
        if crate::gpu::KernelRegistry::supports_all_mechanics(kernel_id, &required).is_err() {
            return Some("required VA mechanic not supported by target GPU kernel");
        }
        None
    }

    /// Exhaustive allow-list compatibility gate for `KernelId::VariableAnnuity`.
    pub fn gpu_kernel_unsupported_reason(&self) -> Option<&'static str> {
        self.gpu_kernel_unsupported_reason_for(crate::gpu::KernelId::VariableAnnuity)
    }

    /// Exhaustive compile-time allow-list returning the [`crate::gpu::MechanicId`]s
    /// required to value a RILA (`Crediting::IndexLinked`) contract on
    /// `KernelId::Rila` (`#446` D6).
    ///
    /// Destructures `DeferredAnnuitySpec`, `RilaCrediting`, `RilaStrategy`,
    /// `Ag54Params`, and `MgsvTerms` without wildcards so adding any new field
    /// fails compilation until GPU eligibility is explicitly decided.
    pub fn rila_required_gpu_mechanics(&self) -> Result<Vec<crate::gpu::MechanicId>, &'static str> {
        use super::rila::{Ag54Params, RilaCrediting, RilaStrategy};
        use crate::gpu::MechanicId;

        let Self {
            product_code: _,
            issue_age,
            me_rate,
            admin_rate,
            surrender_charge,
            free_withdrawal_pct,
            gmdb,
            glwb,
            gmab,
            gmmb,
            gmib,
            crediting,
            floor,
        } = self;

        if *issue_age > 120 {
            return Err("RILA issue_age exceeds mortality table range (> 120)");
        }
        if *me_rate != 0.0 || *admin_rate != 0.0 {
            return Err("RILA GPU kernel requires zero separate-account M&E/admin charges");
        }
        if !free_withdrawal_pct.is_finite() || *free_withdrawal_pct < 0.0 {
            return Err("negative or non-finite RILA free_withdrawal_pct");
        }
        if surrender_charge.iter().any(|r| !r.is_finite() || *r < 0.0) {
            return Err("negative or non-finite RILA surrender charge rate");
        }
        if surrender_charge.iter().skip(8).any(|&r| r > 0.0) {
            return Err("RILA surrender charge schedule extends beyond 8-year GPU packed slots");
        }
        if gmdb.is_some() || glwb.is_some() || gmab.is_some() || gmmb.is_some() || gmib.is_some() {
            return Err("VA living/death benefit riders are not modeled on KernelId::Rila");
        }

        let Crediting::IndexLinked(RilaCrediting {
            strategy,
            term_years,
            rop_death,
            rop_max_age: _,
            ag54,
            index_returns: _,
            monthly_index_returns: _,
        }) = crediting
        else {
            return Err("KernelId::Rila requires Crediting::IndexLinked");
        };

        if *term_years == 0 || *term_years > 30 {
            return Err("RILA term_years outside supported GPU range (1..=30)");
        }

        match strategy {
            RilaStrategy::BufferCap { cap, buffer } => {
                if !buffer.is_finite() || *buffer <= 0.0 || *buffer > 1.0 {
                    return Err("invalid RILA BufferCap buffer");
                }
                if let Some(c) = cap
                    && (!c.is_finite() || *c < 0.0)
                {
                    return Err("invalid RILA BufferCap cap");
                }
            }
            RilaStrategy::FloorCap { cap, floor: flr } => {
                if !flr.is_finite() || *flr <= 0.0 || *flr > 1.0 {
                    return Err("invalid RILA FloorCap floor");
                }
                if let Some(c) = cap
                    && (!c.is_finite() || *c < 0.0)
                {
                    return Err("invalid RILA FloorCap cap");
                }
            }
            RilaStrategy::BufferStep { step_rate, buffer } => {
                if !buffer.is_finite() || *buffer <= 0.0 || *buffer > 1.0 {
                    return Err("invalid RILA BufferStep buffer");
                }
                if !step_rate.is_finite() || *step_rate < 0.0 {
                    return Err("invalid RILA BufferStep step_rate");
                }
            }
            RilaStrategy::BufferEdge { edge_rate, buffer } => {
                if !buffer.is_finite() || *buffer <= 0.0 || *buffer > 1.0 {
                    return Err("invalid RILA BufferEdge buffer");
                }
                if !edge_rate.is_finite() || *edge_rate < 0.0 {
                    return Err("invalid RILA BufferEdge edge_rate");
                }
            }
        }

        let mut required = vec![MechanicId::RilaIndexLinked];

        if let Some(Ag54Params {
            vol,
            div_yield,
            mvr,
            trading_cost_kappa,
            transfer_period_months: _,
        }) = ag54
        {
            if !vol.is_finite() || *vol <= 0.0 {
                return Err("invalid RILA AG 54 vol");
            }
            if !div_yield.is_finite() || *div_yield < 0.0 {
                return Err("invalid RILA AG 54 div_yield");
            }
            if !mvr.is_finite() || *mvr <= -1.0 {
                return Err("invalid RILA AG 54 mvr");
            }
            if !trading_cost_kappa.is_finite() || *trading_cost_kappa < 0.0 {
                return Err("invalid RILA AG 54 trading_cost_kappa");
            }
            required.push(MechanicId::RilaAg54Interim);
        }

        if *rop_death {
            required.push(MechanicId::RilaRopDeath);
        }

        if let Some(MgsvTerms { nonforfeiture_rate }) = floor {
            if !nonforfeiture_rate.is_finite() || *nonforfeiture_rate < 0.0 {
                return Err("invalid RILA MGSV nonforfeiture_rate");
            }
            if ag54.is_none() {
                required.push(MechanicId::RilaMgsvFloor);
            }
        }

        Ok(required)
    }

    /// Exhaustive allow-list compatibility gate for `KernelId::Rila` (`#446` D6).
    pub fn rila_gpu_kernel_unsupported_reason(&self) -> Option<&'static str> {
        let required = match self.rila_required_gpu_mechanics() {
            Ok(req) => req,
            Err(reason) => return Some(reason),
        };
        if crate::gpu::KernelRegistry::supports_all_mechanics(crate::gpu::KernelId::Rila, &required)
            .is_err()
        {
            return Some("required RILA mechanic not supported by KernelId::Rila");
        }
        None
    }
}

#[cfg(test)]
mod gpu_eligibility_tests {
    use super::*;
    use crate::gpu::{KernelId, MechanicId};
    use crate::scenario::AssetClass;

    fn base_va_spec() -> DeferredAnnuitySpec {
        DeferredAnnuitySpec {
            product_code: "TEST_VA".to_string(),
            issue_age: 60,
            crediting: Crediting::SeparateAccount {
                options: vec![SeparateAccountOption {
                    class: AssetClass::Equity,
                    expense_annual: 0.005,
                    gross_return_annual: 0.07,
                }],
                rebalancing: RebalancingCadence::Monthly,
            },
            surrender_charge: vec![0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01],
            free_withdrawal_pct: 0.10,
            me_rate: 0.012,
            admin_rate: 0.002,
            floor: None,
            gmdb: Some(GmdbSpec {
                fee_rate: 0.0025,
                fee_frequency: FeeFrequency::Monthly,
                fee_basis: FeeBasis::AccountValue,
                growth: BenefitBaseGrowth::ReturnOfPremium,
            }),
            glwb: None,
            gmab: None,
            gmmb: None,
            gmib: None,
        }
    }

    #[test]
    fn va_spec_reports_all_required_mechanics_and_accepts_supported_riders() {
        let mut spec = base_va_spec();
        assert_eq!(
            spec.required_gpu_mechanics().unwrap(),
            vec![MechanicId::VaSeparateAccount, MechanicId::VaGmdb]
        );
        assert!(spec.gpu_kernel_unsupported_reason().is_none());
        // UlStandard kernel rejects VA mechanics.
        assert!(
            spec.gpu_kernel_unsupported_reason_for(KernelId::UlStandard)
                .is_some()
        );

        spec.gmab = Some(GmabSpec {
            fee_rate: 0.005,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::BenefitBase,
            growth: BenefitBaseGrowth::StepUp {
                frequency: FeeFrequency::Annual,
                stop_age: Some(80),
            },
            default_term_years: 10,
            auto_renew: false,
        });
        assert_eq!(
            spec.required_gpu_mechanics().unwrap(),
            vec![
                MechanicId::VaSeparateAccount,
                MechanicId::VaGmdb,
                MechanicId::VaGmab
            ]
        );
        assert!(spec.gpu_kernel_unsupported_reason().is_none());
    }

    #[test]
    fn va_allow_list_rejects_non_va_crediting_mgsv_sc_schedule_and_dual_lb() {
        // Non-separate-account crediting rejected.
        let mut declared = base_va_spec();
        declared.crediting = Crediting::Declared {
            declared_rate: 0.04,
            gmir: 0.01,
            guarantee_years: 5,
        };
        assert!(declared.gpu_kernel_unsupported_reason().is_some());

        // Non-zero MGSV floor rejected.
        let mut mgsv = base_va_spec();
        mgsv.floor = Some(MgsvTerms {
            nonforfeiture_rate: 0.01,
        });
        assert!(mgsv.gpu_kernel_unsupported_reason().is_some());

        // Non-zero surrender charge past year 8 rejected, while trailing zeros allowed.
        let mut long_sc = base_va_spec();
        long_sc.surrender_charge = vec![0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01, 0.01, 0.005];
        assert!(long_sc.gpu_kernel_unsupported_reason().is_some());
        long_sc.surrender_charge[8] = 0.0;
        assert!(long_sc.gpu_kernel_unsupported_reason().is_none());

        // Simultaneous living benefits rejected.
        let mut dual_lb = base_va_spec();
        dual_lb.gmab = Some(GmabSpec {
            fee_rate: 0.005,
            fee_frequency: FeeFrequency::Monthly,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 10,
            auto_renew: false,
        });
        dual_lb.gmmb = Some(GmmbSpec {
            fee_rate: 0.004,
            fee_frequency: FeeFrequency::Monthly,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 10,
        });
        assert!(dual_lb.gpu_kernel_unsupported_reason().is_some());
    }

    #[test]
    fn validate_rejects_gmib_on_declared_and_multiple_maturity_riders() {
        // C14: Declared crediting must reject GMIB just like other VA riders.
        let mut declared_gmib = base_va_spec();
        declared_gmib.crediting = Crediting::Declared {
            declared_rate: 0.04,
            gmir: 0.01,
            guarantee_years: 5,
        };
        declared_gmib.me_rate = 0.0;
        declared_gmib.admin_rate = 0.0;
        declared_gmib.floor = Some(MgsvTerms {
            nonforfeiture_rate: 0.01,
        });
        declared_gmib.gmib = Some(GmibSpec {
            fee_rate: 0.005,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 10,
            guaranteed_rate: 0.02,
            valuation_discount_rate: Some(0.03),
            settlement: GmibSettlement::LumpSumPv,
            election_rate: 1.0,
        });
        assert!(
            declared_gmib.validate().is_err(),
            "Crediting::Declared must reject GMIB rider"
        );

        // C14: Sharing one maturity_month across multiple maturity riders is refused.
        let mut gmab_and_gmmb = base_va_spec();
        gmab_and_gmmb.gmab = Some(GmabSpec {
            fee_rate: 0.005,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 10,
            auto_renew: false,
        });
        gmab_and_gmmb.gmmb = Some(GmmbSpec {
            fee_rate: 0.005,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            default_term_years: 10,
        });
        assert!(
            gmab_and_gmmb.validate().is_err(),
            "combining GMAB + GMMB must be rejected"
        );

        let mut gmmb_and_gmwb = base_va_spec();
        gmmb_and_gmwb.gmmb = gmab_and_gmmb.gmmb;
        gmmb_and_gmwb.glwb = Some(GlwbSpec {
            fee_rate: 0.005,
            fee_frequency: FeeFrequency::Annual,
            fee_basis: FeeBasis::AccountValue,
            growth: BenefitBaseGrowth::ReturnOfPremium,
            finite_balance: true,
            withdrawal_start_age: 60,
            for_life_min_age: 120,
            gawa_grid: vec![(0, 0.05)],
        });
        assert!(
            gmmb_and_gmwb.validate().is_err(),
            "combining GMMB + finite-balance GMWB must be rejected"
        );

        // GMDB + one maturity rider (e.g., DBIB) remains valid.
        let mut dbib = base_va_spec();
        dbib.gmdb = Some(GmdbSpec::rop(0.0025));
        dbib.gmib = declared_gmib.gmib;
        assert!(dbib.validate().is_ok(), "GMDB + GMIB must remain valid");
    }

    #[test]
    fn validate_rejects_non_finite_rates_and_fees() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut s = base_va_spec();
            if let Crediting::SeparateAccount { options, .. } = &mut s.crediting {
                options[0].expense_annual = bad;
            }
            assert!(
                s.validate().is_err(),
                "non-finite expense_annual {bad} must fail"
            );

            let mut s = base_va_spec();
            s.me_rate = bad;
            assert!(s.validate().is_err(), "non-finite me_rate {bad} must fail");

            let mut s = base_va_spec();
            s.admin_rate = bad;
            assert!(
                s.validate().is_err(),
                "non-finite admin_rate {bad} must fail"
            );

            let mut s = base_va_spec();
            s.gmdb = Some(GmdbSpec::rop(bad));
            assert!(
                s.validate().is_err(),
                "non-finite gmdb.fee_rate {bad} must fail"
            );
        }
    }
}
