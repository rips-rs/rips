//! Mortgage-backed securities modeling for ALM.
//!
//! Provides `MbsHolding` with monthly amortizing cash flows and
//! interest-rate-sensitive prepayment modeling. Prepayments use a
//! PSA-based framework with a refinancing incentive function that
//! responds to the economic scenario's yield curve.
//!
//! # Prepayment model
//!
//! The conditional prepayment rate (CPR) each month is:
//!
//! ```text
//! CPR = base_cpr(age, psa_speed) × rate_incentive(coupon, market_rate) × burnout_factor
//! ```
//!
//! Where:
//! - **Base CPR** follows the PSA ramp: 0.2%/month for the first 30 months,
//!   then flat at 6% annualized (at 100 PSA). Scaled by `psa_speed`.
//! - **Rate incentive** is an S-curve driven by the spread between the
//!   MBS coupon (WAC) and the current 10-year Treasury rate. When rates
//!   are well below the coupon, refinancing accelerates.
//! - **Burnout** reduces prepayments over time as rate-sensitive borrowers
//!   exit the pool.
//!
//! The single-month mortality (SMM) is `1 - (1 - CPR)^(1/12)`.

use serde::{Deserialize, Serialize};

use super::yield_curve::YieldCurve;

// ── MBS Holding ─────────────────────────────────────────────────

/// A mortgage-backed security holding in the portfolio.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MbsHolding {
    /// Stable identifier for this holding. Matches the source CSV's
    /// `cusip` (or user-assigned id). Required when the holding is
    /// flagged for the calculation trace.
    #[serde(default)]
    pub holding_id: String,
    /// Original face/par amount of the pool at issuance.
    pub original_balance: f64,
    /// Current remaining principal balance (original × current factor).
    pub current_balance: f64,
    /// Weighted average coupon (net coupon to investor, annualized).
    pub coupon_rate: f64,
    /// Weighted average maturity at origination (months).
    pub original_wam: u32,
    /// Remaining months to maturity.
    pub remaining_months: u32,
    /// Pool age in months (original_wam - remaining_months).
    pub age_months: u32,
    /// NAIC credit rating (e.g., "1" for agency).
    pub rating: String,
    /// Asset class for credit spread lookup.
    pub asset_class: String,
    /// Book yield (for BACV / earned rate).
    pub book_yield: f64,
    /// Prepayment assumptions for this holding.
    pub prepayment_model: PrepaymentModel,
    /// Default and loss model (None = no credit risk, e.g., agency MBS).
    pub default_model: Option<DefaultModel>,
    /// Cumulative factor of original balance that has prepaid (for burnout).
    pub cumulative_prepaid_pct: f64,
    /// Cumulative defaults as fraction of original balance (for seasoning adjustment).
    pub cumulative_default_pct: f64,
    /// Cumulative realized losses.
    pub cumulative_losses: f64,
    /// Queue of future recovery cash flows.
    #[serde(default)]
    pending_recoveries: Vec<PendingRecovery>,
    /// Current projection month (for scheduling recoveries).
    pub projection_month: u32,
    /// Spread over the base curve at purchase (reinvest-cash-flow-structures
    /// R4). Valuation fallback for registry-class amortizing purchases
    /// without a spread-table curve. 0.0 on loaded/legacy MBS.
    #[serde(default)]
    pub purchase_spread: f64,
    /// Projection month of purchase (0 for loaded holdings).
    #[serde(default)]
    pub purchase_month: u32,
    /// AG 53 annual default charge — ALWAYS 0.0 on amortizing purchases:
    /// default cost is taken in the cash flows (CDR/LGD), not the
    /// earned-rate netting (double-count guard, R4 REQ-331). Field exists
    /// for audit-query uniformity with BondHolding.
    #[serde(default)]
    pub default_charge: f64,
    /// AG 53 annual investment-expense charge recorded at purchase;
    /// nets this holding's earned-rate contribution. 0.0 on loaded MBS.
    #[serde(default)]
    pub expense_charge: f64,
}

/// Prepayment model configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepaymentModel {
    /// PSA speed multiplier (100 = standard, 150 = 1.5× faster, etc.).
    pub psa_speed: f64,
    /// Steepness of the refinancing S-curve. Higher = sharper response.
    /// Typical range: 0.5–2.0. Default: 1.0.
    pub refi_sensitivity: f64,
    /// Maximum CPR cap (annualized). Prevents unrealistic speeds.
    /// Default: 0.60 (60% CPR).
    pub max_cpr: f64,
    /// Burnout decay rate. Fraction of remaining refi-sensitive borrowers
    /// that exit per unit of cumulative prepayment. Default: 0.5.
    pub burnout_rate: f64,
    /// Tenor (months) of the reference rate used for refinancing incentive.
    /// Default: 120 (10-year Treasury).
    pub refi_rate_tenor: u32,
}

impl Default for PrepaymentModel {
    fn default() -> Self {
        Self {
            psa_speed: 100.0,
            refi_sensitivity: 1.0,
            max_cpr: 0.60,
            burnout_rate: 0.5,
            refi_rate_tenor: 120,
        }
    }
}

/// Default and loss model configuration.
///
/// Models credit losses using a CDR (conditional default rate) with a
/// seasoning curve analogous to the PSA prepayment ramp. Defaults reduce
/// the performing balance; recoveries arrive after a configurable lag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DefaultModel {
    /// Annual conditional default rate at the plateau (e.g., 0.02 = 2% CDR).
    pub base_cdr: f64,
    /// Months to reach the plateau CDR (linear ramp from zero, like PSA).
    /// Default: 36 months.
    pub ramp_months: u32,
    /// Loss given default: fraction of defaulted balance that is lost
    /// (e.g., 0.40 = 40% loss severity, 60% recovery). Default: 0.40.
    pub loss_severity: f64,
    /// Months between default and recovery of the (1 - loss_severity) portion.
    /// Default: 12 months (typical for residential).
    pub recovery_lag_months: u32,
    /// Maximum CDR cap (annualized). Default: 0.50.
    pub max_cdr: f64,
}

impl Default for DefaultModel {
    fn default() -> Self {
        Self {
            base_cdr: 0.0, // no defaults by default (agency pass-throughs)
            ramp_months: 36,
            loss_severity: 0.40,
            recovery_lag_months: 12,
            max_cdr: 0.50,
        }
    }
}

impl DefaultModel {
    /// Create a default model for non-agency MBS.
    pub fn non_agency(cdr: f64, severity: f64) -> Self {
        Self {
            base_cdr: cdr,
            loss_severity: severity,
            ..Default::default()
        }
    }

    /// Create a default model for subprime MBS.
    pub fn subprime() -> Self {
        Self {
            base_cdr: 0.08,
            ramp_months: 24,
            loss_severity: 0.55,
            recovery_lag_months: 18,
            max_cdr: 0.50,
        }
    }

    /// Return a copy with the VM-20 §9.G credit-default margin applied
    /// to the *default frequency*. `base_cdr` and `max_cdr` are
    /// multiplied by `factor` (clamped at 1.0 so a heavy margin can't
    /// produce CDRs above the no-survival ceiling). `loss_severity`,
    /// `ramp_months`, and `recovery_lag_months` pass through unchanged.
    ///
    /// VM-20 §9.G allows margins on default frequency, severity, or
    /// both; this method targets frequency only — the standard
    /// industry shape. Carriers wanting a severity margin can apply
    /// it to `loss_severity` separately at construction time, since
    /// VM-20 doesn't tightly bind which framework to use.
    ///
    /// `factor` is expected to be ≥ 1.0 (validated upstream by
    /// `Vm20MarginsConfig::validate`); values < 1.0 are not rejected
    /// here so this method can be called defensively without
    /// roundtripping through validation.
    pub fn with_vm20_credit_default_margin(&self, factor: f64) -> Self {
        Self {
            base_cdr: (self.base_cdr * factor).min(1.0),
            max_cdr: (self.max_cdr * factor).min(1.0),
            loss_severity: self.loss_severity,
            ramp_months: self.ramp_months,
            recovery_lag_months: self.recovery_lag_months,
        }
    }
}

/// Pending recovery: a future cash inflow from a prior default.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingRecovery {
    /// Month (0-based projection month) when recovery arrives.
    arrival_month: u32,
    /// Dollar amount of the recovery.
    amount: f64,
}

/// Monthly cash flow output from an MBS holding.
#[derive(Debug, Clone)]
pub struct MbsMonthlyCashFlow {
    /// Scheduled principal payment (amortization).
    pub scheduled_principal: f64,
    /// Unscheduled principal prepayment.
    pub prepayment: f64,
    /// Defaulted principal removed from the pool this month.
    pub defaults: f64,
    /// Realized loss on defaults this month (defaults × loss_severity).
    pub loss: f64,
    /// Recovery cash flow received this month (from prior defaults).
    pub recovery: f64,
    /// Total performing principal returned (scheduled + prepayment, excludes defaults).
    pub total_principal: f64,
    /// Interest payment for the month (coupon × beginning performing balance / 12).
    pub interest: f64,
    /// Net cash flow (principal + interest + recovery - loss is NOT deducted from cash;
    /// loss reduces balance, recovery comes later).
    pub total: f64,
    /// Single-month mortality rate applied (prepayment).
    pub smm: f64,
    /// Annualized CPR applied.
    pub cpr: f64,
    /// Annualized CDR applied (0 for agency).
    pub cdr: f64,
    /// Ending performing balance after this month.
    pub ending_balance: f64,
}

impl MbsHolding {
    /// Create a new MBS holding.
    pub fn new(
        original_balance: f64,
        current_balance: f64,
        coupon_rate: f64,
        original_wam: u32,
        remaining_months: u32,
        rating: &str,
        asset_class: &str,
    ) -> Self {
        let age = original_wam.saturating_sub(remaining_months);
        Self {
            holding_id: String::new(),
            original_balance,
            current_balance,
            coupon_rate,
            original_wam,
            remaining_months,
            age_months: age,
            rating: rating.to_string(),
            asset_class: asset_class.to_string(),
            book_yield: coupon_rate,
            prepayment_model: PrepaymentModel::default(),
            default_model: None,
            cumulative_prepaid_pct: 1.0 - (current_balance / original_balance.max(1.0)),
            cumulative_default_pct: 0.0,
            cumulative_losses: 0.0,
            pending_recoveries: Vec::new(),
            projection_month: 0,
            purchase_spread: 0.0,
            purchase_month: 0,
            default_charge: 0.0,
            expense_charge: 0.0,
        }
    }

    /// Return a copy with the VM-20 §9.G credit-default margin
    /// applied to the holding's `default_model`. When `default_model`
    /// is `None` (e.g., agency pass-throughs that don't model defaults),
    /// returns a clone unchanged — a margin on a no-default model is a
    /// no-op, not a configuration error.
    ///
    /// Use this at projection setup time for VM-20 reserve runs:
    /// resolve the basis's `vm20_margins.credit_default.factor`,
    /// uplift each MBS holding via this method, and feed the resulting
    /// portfolio into the ALM orchestrator.
    pub fn with_vm20_credit_default_margin(&self, factor: f64) -> Self {
        let mut out = self.clone();
        if let Some(ref dm) = self.default_model {
            out.default_model = Some(dm.with_vm20_credit_default_margin(factor));
        }
        out
    }

    /// Set the stable holding identifier (builder-style). Used by the
    /// holdings loader to propagate the source CSV's `cusip`; tests
    /// and reinvestment code can leave it empty.
    pub fn with_holding_id(mut self, id: impl Into<String>) -> Self {
        self.holding_id = id.into();
        self
    }

    /// Set a custom prepayment model.
    pub fn with_prepayment_model(mut self, model: PrepaymentModel) -> Self {
        self.prepayment_model = model;
        self
    }

    /// Set PSA speed (convenience).
    pub fn with_psa_speed(mut self, psa: f64) -> Self {
        self.prepayment_model.psa_speed = psa;
        self
    }

    /// Set default/loss model (for non-agency MBS, CLO, ABS).
    pub fn with_default_model(mut self, model: DefaultModel) -> Self {
        self.default_model = Some(model);
        self
    }

    /// Set book yield.
    pub fn with_book_yield(mut self, book_yield: f64) -> Self {
        self.book_yield = book_yield;
        self
    }

    /// Generate one month of cash flows and advance the holding state.
    ///
    /// `curve` is used to determine the refinancing incentive. Pass `None`
    /// for a deterministic (no rate-sensitivity) run using base PSA only.
    ///
    /// Monthly flow order:
    /// 1. Collect recoveries from prior defaults (lagged cash inflow)
    /// 2. Interest on performing balance
    /// 3. Scheduled principal amortization
    /// 4. Voluntary prepayments (CPR/SMM on remaining balance)
    /// 5. Defaults (CDR/MDR on remaining balance after prepayments)
    /// 6. Loss = defaults × severity; recovery = defaults × (1 - severity) scheduled for future
    pub fn step_month(&mut self, curve: Option<&YieldCurve>) -> MbsMonthlyCashFlow {
        if self.current_balance <= 0.0 || self.remaining_months == 0 {
            // Still collect any pending recoveries
            let recovery = self.collect_recoveries();
            return MbsMonthlyCashFlow {
                scheduled_principal: 0.0,
                prepayment: 0.0,
                defaults: 0.0,
                loss: 0.0,
                recovery,
                total_principal: 0.0,
                interest: 0.0,
                total: recovery,
                smm: 0.0,
                cpr: 0.0,
                cdr: 0.0,
                ending_balance: 0.0,
            };
        }

        let beginning_balance = self.current_balance;
        let monthly_rate = self.coupon_rate / 12.0;

        // 1. Collect recoveries from prior defaults
        let recovery = self.collect_recoveries();

        // 2. Interest on performing balance
        let interest = beginning_balance * monthly_rate;

        // 3. Scheduled principal (level-pay amortization)
        let scheduled_principal = if self.remaining_months <= 1 {
            beginning_balance
        } else {
            let payment = level_payment(beginning_balance, monthly_rate, self.remaining_months);
            (payment - interest).max(0.0)
        };

        let balance_after_sched = beginning_balance - scheduled_principal;

        // 4. Prepayments: CPR → SMM on balance after scheduled principal
        let cpr = self.compute_cpr(curve);
        let smm = 1.0 - actuarial_math::common::det_math::pow(1.0 - cpr, 1.0 / 12.0);
        let prepayment = balance_after_sched * smm;

        let balance_after_prepay = balance_after_sched - prepayment;

        // 5. Defaults: CDR → MDR on balance after prepayments
        let (cdr, defaults, loss) = if let Some(dm) = &self.default_model {
            let cdr = compute_cdr(self.age_months, dm);
            let mdr = 1.0 - actuarial_math::common::det_math::pow(1.0 - cdr, 1.0 / 12.0); // monthly default rate
            let defaulted = balance_after_prepay * mdr;
            let loss_amount = defaulted * dm.loss_severity;
            let recovery_amount = defaulted - loss_amount;

            // Schedule recovery for future arrival
            if recovery_amount > 0.01 {
                self.pending_recoveries.push(PendingRecovery {
                    arrival_month: self.projection_month + dm.recovery_lag_months,
                    amount: recovery_amount,
                });
            }

            (cdr, defaulted, loss_amount)
        } else {
            (0.0, 0.0, 0.0)
        };

        // Performing principal returned to investor (excludes defaults)
        let total_principal = scheduled_principal + prepayment;
        let ending_balance = (balance_after_prepay - defaults).max(0.0);

        // Update state
        self.current_balance = ending_balance;
        self.remaining_months = self.remaining_months.saturating_sub(1);
        self.age_months += 1;
        self.projection_month += 1;

        if self.original_balance > 0.0 {
            self.cumulative_prepaid_pct = 1.0 - (ending_balance / self.original_balance);
            self.cumulative_default_pct += defaults / self.original_balance;
        }
        self.cumulative_losses += loss;

        MbsMonthlyCashFlow {
            scheduled_principal,
            prepayment,
            defaults,
            loss,
            recovery,
            total_principal,
            interest,
            total: total_principal + interest + recovery,
            smm,
            cpr,
            cdr,
            ending_balance,
        }
    }

    /// Collect recovery cash flows that have reached their arrival month.
    fn collect_recoveries(&mut self) -> f64 {
        let month = self.projection_month;
        let mut total = 0.0;
        self.pending_recoveries.retain(|r| {
            if r.arrival_month <= month {
                total += r.amount;
                false // remove from queue
            } else {
                true // keep waiting
            }
        });
        total
    }

    /// Compute the annualized CPR for this month.
    fn compute_cpr(&self, curve: Option<&YieldCurve>) -> f64 {
        let pm = &self.prepayment_model;

        // Base CPR from PSA ramp
        let base_cpr = psa_base_cpr(self.age_months, pm.psa_speed);

        // Rate incentive multiplier
        let rate_mult = curve
            .map(|c| {
                rate_incentive_multiplier(
                    self.coupon_rate,
                    c.rate_at(pm.refi_rate_tenor),
                    pm.refi_sensitivity,
                )
            })
            .unwrap_or(1.0);

        // Burnout factor: reduces prepayments as rate-sensitive borrowers exit
        let burnout = burnout_factor(self.cumulative_prepaid_pct, pm.burnout_rate);

        let cpr = base_cpr * rate_mult * burnout;
        cpr.min(pm.max_cpr).max(0.0)
    }

    /// Project the base-PSA monthly cash flows (`step_month(None)`) without
    /// cloning string metadata (`holding_id`, `rating`, `asset_class`).
    ///
    /// Because base-PSA cash flows do not depend on the discount rate, callers
    /// that evaluate market value at multiple rates (effective duration, KRD,
    /// `duration_report`) project this vector ONCE and discount it repeatedly
    /// via [`Self::discount_cash_flows`].
    pub fn project_base_cash_flows(&self) -> Vec<f64> {
        if self.current_balance <= 0.0 || self.remaining_months == 0 {
            return Vec::new();
        }
        let mut current_balance = self.current_balance;
        let mut cumulative_prepaid_pct = self.cumulative_prepaid_pct;
        let mut pending_recoveries = self.pending_recoveries.clone();

        let original_balance = self.original_balance;
        let monthly_rate = self.coupon_rate / 12.0;
        let pm = &self.prepayment_model;
        let dm = self.default_model.as_ref();

        let mut cfs = Vec::with_capacity(self.remaining_months as usize);
        for step in 0..self.remaining_months {
            let remaining_months = self.remaining_months - step;
            let age_months = self.age_months + step;
            let projection_month = self.projection_month + step;
            let beginning_balance = current_balance;
            let mut recovery = 0.0;
            if !pending_recoveries.is_empty() {
                pending_recoveries.retain(|r| {
                    if r.arrival_month <= projection_month {
                        recovery += r.amount;
                        false
                    } else {
                        true
                    }
                });
            }

            let interest = beginning_balance * monthly_rate;
            let scheduled_principal = if remaining_months <= 1 {
                beginning_balance
            } else {
                let payment = level_payment(beginning_balance, monthly_rate, remaining_months);
                (payment - interest).max(0.0)
            };
            let balance_after_sched = beginning_balance - scheduled_principal;

            let base_cpr = psa_base_cpr(age_months, pm.psa_speed);
            let burnout = burnout_factor(cumulative_prepaid_pct, pm.burnout_rate);
            let cpr = (base_cpr * burnout).min(pm.max_cpr).max(0.0);
            let smm = 1.0 - actuarial_math::common::det_math::pow(1.0 - cpr, 1.0 / 12.0);
            let prepayment = balance_after_sched * smm;
            let balance_after_prepay = balance_after_sched - prepayment;

            let defaults = if let Some(dm) = dm {
                let cdr = compute_cdr(age_months, dm);
                let mdr = 1.0 - actuarial_math::common::det_math::pow(1.0 - cdr, 1.0 / 12.0);
                let defaulted = balance_after_prepay * mdr;
                let loss_amount = defaulted * dm.loss_severity;
                let recovery_amount = defaulted - loss_amount;
                if recovery_amount > 0.01 {
                    pending_recoveries.push(PendingRecovery {
                        arrival_month: projection_month + dm.recovery_lag_months,
                        amount: recovery_amount,
                    });
                }
                defaulted
            } else {
                0.0
            };

            let total_principal = scheduled_principal + prepayment;
            let ending_balance = (balance_after_prepay - defaults).max(0.0);
            cfs.push(total_principal + interest + recovery);

            current_balance = ending_balance;
            if original_balance > 0.0 {
                cumulative_prepaid_pct = 1.0 - (ending_balance / original_balance);
            }
            if current_balance <= 0.01 {
                break;
            }
        }
        cfs
    }

    /// Present value of a pre-projected monthly cash-flow vector at an annual
    /// effective discount rate, using geometric stepping (`df *= v`) instead of
    /// calling `powf` on every month.
    pub fn discount_cash_flows(cfs: &[f64], discount_rate: f64) -> f64 {
        if cfs.is_empty() {
            return 0.0;
        }
        let monthly_base = actuarial_math::common::det_math::pow(1.0 + discount_rate, 1.0 / 12.0);
        let v = 1.0 / monthly_base;
        let mut df = v;
        let mut pv = 0.0;
        for &cf in cfs {
            pv += cf * df;
            df *= v;
        }
        pv
    }

    /// Approximate market value: PV of projected cash flows at the given
    /// discount rate (risk-free + spread). Uses current prepayment speed
    /// (doesn't re-project under the valuation curve — that would require
    /// a full OAS model).
    pub fn approximate_market_value(&self, discount_rate: f64) -> f64 {
        let cfs = self.project_base_cash_flows();
        Self::discount_cash_flows(&cfs, discount_rate)
    }

    /// Monthly coupon income (for earned rate calculation).
    pub fn monthly_interest_income(&self) -> f64 {
        self.current_balance * self.coupon_rate / 12.0
    }
}

// ── Default/Loss Framework ──────────────────────────────────────

/// Annualized CDR at a given pool age using a linear ramp to plateau.
fn compute_cdr(age_months: u32, model: &DefaultModel) -> f64 {
    if model.base_cdr <= 0.0 {
        return 0.0;
    }
    let raw = if model.ramp_months == 0 {
        model.base_cdr
    } else if age_months < model.ramp_months {
        model.base_cdr * (age_months as f64 + 1.0) / model.ramp_months as f64
    } else {
        model.base_cdr
    };
    raw.min(model.max_cdr).max(0.0)
}

// ── PSA Prepayment Framework ────────────────────────────────────

/// Base annualized CPR at a given pool age and PSA speed.
///
/// Standard PSA (100): CPR ramps linearly from 0.2%/yr at month 1
/// to 6%/yr at month 30, then flat at 6%. Speed scales proportionally.
fn psa_base_cpr(age_months: u32, psa_speed: f64) -> f64 {
    let psa_100_cpr = if age_months < 30 {
        0.06 * (age_months as f64 + 1.0) / 30.0
    } else {
        0.06
    };
    psa_100_cpr * psa_speed / 100.0
}

/// Rate incentive multiplier based on refinancing spread.
///
/// Returns a multiplier > 1 when the MBS coupon is above the current
/// market rate (borrowers want to refinance), and < 1 when the coupon
/// is below market (no incentive to refinance).
///
/// Uses an arctangent S-curve centered on zero spread:
/// `multiplier = 1 + sensitivity × (2/π) × arctan(spread × 20)`
///
/// At 100bps in-the-money (coupon 5%, market 4%): ~1.5× base CPR
/// At 200bps in-the-money: ~1.8× base CPR
/// At 100bps out-of-the-money: ~0.5× base CPR
fn rate_incentive_multiplier(coupon: f64, market_rate: f64, sensitivity: f64) -> f64 {
    let spread = coupon - market_rate; // positive = refi incentive
    let mult = 1.0 + sensitivity * (2.0 / std::f64::consts::PI) * (spread * 20.0).atan();
    mult.max(0.1) // floor at 10% of base (never zero)
}

/// Burnout factor: reduces CPR as cumulative prepayments increase.
///
/// The idea: a pool's most rate-sensitive borrowers refinance first.
/// As they leave, the remaining pool is less responsive.
/// `factor = (1 - cumulative_prepaid_pct)^burnout_rate`
fn burnout_factor(cumulative_prepaid_pct: f64, burnout_rate: f64) -> f64 {
    let remaining = (1.0 - cumulative_prepaid_pct).max(0.0);
    actuarial_math::common::det_math::pow(remaining, burnout_rate)
}

/// Level payment for a fully amortizing loan.
fn level_payment(balance: f64, monthly_rate: f64, remaining_months: u32) -> f64 {
    if monthly_rate <= 0.0 || remaining_months == 0 {
        return balance;
    }
    let n = remaining_months as f64;
    balance * monthly_rate / (1.0 - actuarial_math::common::det_math::pow(1.0 + monthly_rate, -n))
}

// ── WAL Computation ─────────────────────────────────────────────

/// Compute weighted average life (in months) from projected cash flows.
///
/// WAL = Σ(t × principal_t) / Σ(principal_t)
pub fn compute_wal(holding: &MbsHolding, curve: Option<&YieldCurve>) -> f64 {
    let mut clone = holding.clone();
    let mut weighted_sum = 0.0;
    let mut total_principal = 0.0;

    for month in 1..=holding.remaining_months {
        let cf = clone.step_month(curve);
        weighted_sum += month as f64 * cf.total_principal;
        total_principal += cf.total_principal;
        if clone.current_balance <= 0.01 {
            break;
        }
    }

    if total_principal > 0.0 {
        weighted_sum / total_principal
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agency_mbs() -> MbsHolding {
        MbsHolding::new(
            10_000_000.0, // original balance
            9_500_000.0,  // current balance (5% paid down)
            0.045,        // 4.5% coupon
            360,          // 30-year original WAM
            320,          // ~26.7 years remaining
            "1",          // NAIC 1 (agency)
            "AgencyRMBS",
        )
    }

    #[test]
    fn test_psa_ramp() {
        // At 100 PSA, month 1 = 0.2% CPR, month 15 = 3%, month 30+ = 6%
        assert!((psa_base_cpr(0, 100.0) - 0.002).abs() < 1e-6);
        assert!((psa_base_cpr(14, 100.0) - 0.03).abs() < 1e-6);
        assert!((psa_base_cpr(29, 100.0) - 0.06).abs() < 1e-6);
        assert!((psa_base_cpr(100, 100.0) - 0.06).abs() < 1e-6);

        // 200 PSA = double
        assert!((psa_base_cpr(29, 200.0) - 0.12).abs() < 1e-6);
    }

    #[test]
    fn test_rate_incentive() {
        // Coupon above market → multiplier > 1 (refi incentive)
        let mult_itm = rate_incentive_multiplier(0.05, 0.04, 1.0);
        assert!(mult_itm > 1.1, "In-the-money should boost CPR: {mult_itm}");

        // Coupon at market → multiplier ≈ 1
        let mult_atm = rate_incentive_multiplier(0.04, 0.04, 1.0);
        assert!(
            (mult_atm - 1.0).abs() < 0.05,
            "At-the-money should be near 1.0: {mult_atm}"
        );

        // Coupon below market → multiplier < 1
        let mult_otm = rate_incentive_multiplier(0.03, 0.04, 1.0);
        assert!(
            mult_otm < 0.9,
            "Out-of-the-money should reduce CPR: {mult_otm}"
        );

        // Ordering: ITM > ATM > OTM
        assert!(mult_itm > mult_atm, "ITM > ATM");
        assert!(mult_atm > mult_otm, "ATM > OTM");
    }

    #[test]
    fn test_burnout() {
        // No prepayments → factor = 1
        assert!((burnout_factor(0.0, 0.5) - 1.0).abs() < 1e-10);

        // 50% prepaid → factor < 1
        let f = burnout_factor(0.5, 0.5);
        assert!(f < 1.0 && f > 0.5, "50% prepaid burnout: {f}");

        // 90% prepaid → significantly reduced
        let f2 = burnout_factor(0.9, 0.5);
        assert!(f2 < 0.4, "90% prepaid burnout should be low: {f2}");
    }

    #[test]
    fn test_level_payment() {
        // $100,000 at 6% annual (0.5% monthly) for 360 months ≈ $599.55
        let pmt = level_payment(100_000.0, 0.005, 360);
        assert!(
            (pmt - 599.55).abs() < 0.50,
            "Level payment: expected ~599.55, got {pmt}"
        );
    }

    #[test]
    fn test_step_month_basic() {
        let mut mbs = agency_mbs().with_psa_speed(100.0);
        let beginning = mbs.current_balance;

        let cf = mbs.step_month(None);

        assert!(cf.interest > 0.0, "Should earn interest");
        assert!(
            cf.scheduled_principal > 0.0,
            "Should have scheduled principal"
        );
        assert!(cf.prepayment >= 0.0, "Prepayment should be non-negative");
        assert!(cf.total > 0.0, "Total cash flow should be positive");
        assert!(
            cf.ending_balance < beginning,
            "Balance should decrease: {} -> {}",
            beginning,
            cf.ending_balance
        );
        assert!(
            (mbs.current_balance - cf.ending_balance).abs() < 0.01,
            "Holding state should match cash flow ending balance"
        );
    }

    #[test]
    fn test_interest_calculation() {
        let mut mbs = agency_mbs();
        let cf = mbs.step_month(None);

        let expected_interest = 9_500_000.0 * 0.045 / 12.0;
        assert!(
            (cf.interest - expected_interest).abs() < 0.01,
            "Interest: expected {expected_interest}, got {}",
            cf.interest
        );
    }

    #[test]
    fn test_higher_psa_pays_down_faster() {
        // Measure remaining balance after 120 months at different PSA speeds
        let run = |psa: f64| -> f64 {
            let mut mbs =
                MbsHolding::new(1_000_000.0, 1_000_000.0, 0.04, 360, 360, "1", "AgencyRMBS")
                    .with_psa_speed(psa);
            for _ in 0..120 {
                mbs.step_month(None);
            }
            mbs.current_balance
        };

        let bal_100 = run(100.0);
        let bal_200 = run(200.0);
        let bal_300 = run(300.0);

        assert!(
            bal_200 < bal_100,
            "200 PSA balance ({bal_200:.0}) should be less than 100 PSA ({bal_100:.0})"
        );
        assert!(
            bal_300 < bal_200,
            "300 PSA balance ({bal_300:.0}) should be less than 200 PSA ({bal_200:.0})"
        );
    }

    #[test]
    fn test_rate_sensitivity_on_prepayments() {
        // When rates drop, prepayments should accelerate
        let low_rate_curve = YieldCurve::new(vec![(120, 0.025)]); // 2.5% — well below 4.5% coupon
        let high_rate_curve = YieldCurve::new(vec![(120, 0.060)]); // 6% — above coupon

        let run = |curve: &YieldCurve| -> f64 {
            let mut mbs =
                MbsHolding::new(1_000_000.0, 1_000_000.0, 0.045, 360, 300, "1", "AgencyRMBS")
                    .with_psa_speed(100.0);
            // Step 12 months and measure total prepayments
            let mut total_prepay = 0.0;
            for _ in 0..12 {
                let cf = mbs.step_month(Some(curve));
                total_prepay += cf.prepayment;
            }
            total_prepay
        };

        let prepay_low_rates = run(&low_rate_curve);
        let prepay_high_rates = run(&high_rate_curve);

        assert!(
            prepay_low_rates > prepay_high_rates * 1.5,
            "Low rates should drive much more prepayment: low={prepay_low_rates:.0} vs high={prepay_high_rates:.0}"
        );
    }

    #[test]
    fn test_wal_computation() {
        let mbs = MbsHolding::new(1_000_000.0, 1_000_000.0, 0.04, 360, 360, "1", "AgencyRMBS")
            .with_psa_speed(150.0);

        let wal = compute_wal(&mbs, None);

        // At 150 PSA, WAL should be well under the 30-year stated maturity
        assert!(
            wal > 24.0 && wal < 200.0,
            "WAL at 150 PSA should be reasonable: {wal:.1} months"
        );
        assert!(
            wal < 360.0,
            "WAL should be less than stated maturity: {wal:.1}"
        );
    }

    #[test]
    fn test_approximate_market_value() {
        let mbs = agency_mbs();

        // At coupon rate, MV should be near current balance
        let mv_at_coupon = mbs.approximate_market_value(0.045);
        let pct_diff = ((mv_at_coupon - mbs.current_balance) / mbs.current_balance).abs();
        assert!(
            pct_diff < 0.05,
            "MV at coupon rate should be near par: {mv_at_coupon:.0} vs {:.0} ({:.1}% diff)",
            mbs.current_balance,
            pct_diff * 100.0
        );

        // Higher discount rate → lower MV
        let mv_high_rate = mbs.approximate_market_value(0.06);
        assert!(
            mv_high_rate < mv_at_coupon,
            "Higher discount rate should reduce MV: {mv_high_rate:.0} vs {mv_at_coupon:.0}"
        );

        // Lower discount rate → higher MV
        let mv_low_rate = mbs.approximate_market_value(0.03);
        assert!(
            mv_low_rate > mv_at_coupon,
            "Lower discount rate should increase MV: {mv_low_rate:.0} vs {mv_at_coupon:.0}"
        );
    }

    #[test]
    fn test_zero_balance_returns_empty_cash_flow() {
        let mut mbs = agency_mbs();
        mbs.current_balance = 0.0;
        let cf = mbs.step_month(None);
        assert!((cf.total).abs() < 1e-10);
    }

    #[test]
    fn test_burnout_reduces_prepayments_over_time() {
        let mut mbs = MbsHolding::new(1_000_000.0, 1_000_000.0, 0.045, 360, 360, "1", "AgencyRMBS")
            .with_psa_speed(100.0);
        // Use a low-rate curve so refi incentive is high
        let curve = YieldCurve::new(vec![(120, 0.025)]);

        // Collect CPR at month 60 (seasoned, some burnout) vs month 36 (just seasoned)
        let mut cpr_at_36 = 0.0;
        let mut cpr_at_120 = 0.0;

        for month in 1..=120 {
            let cf = mbs.step_month(Some(&curve));
            if month == 36 {
                cpr_at_36 = cf.cpr;
            }
            if month == 120 {
                cpr_at_120 = cf.cpr;
            }
        }

        // By month 120, significant burnout should have reduced CPR
        assert!(
            cpr_at_120 < cpr_at_36,
            "Burnout should reduce CPR over time: month 36={cpr_at_36:.4} vs month 120={cpr_at_120:.4}"
        );
    }

    // ── Default/Loss tests ───────────────────────────────────────

    fn non_agency_mbs() -> MbsHolding {
        MbsHolding::new(
            5_000_000.0,
            4_800_000.0,
            0.055,
            360,
            340,
            "2",
            "NonAgencyRMBS",
        )
        .with_default_model(DefaultModel::non_agency(0.02, 0.40))
    }

    #[test]
    fn test_cdr_ramp() {
        let model = DefaultModel {
            base_cdr: 0.06,
            ramp_months: 36,
            ..Default::default()
        };

        // Month 0: 1/36 of plateau
        let cdr0 = compute_cdr(0, &model);
        assert!((cdr0 - 0.06 / 36.0).abs() < 1e-6, "Month 0 CDR: {cdr0}");

        // Month 17: 18/36 = half plateau
        let cdr17 = compute_cdr(17, &model);
        assert!((cdr17 - 0.03).abs() < 1e-6, "Month 17 CDR: {cdr17}");

        // Month 36+: full plateau
        let cdr36 = compute_cdr(36, &model);
        assert!((cdr36 - 0.06).abs() < 1e-6, "Month 36 CDR: {cdr36}");
        let cdr100 = compute_cdr(100, &model);
        assert!((cdr100 - 0.06).abs() < 1e-6, "Month 100 CDR: {cdr100}");
    }

    #[test]
    fn test_agency_mbs_no_defaults() {
        let mut mbs = agency_mbs(); // no default_model
        let cf = mbs.step_month(None);

        assert!(
            cf.defaults.abs() < 1e-10,
            "Agency MBS should have zero defaults"
        );
        assert!(cf.loss.abs() < 1e-10);
        assert!(cf.recovery.abs() < 1e-10);
        assert!((cf.cdr).abs() < 1e-10);
    }

    #[test]
    fn test_non_agency_has_defaults() {
        let mut mbs = non_agency_mbs();

        // Run a few months to get past the ramp
        for _ in 0..40 {
            mbs.step_month(None);
        }

        let cf = mbs.step_month(None);
        assert!(cf.defaults > 0.0, "Should have defaults: {}", cf.defaults);
        assert!(cf.loss > 0.0, "Should have losses: {}", cf.loss);
        assert!(cf.cdr > 0.0, "CDR should be positive: {}", cf.cdr);

        // Loss = defaults × severity (40%)
        let expected_loss = cf.defaults * 0.40;
        assert!(
            (cf.loss - expected_loss).abs() < 1.0,
            "Loss should be 40% of defaults: loss={:.0} vs expected={:.0}",
            cf.loss,
            expected_loss
        );
    }

    #[test]
    fn test_defaults_reduce_balance() {
        let mut mbs = non_agency_mbs();
        let mut mbs_no_default = non_agency_mbs();
        mbs_no_default.default_model = None;

        // Run both for 60 months
        for _ in 0..60 {
            mbs.step_month(None);
            mbs_no_default.step_month(None);
        }

        assert!(
            mbs.current_balance < mbs_no_default.current_balance,
            "Defaults should reduce balance faster: with={:.0} vs without={:.0}",
            mbs.current_balance,
            mbs_no_default.current_balance
        );
    }

    #[test]
    fn test_recovery_arrives_after_lag() {
        let mut mbs = MbsHolding::new(
            1_000_000.0,
            1_000_000.0,
            0.05,
            360,
            360,
            "3",
            "NonAgencyRMBS",
        )
        .with_default_model(DefaultModel {
            base_cdr: 0.10,      // high CDR for clear signal
            ramp_months: 0,      // immediate plateau
            loss_severity: 0.50, // 50% loss, 50% recovery
            recovery_lag_months: 6,
            max_cdr: 0.50,
        })
        .with_psa_speed(0.0); // disable prepayments for clarity

        // Months 0-5: defaults happen, but no recoveries yet (6-month lag)
        for month in 0..6 {
            let cf = mbs.step_month(None);
            assert!(
                cf.recovery < 1.0,
                "Month {month}: no recoveries should arrive before lag"
            );
            assert!(cf.defaults > 0.0, "Month {month}: should have defaults");
        }

        // Month 6+: recoveries from month 0 defaults should start arriving
        let cf6 = mbs.step_month(None);
        assert!(
            cf6.recovery > 0.0,
            "Month 6: recovery should arrive from month-0 defaults: {}",
            cf6.recovery
        );
    }

    #[test]
    fn test_cumulative_losses_tracked() {
        let mut mbs = non_agency_mbs();

        let mut total_loss = 0.0;
        for _ in 0..60 {
            let cf = mbs.step_month(None);
            total_loss += cf.loss;
        }

        assert!(
            (mbs.cumulative_losses - total_loss).abs() < 1.0,
            "Cumulative losses should match sum: tracked={:.0} vs summed={:.0}",
            mbs.cumulative_losses,
            total_loss
        );
        assert!(
            mbs.cumulative_default_pct > 0.0,
            "Cumulative default % should be positive"
        );
    }

    #[test]
    fn test_subprime_defaults_higher() {
        let mut prime = non_agency_mbs(); // 2% CDR

        let mut subprime = MbsHolding::new(
            5_000_000.0,
            4_800_000.0,
            0.065,
            360,
            340,
            "4",
            "NonAgencyRMBS",
        )
        .with_default_model(DefaultModel::subprime()); // 8% CDR, 55% severity

        // Run 60 months
        for _ in 0..60 {
            prime.step_month(None);
            subprime.step_month(None);
        }

        assert!(
            subprime.cumulative_losses > prime.cumulative_losses * 2.0,
            "Subprime should have much higher losses: sub={:.0} vs prime={:.0}",
            subprime.cumulative_losses,
            prime.cumulative_losses
        );
    }

    // ── VM-20 §9.G credit-default margin (asset module integration) ──

    #[test]
    fn default_model_margin_factor_one_is_identity() {
        let dm = DefaultModel::non_agency(0.05, 0.40);
        let baked = dm.with_vm20_credit_default_margin(1.0);
        assert_eq!(baked.base_cdr, dm.base_cdr);
        assert_eq!(baked.max_cdr, dm.max_cdr);
        assert_eq!(baked.loss_severity, dm.loss_severity);
        assert_eq!(baked.ramp_months, dm.ramp_months);
        assert_eq!(baked.recovery_lag_months, dm.recovery_lag_months);
    }

    #[test]
    fn default_model_margin_uplifts_base_cdr_and_max_cdr() {
        let dm = DefaultModel::non_agency(0.05, 0.40);
        let baked = dm.with_vm20_credit_default_margin(1.25);
        assert!((baked.base_cdr - 0.0625).abs() < 1e-15);
        assert!((baked.max_cdr - 0.625).abs() < 1e-15);
        // Severity untouched — VM-20 §9.G margin targets frequency only.
        assert_eq!(baked.loss_severity, 0.40);
    }

    #[test]
    fn default_model_margin_clamps_at_one() {
        let dm = DefaultModel {
            base_cdr: 0.6,
            max_cdr: 0.8,
            ..DefaultModel::default()
        };
        let baked = dm.with_vm20_credit_default_margin(2.0);
        assert!((baked.base_cdr - 1.0).abs() < 1e-15);
        assert!((baked.max_cdr - 1.0).abs() < 1e-15);
    }

    #[test]
    fn mbs_holding_margin_uplifts_default_model() {
        let mut mbs = MbsHolding::new(1_000_000.0, 1_000_000.0, 0.05, 360, 360, "AA", "MBS");
        mbs.default_model = Some(DefaultModel::non_agency(0.05, 0.40));
        let baked = mbs.with_vm20_credit_default_margin(1.25);
        let dm = baked.default_model.expect("default model should remain");
        assert!((dm.base_cdr - 0.0625).abs() < 1e-15);
    }

    #[test]
    fn mbs_holding_margin_no_default_model_returns_clone() {
        let mbs = MbsHolding::new(1_000_000.0, 1_000_000.0, 0.05, 360, 360, "AA", "MBS");
        assert!(mbs.default_model.is_none());
        let baked = mbs.with_vm20_credit_default_margin(1.25);
        assert!(baked.default_model.is_none());
        assert_eq!(baked.coupon_rate, mbs.coupon_rate);
    }

    /// Verify that `MbsHolding::project_base_cash_flows` and geometric-stepping
    /// `discount_cash_flows` (`df *= v`) match the original `step_month(None)`
    /// and `(1 + r).powf(-m / 12)` reference across a 360-month horizon for both
    /// agency and non-agency (with default/recovery lag) MBS holdings.
    #[test]
    fn mbs_discount_cash_flows_matches_powf_reference_360m() {
        let mut non_agency = MbsHolding::new(
            5_000_000.0,
            4_800_000.0,
            0.055,
            360,
            348,
            "2",
            "NonAgencyRMBS",
        )
        .with_psa_speed(150.0);
        non_agency.default_model = Some(DefaultModel::non_agency(0.02, 0.35));

        for (label, mbs) in [
            ("agency", agency_mbs().with_psa_speed(125.0)),
            ("non_agency", non_agency),
        ] {
            for &discount_rate in &[0.0_f64, 0.045, 0.075] {
                let fast_mv = mbs.approximate_market_value(discount_rate);

                let mut ref_clone = mbs.clone();
                let mut ref_pv = 0.0;
                for m in 1..=mbs.remaining_months {
                    let cf = ref_clone.step_month(None);
                    let df = (1.0 + discount_rate).powf(-(m as f64) / 12.0);
                    ref_pv += cf.total * df;
                    if ref_clone.current_balance <= 0.01 {
                        break;
                    }
                }

                let rel_err = (fast_mv - ref_pv).abs() / ref_pv.abs().max(1.0);
                assert!(
                    rel_err < 1e-12,
                    "{label} rate={discount_rate}: fast_mv={fast_mv} ref_pv={ref_pv} rel_err={rel_err:e}"
                );
            }
        }
    }
}
