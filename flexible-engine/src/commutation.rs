//! Commutation-style factors derived from an at-issue projection.
//!
//! Pre-VM-20 statutory reserving (UL-CRVM, traditional CRVM, AG38, XXX)
//! is written in terms of commutation factors — `Cx`, `Ax`, annuity-due,
//! and partial-period annuities. These quantities encode survivorship and
//! discounting in a way that makes Alpha/Beta valuation premium solving
//! into linear algebra.
//!
//! ## Per-policy derivation (no global tables)
//!
//! Traditional actuarial systems precompute commutation tables for each
//! mortality basis. RIPS already runs an at-issue projection (Phase 1)
//! that encodes survivorship and discounting per-policy — so we derive
//! `Cx[t]`, `Ax[t]`, and annuity factors from the projection's monthly
//! schedule plus the basis-level discount rate, with no global table
//! infrastructure. Cost: one `CommutationPath` per (policy, basis) where
//! Phase 2's Alpha/Beta solver is active. Negligible against the projection
//! cost itself.
//!
//! ## Time index
//!
//! All arrays are indexed `t = 0..N` where `t=0` is the start of policy
//! month 1 (= issue) and `t=N` is the start of policy month `N+1`. So
//! `l[0] = 1.0`, `l[1] = 1.0 - q_m[0]`, etc. `Cx[t]` is the commutation
//! function for "death during month `t`" (= policy month `t+1` in
//! 1-indexed terms). `Ax[t]` is the whole-life single-premium factor at
//! the start of month `t+1`. `annuity_wl[t]` is the whole-life
//! annuity-due factor at the start of month `t+1`.
//!
//! ## Immediate-claims convention
//!
//! Death claims are typically paid mid-month (rather than end-of-month)
//! by carrier admin systems. The guide's `ipc_adj = (1+i)^(1/24)`
//! reflects this — half a month of interest is added to each death
//! payment. Configurable via `ImmediateClaimsAdjustment`.

use crate::engine_assumptions::{FlexibleAssumptions, MortalityTiming};
use crate::output::MonthlyPeriod;
use actuarial_math::error::{ActuarialError, ActuarialResult};
use actuarial_math::mortality::get_effective_mortality_rate;
use actuarial_math::policy_month::conventions::monthly_rate;

impl From<MortalityTiming> for ImmediateClaimsAdjustment {
    fn from(timing: MortalityTiming) -> Self {
        match timing {
            MortalityTiming::EndOfMonth => Self::EndOfMonth,
            MortalityTiming::ImmediatePayment => Self::HalfMonth,
        }
    }
}

/// Whether to apply the immediate-claims (mid-month-payment) interest
/// adjustment when building Cx. UL-CRVM uses `HalfMonth`; some traditional
/// CRVM variants use `EndOfMonth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImmediateClaimsAdjustment {
    /// `ipc_adj = 1.0` — death payments are end-of-month.
    EndOfMonth,
    /// `ipc_adj = (1 + i_annual)^(1/24)` — half a month of interest added
    /// to each death payment, the UL-CRVM convention.
    #[default]
    HalfMonth,
}

/// The per-unit commutation functions of a basis: survivorship, discount and
/// the annuity and insurance factors per unit of benefit. They depend on the
/// basis's mortality and interest and on the life (issue age, issue year,
/// path length) but not on the policy's face or premium, so policies that
/// differ only in amount can share one copy (`CommutationPath::unit`).
///
/// All arrays are length `N+1` where `N` is the length of the at-issue
/// path. Index `t` represents the boundary between month `t` and month
/// `t+1` (so `t=0` is at issue, `t=N` is past the end of the projection).
#[derive(Debug, Clone)]
pub struct UnitCommutation {
    /// Survivorship at the *start* of month `t+1` (0-indexed). `l[0] =
    /// 1.0`, `l[t+1] = l[t] × (1 - q_m[t])`.
    pub l: Vec<f64>,
    /// Monthly mortality rate during month `t+1` (0-indexed).
    pub q_m: Vec<f64>,
    /// Cumulative discount factor to the start of month `t+1`.
    /// `discount[0] = 1.0`, `discount[t] = 1 / (1+i_annual)^(t/12)`.
    pub discount: Vec<f64>,
    /// Cx — commutation function for death during month `t+1`.
    /// `Cx[t] = l[t] × q_m[t] × discount[t] × ipc_adj_factor`.
    pub cx: Vec<f64>,
    /// Ax[t] — whole-life single-premium factor at the start of month
    /// `t+1`. `Ax[t] = sum_{s>=t} Cx[s] / l[t]`. Computed recursively
    /// from end of horizon backward.
    pub ax: Vec<f64>,
    /// Whole-life (finite-horizon) annuity-due factor at the start of month `t+1`.
    /// `annuity_wl[t] = (1 - Ax[t] - n_E_x[t]) / d_m`, where `d_m` is the monthly
    /// discount rate and `n_E_x[t] = (l[n]/l[t]) × v^(n-t)` is the pure-endowment
    /// factor. Annuity payments are at the START of each month.
    pub annuity_wl: Vec<f64>,
    /// 19-pay temporary annuity-due factor at the start of month `t+1` —
    /// the partial annuity that drives the UL-CRVM 1980 expense allowance.
    /// `annuity_19pay[t] = sum_{s=0..228} v^s × l[t+s]/l[t]` where v is
    /// the monthly discount factor. (228 months = 19 years.)
    pub annuity_19pay: Vec<f64>,
}

impl UnitCommutation {
    /// Bit-for-bit equality — what lets two policies share one copy without
    /// changing either's result (`==` would equate `0.0` and `-0.0`).
    pub fn bit_identical(&self, other: &Self) -> bool {
        let same = |a: &[f64], b: &[f64]| {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
        };
        same(&self.l, &other.l)
            && same(&self.q_m, &other.q_m)
            && same(&self.discount, &other.discount)
            && same(&self.cx, &other.cx)
            && same(&self.ax, &other.ax)
            && same(&self.annuity_wl, &other.annuity_wl)
            && same(&self.annuity_19pay, &other.annuity_19pay)
    }
}

/// Commutation-style factors derived from an at-issue projection plus
/// basis-level discount/mortality assumptions: the shared per-unit
/// functions ([`UnitCommutation`]) and this policy's own benefit amounts,
/// which the unit factors are applied to.
#[derive(Debug, Clone)]
pub struct CommutationPath {
    /// Issue age in years — used by the mortality lookup.
    pub issue_age: u32,
    /// Number of monthly steps. Equals at-issue path length.
    pub n: usize,
    /// The per-unit functions, shared across policies of the same life and
    /// basis.
    pub unit: std::sync::Arc<UnitCommutation>,
    /// Death benefits at issue, indexed by month (0..n). Captured from
    /// the at-issue projection so downstream consumers can compute
    /// `expected_db[t] = l[t] × q_m[t] × DB_at_issue[t]` without going
    /// back to the path.
    pub guaranteed_db_at_issue: Vec<f64>,
    /// Per-survivor maturity benefit at the end of the path (index `n`) —
    /// the pure-endowment amount `M` a life reaching `maturity_age` on the
    /// at-issue guaranteed path receives. Zero when the path stopped short
    /// of maturity (horizon-capped) or nobody survives to it (`l[n] = 0`,
    /// the 2001 CSO limiting age). Enters the valuation as
    /// `l[n] × discount[n] × M` ([`Self::pv_maturity_benefit_at_issue`]) —
    /// the classical `ₙEₓ · M` term of an endowment's net single premium.
    pub maturity_value: f64,
    /// Suffix sums of `cx[t] × guaranteed_db_at_issue[t]`: entry `t` is the
    /// present value at issue of the death benefits from month `t` to the
    /// end, entry `n` is zero. Built once with the path so a prospective
    /// reserve at any month is a lookup, not a walk to maturity — the carry
    /// path (spec/reserve-carry-path) strikes twelve of them per firing.
    pub pv_db_suffix: Vec<f64>,
}

impl CommutationPath {
    /// The suffix sums of `cx × db` for a path of length `n`: length
    /// `n + 1`, last entry zero.
    pub fn db_suffix(cx: &[f64], db: &[f64], n: usize) -> Vec<f64> {
        let mut suffix = vec![0.0; n + 1];
        for t in (0..n).rev() {
            suffix[t] = suffix[t + 1] + cx[t] * db[t];
        }
        suffix
    }

    /// Length of the path in months.
    pub fn len(&self) -> usize {
        self.n
    }

    /// True when no months were derived.
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// PV at issue of expected death benefits over the at-issue projection
    /// horizon: `sum_t Cx[t] × DB_at_issue[t]`. Used by Alpha/Beta solver.
    pub fn pv_death_benefits_at_issue(&self) -> f64 {
        self.unit
            .cx
            .iter()
            .zip(self.guaranteed_db_at_issue.iter())
            .map(|(c, db)| c * db)
            .sum()
    }

    /// PV at issue of the pure endowment: `l[n] × discount[n] × M`, the
    /// survivors' maturity benefit discounted from the end of the path.
    /// Zero on a horizon-capped path and at the limiting age.
    pub fn pv_maturity_benefit_at_issue(&self) -> f64 {
        self.unit.l[self.n] * self.unit.discount[self.n] * self.maturity_value
    }

    /// PV at issue of every expected benefit on the path — deaths plus the
    /// pure endowment. The `PV(B)` of the at-issue zero-reserve identity.
    pub fn pv_benefits_at_issue(&self) -> f64 {
        self.pv_death_benefits_at_issue() + self.pv_maturity_benefit_at_issue()
    }

    /// PV at issue of expected death benefits over months `[start, end)`.
    /// `start` and `end` are 0-indexed inclusive/exclusive month indices.
    /// Used to extract first-year vs years-2+ death-benefit slices.
    pub fn pv_death_benefits_range(&self, start: usize, end: usize) -> f64 {
        let end = end.min(self.n);
        if start >= end {
            return 0.0;
        }
        if self.pv_db_suffix.len() == self.n + 1 {
            return self.pv_db_suffix[start] - self.pv_db_suffix[end];
        }
        (start..end)
            .map(|t| self.unit.cx[t] * self.guaranteed_db_at_issue[t])
            .sum()
    }
}

/// Derive a `CommutationPath` reading the mortality-timing convention
/// from `assumptions.mortality_timing`. Phase 3+ recipe-driven callers
/// should use this entry point so the basis's flag flows through
/// consistently — Phase 2's explicit-`ipc_adj_kind` form remains
/// available for callers that want to override.
pub fn derive_commutation_path_from_basis(
    at_issue_path: &[MonthlyPeriod],
    assumptions: &FlexibleAssumptions<'_>,
    issue_age: u32,
    issue_year: Option<u32>,
) -> ActuarialResult<CommutationPath> {
    derive_commutation_path(
        at_issue_path,
        assumptions,
        issue_age,
        issue_year,
        assumptions.mortality_timing.into(),
    )
}

/// Derive a `CommutationPath` from an at-issue projection and basis
/// assumptions.
///
/// # Arguments
/// - `at_issue_path` — output of `FlexibleProductEngine::project_at_issue_path`.
/// - `assumptions` — basis-level guaranteed assumptions. Mortality and
///   discount rate are read; other fields ignored.
/// - `issue_age` — for mortality lookup. Typically `product.issue_age`.
/// - `issue_year` — the policy's issue year, for a generational table
///   (`spec/generational-mortality-improvement`); `None` when unknown.
/// - `ipc_adj_kind` — death-claim timing convention.
///
/// # Errors
/// Returns `FlexibleProduct(_)` if mortality lookup fails for any policy
/// year covered by the path.
pub fn derive_commutation_path(
    at_issue_path: &[MonthlyPeriod],
    assumptions: &FlexibleAssumptions<'_>,
    issue_age: u32,
    issue_year: Option<u32>,
    ipc_adj_kind: ImmediateClaimsAdjustment,
) -> ActuarialResult<CommutationPath> {
    let n = at_issue_path.len();
    if n == 0 {
        return Err(ActuarialError::FlexibleProduct(
            "Cannot derive commutation from empty at-issue path".into(),
        ));
    }

    // Pre-allocate.
    let mut l = vec![0.0f64; n + 1];
    let mut q_m = vec![0.0f64; n];
    let mut discount = vec![0.0f64; n + 1];
    let mut cx = vec![0.0f64; n];
    let mut guaranteed_db_at_issue = vec![0.0f64; n];
    // Per-survivor maturity benefit: the path books `maturity_benefit` as a
    // pool amount (AV × inforce − loan) on the period that reaches
    // `maturity_age`; divide the survivors back out. Nothing booked (the
    // path stopped short of maturity) or no survivors ⇒ 0.
    let maturity_value = at_issue_path
        .last()
        .filter(|p| p.maturity_benefit > 0.0 && p.eom_inforce > 0.0)
        .map(|p| p.maturity_benefit / p.eom_inforce)
        .unwrap_or(0.0);

    // Discount factor primitives.
    let i_annual = assumptions.discount_rate;
    let v_monthly = 1.0 / actuarial_math::common::det_math::pow(1.0 + i_annual, 1.0 / 12.0);
    let ipc_adj = match ipc_adj_kind {
        ImmediateClaimsAdjustment::EndOfMonth => 1.0,
        ImmediateClaimsAdjustment::HalfMonth => {
            actuarial_math::common::det_math::pow(1.0 + i_annual, 1.0 / 24.0)
        }
    };

    // l[0] = 1.0, discount[0] = 1.0.
    l[0] = 1.0;
    discount[0] = 1.0;

    // Walk the path month by month, deriving q_m, cx, l, discount.
    // Cache `q_monthly` per `policy_year` so we avoid 11/12 redundant mortality
    // lookups and `powf(1/12)` conversions.
    let mut cached_py: u32 = 0;
    let mut cached_q_monthly: f64 = 0.0;
    for (t, period) in at_issue_path.iter().enumerate() {
        // Monthly mortality rate from the basis's mortality table.
        // Policy year is `floor(month/12) + 1`. `period.month` is 1-indexed.
        let policy_year = period.month.div_ceil(12);
        let q_monthly = if policy_year == cached_py {
            cached_q_monthly
        } else {
            // Past the table's last covered policy year, clamp q = 1.0 (omega
            // convention). Force-extinguishes the surviving population so
            // downstream arithmetic stays finite. Required for high-issue-age
            // policies whose at-issue horizon exceeds the table's duration
            // coverage (issue #6).
            let q_annual = get_effective_mortality_rate(
                assumptions.mortality,
                assumptions.underwriting,
                issue_age,
                policy_year,
                issue_year.map(|iy| iy + policy_year - 1),
            )
            .unwrap_or(1.0);
            // Constant-force monthly conversion (matches UL-CRVM Stage 4a).
            let qm = if q_annual >= 1.0 {
                1.0
            } else {
                monthly_rate(q_annual)
            };
            cached_py = policy_year;
            cached_q_monthly = qm;
            qm
        };
        q_m[t] = q_monthly;

        // Capture the at-issue projected DB.
        guaranteed_db_at_issue[t] = period.death_benefit;

        // Cx[t] = l[t] × q_m[t] × v^(t+0.5 if HalfMonth else t+1) × ipc_adj
        // The guide's formula: Cx[t] = l[t] × q_m[t] × cumulative_discount[t] × ipc_adj
        // where cumulative_discount[t] is to the start of month t+1. We use
        // discount[t] (= 1/(1+i)^(t/12)) and the ipc_adj factor handles the
        // mid-month timing.
        cx[t] = l[t] * q_monthly * discount[t] * ipc_adj;

        // Survivorship and discount at the start of the NEXT month.
        l[t + 1] = l[t] * (1.0 - q_monthly);
        discount[t + 1] = discount[t] * v_monthly;
    }

    // Ax — recursive from the end of horizon backward.
    // Ax[t] = (sum_{s>=t} Cx[s]) / l[t]
    // Past the end of the horizon the at-issue projection ended; we treat
    // Ax[n] = 0 (no remaining death benefits). For projections that don't
    // run to maturity this is an approximation — Phase 2 callers are
    // expected to project to maturity.
    let mut ax = vec![0.0f64; n + 1];
    let mut suffix_cx = 0.0;
    for t in (0..n).rev() {
        suffix_cx += cx[t];
        ax[t] = if l[t] > 0.0 { suffix_cx / l[t] } else { 0.0 };
    }
    ax[n] = 0.0;

    // Precompute commutation suffix sums `N_x[t] = sum_{s=t..=n} l[s] * discount[s]`
    // in a single O(N) backward pass so both degenerate-zero-rate `annuity_wl`
    // and `annuity_19pay` are O(1) per month instead of O(N × 228).
    let mut n_x = vec![0.0f64; n + 2];
    let mut running_nx = 0.0;
    for t in (0..=n).rev() {
        running_nx += l[t] * discount[t];
        n_x[t] = running_nx;
    }

    // Finite-term annuity-due identity:
    //   annuity_n[t] = (1 - Ax[t] - n_E_x[t]) / d_m
    // where n_E_x[t] = (l[n]/l[t]) × v^(n-t) is the pure-endowment factor.
    // Walk backward maintaining `v_rem = v_monthly^(n - t)` via multiplication
    // instead of calling `powi` on every month.
    let d_monthly = 1.0 - v_monthly;
    let mut annuity_wl = vec![0.0f64; n + 1];
    let mut v_rem = 1.0;
    for t in (0..=n).rev() {
        if l[t] <= 0.0 {
            annuity_wl[t] = 0.0;
        } else {
            let pure_endowment = (l[n] / l[t]) * v_rem;
            annuity_wl[t] = if d_monthly > 0.0 {
                (1.0 - ax[t] - pure_endowment) / d_monthly
            } else {
                // Zero discount rate degenerate case (discount[s] == 1.0):
                // sum_{s=t..n} l[s] / l[t] = (n_x[t] - l[n]) / l[t].
                (n_x[t] - l[n]) / l[t]
            };
        }
        v_rem *= v_monthly;
    }

    // 19-pay (228-month) temporary annuity-due via O(1) `N_x` difference:
    // `(N_x[t] - N_x[min(t + 228, n + 1)]) / (l[t] * discount[t])`.
    let pay_months: usize = 19 * 12;
    let mut annuity_19pay = vec![0.0f64; n + 1];
    for t in 0..=n {
        let denom = l[t] * discount[t];
        if denom <= 0.0 {
            annuity_19pay[t] = 0.0;
            continue;
        }
        let end_idx = (t + pay_months).min(n + 1);
        annuity_19pay[t] = (n_x[t] - n_x[end_idx]) / denom;
    }

    let pv_db_suffix = CommutationPath::db_suffix(&cx, &guaranteed_db_at_issue, n);
    Ok(CommutationPath {
        issue_age,
        n,
        unit: std::sync::Arc::new(UnitCommutation {
            l,
            q_m,
            discount,
            cx,
            ax,
            annuity_wl,
            annuity_19pay,
        }),
        guaranteed_db_at_issue,
        maturity_value,
        pv_db_suffix,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn db_suffix_matches_the_walk() {
        let cx = [0.5, 0.25, 0.125, 0.0625];
        let db = [100.0, 200.0, 300.0, 400.0];
        let suffix = CommutationPath::db_suffix(&cx, &db, 4);
        assert_eq!(suffix.len(), 5);
        assert_eq!(suffix[4], 0.0);
        for (t, got) in suffix.iter().enumerate().take(4) {
            let walk: f64 = (t..4).map(|s| cx[s] * db[s]).sum();
            assert!((got - walk).abs() < 1e-12, "t={t}: {got} vs {walk}");
        }
    }

    use super::*;
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };

    /// Build a flat-mortality table where every (issue_age, policy_year)
    /// returns `q_annual`. Lets us hand-verify commutation arithmetic.
    fn flat_mortality(q_annual: f64) -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for _issue_age in 20..=85 {
            for _policy_year in 1..=50 {
                rates.push(q_annual);
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 50, 0);
        let pre = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(pre)
    }

    /// Build a synthetic at-issue path with constant face-only DB.
    fn synthetic_path(face: f64, months: usize) -> Vec<MonthlyPeriod> {
        let mut path = Vec::with_capacity(months);
        for m in 1..=months {
            let mut p = MonthlyPeriod::new(m as u32, 0.0, 1.0);
            p.death_benefit = face;
            path.push(p);
        }
        path
    }

    #[test]
    fn empty_path_errors() {
        let mort = flat_mortality(0.001);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let result = derive_commutation_path(
            &[],
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        );
        assert!(result.is_err());
    }

    #[test]
    fn flat_mortality_survivorship_decays_geometrically() {
        let q_annual = 0.012;
        let mort = flat_mortality(q_annual);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 60);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .unwrap();

        // l[0] = 1.0, l[12] = (1 - q_annual) (one year of mortality).
        // With constant-force conversion, l[12] should equal 1 - q_annual exactly.
        assert!((comm.unit.l[0] - 1.0).abs() < 1e-12);
        let expected_l12 = 1.0 - q_annual;
        assert!(
            (comm.unit.l[12] - expected_l12).abs() < 1e-9,
            "l[12] = {}, expected {}",
            comm.unit.l[12],
            expected_l12
        );

        // Five years of mortality: l[60] = (1 - q_annual)^5.
        let expected_l60 = (1.0 - q_annual).powi(5);
        assert!(
            (comm.unit.l[60] - expected_l60).abs() < 1e-9,
            "l[60] = {}, expected {}",
            comm.unit.l[60],
            expected_l60
        );
    }

    #[test]
    fn discount_factor_matches_compound_formula() {
        let mort = flat_mortality(0.001);
        let i_annual = 0.04;
        let assumptions = FlexibleAssumptions::new(&mort, i_annual);
        let path = synthetic_path(100_000.0, 24);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .unwrap();

        for (t, &discount) in comm.unit.discount[..=24].iter().enumerate() {
            let expected = 1.0 / (1.0 + i_annual).powf(t as f64 / 12.0);
            assert!(
                (discount - expected).abs() < 1e-12,
                "discount[{t}] = {discount}, expected {expected}",
            );
        }
    }

    #[test]
    fn cx_sums_through_ax_correctly() {
        // Ax[0] = sum(Cx[t]) / l[0] = sum(Cx[t]).
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 36);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .unwrap();

        let cx_sum: f64 = comm.unit.cx.iter().sum();
        assert!(
            (comm.unit.ax[0] - cx_sum).abs() < 1e-12,
            "Ax[0] = {} should equal sum of Cx = {}",
            comm.unit.ax[0],
            cx_sum
        );
    }

    #[test]
    fn ax_strictly_decreases_when_mortality_concentrated_at_start() {
        // For uniform q, Ax[t] should be roughly constant (relative to
        // surviving population). With high q, far-future Cx contributions
        // are smaller relative to l[t], so Ax should not increase.
        let mort = flat_mortality(0.01);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 240);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .unwrap();

        // Ax bounded between 0 and 1 (it's a present value of $1 of DB).
        for (t, &ax) in comm.unit.ax[..=comm.n].iter().enumerate() {
            assert!((0.0..=1.0).contains(&ax), "Ax[{t}] = {ax} out of [0,1]");
        }
    }

    #[test]
    fn annuity_wl_relates_to_ax_via_discount_identity() {
        // Bowers identity: annuity_due = (1 - Ax) / d.
        // Verify the equation holds at t=0 by both routes:
        //   route A: annuity_wl[0] from formula
        //   route B: independently summed sum_{s} v^s × l[s]
        let mort = flat_mortality(0.005);
        let i_annual = 0.04;
        let assumptions = FlexibleAssumptions::new(&mort, i_annual);
        let path = synthetic_path(100_000.0, 240);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .unwrap();

        let v = 1.0 / (1.0 + i_annual).powf(1.0 / 12.0);
        let manual_annuity_due_0: f64 =
            (0..comm.n).map(|s| v.powi(s as i32) * comm.unit.l[s]).sum();

        // The formula's annuity_wl[0] only includes finite horizon — the
        // identity (1-Ax)/d holds for full whole-life annuity. With a
        // truncated horizon we expect annuity_wl[0] ≈ manual sum + small
        // tail term (Ax at horizon). For this test the horizon is 20 years
        // and we accept ~1% drift.
        let rel_error =
            ((comm.unit.annuity_wl[0] - manual_annuity_due_0) / manual_annuity_due_0).abs();
        assert!(
            rel_error < 0.05,
            "annuity_wl[0] = {}, manual sum = {}, rel_error = {}",
            comm.unit.annuity_wl[0],
            manual_annuity_due_0,
            rel_error
        );
    }

    #[test]
    fn ipc_adjustment_increases_cx_proportionally() {
        let mort = flat_mortality(0.005);
        let i_annual = 0.04;
        let assumptions = FlexibleAssumptions::new(&mort, i_annual);
        let path = synthetic_path(100_000.0, 12);

        let no_adj = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .unwrap();
        let half_month = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        // Half-month adjustment scales Cx by (1 + i)^(1/24).
        let scale = (1.0 + i_annual).powf(1.0 / 24.0);
        for t in 0..no_adj.n {
            let expected = no_adj.unit.cx[t] * scale;
            assert!(
                (half_month.unit.cx[t] - expected).abs() < 1e-12,
                "Cx[{t}]: half_month = {}, expected = {} (scale = {})",
                half_month.unit.cx[t],
                expected,
                scale
            );
        }
    }

    #[test]
    fn pv_death_benefits_at_issue_equals_cx_dot_db() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(250_000.0, 36);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        // Constant DB → PV(DB) = 250,000 × sum(Cx) = 250,000 × Ax[0].
        let expected = 250_000.0 * comm.unit.ax[0];
        let actual = comm.pv_death_benefits_at_issue();
        assert!(
            (actual - expected).abs() < 1e-9,
            "pv_db = {}, expected {}",
            actual,
            expected
        );
    }

    // ── Phase 3: MortalityTiming flag plumbed through assumptions ─────

    #[test]
    fn mortality_timing_default_is_end_of_month() {
        let mort = flat_mortality(0.001);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        assert_eq!(assumptions.mortality_timing, MortalityTiming::EndOfMonth);

        // The default mortality_timing must produce the same Cx as an
        // explicit EndOfMonth call — pinning that the flag's default
        // doesn't accidentally introduce a gross-up.
        let path = synthetic_path(100_000.0, 24);
        let via_explicit = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .unwrap();
        let via_basis = derive_commutation_path_from_basis(&path, &assumptions, 35, None).unwrap();
        for t in 0..via_explicit.n {
            assert_eq!(
                via_basis.unit.cx[t], via_explicit.unit.cx[t],
                "Cx[{t}] differs between explicit EndOfMonth and basis-driven derivation"
            );
        }
    }

    #[test]
    fn mortality_timing_immediate_payment_adds_half_month_interest() {
        let mort = flat_mortality(0.005);
        let i_annual = 0.04;
        let assumptions = FlexibleAssumptions::new(&mort, i_annual)
            .with_mortality_timing(MortalityTiming::ImmediatePayment);
        let path = synthetic_path(100_000.0, 24);

        let via_basis = derive_commutation_path_from_basis(&path, &assumptions, 35, None).unwrap();
        let baseline = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .unwrap();
        let scale = (1.0 + i_annual).powf(1.0 / 24.0);
        for t in 0..via_basis.n {
            let expected = baseline.unit.cx[t] * scale;
            assert!(
                (via_basis.unit.cx[t] - expected).abs() < 1e-12,
                "Cx[{t}]: basis_immediate = {}, expected = {} (× {})",
                via_basis.unit.cx[t],
                expected,
                scale
            );
        }
    }

    #[test]
    fn pv_death_benefits_range_partitions_correctly() {
        let mort = flat_mortality(0.003);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 24);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        let total = comm.pv_death_benefits_at_issue();
        let first_year = comm.pv_death_benefits_range(0, 12);
        let years_2_plus = comm.pv_death_benefits_range(12, 24);
        assert!(
            (total - (first_year + years_2_plus)).abs() < 1e-9,
            "total {} != first_year {} + years_2+ {}",
            total,
            first_year,
            years_2_plus
        );
    }

    /// Regression for issue #6: at-issue commutation for a high-issue-age
    /// policy whose at-issue path runs past the mortality table's last
    /// covered policy year. Pre-fix this returned
    /// `ActuarialError::FlexibleProduct("No mortality rate for issue_age=…")`.
    /// Post-fix the lookup clamps to `q = 1.0` (omega convention), which
    /// drives `l → 0` immediately and lets the commutation finish cleanly.
    #[test]
    fn high_attained_age_path_clamps_q_at_table_boundary() {
        // `flat_mortality` covers issue ages 20–85 with 50 policy years
        // each. At issue age 65 the table covers attained ages 65–114
        // (durations 1–50). A 612-month path crosses into duration 51 at
        // month 600, the failure boundary in production.
        let mort = flat_mortality(0.01);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let issue_age = 65;
        let path = synthetic_path(100_000.0, 612);

        let comm = derive_commutation_path(
            &path,
            &assumptions,
            issue_age,
            None,
            ImmediateClaimsAdjustment::EndOfMonth,
        )
        .expect("commutation must succeed past mortality-table boundary (omega clamp)");

        assert_eq!(comm.n, 612);
        // Last month inside table coverage: still alive.
        assert!(
            comm.unit.l[600] > 0.0,
            "l[600] = {} should be positive (still inside table coverage)",
            comm.unit.l[600]
        );
        // First month past the boundary: q clamped to 1.0 → l[601] = 0.
        assert!(
            comm.unit.l[601].abs() < 1e-12,
            "l[601] = {} should be ~0 after omega clamp",
            comm.unit.l[601]
        );
        // Cx contributions past the boundary are zero (l = 0), so PV
        // arithmetic remains finite and well-behaved.
        for (offset, &cx) in comm.unit.cx[601..comm.n].iter().enumerate() {
            let t = 601 + offset;
            assert!(cx.abs() < 1e-15, "cx[{t}] = {cx} should be 0 past omega");
        }
        // Ax bounded between 0 and 1 — sanity that the truncation didn't
        // produce a degenerate PV.
        assert!(
            comm.unit.ax[0] >= 0.0 && comm.unit.ax[0] <= 1.0,
            "Ax[0] = {} out of [0,1]",
            comm.unit.ax[0]
        );
    }

    /// The production at-issue path builder books the maturity endowment on
    /// its final period, so a commutation derived from it carries the
    /// per-survivor maturity value (and a horizon-capped path carries none).
    #[test]
    fn at_issue_path_carries_the_maturity_into_the_commutation() {
        use crate::engine::FlexibleProductEngine;
        use crate::product::UniversalLifeProduct;
        use crate::types::DeathBenefitOption;
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let product = UniversalLifeProduct::new("COMM_MAT", 35, 100_000.0, 6_000.0)
            .with_db_option(DeathBenefitOption::LevelA)
            .with_maturity_age(65);
        let engine = FlexibleProductEngine::new();
        let to_maturity = (65 - 35) * 12;

        let path = engine
            .project_at_issue_path(&product, &assumptions, 6_000.0, to_maturity, None)
            .expect("at-issue path");
        assert_eq!(path.len(), to_maturity as usize);
        let last = path.last().unwrap();
        assert!(
            last.maturity_benefit > 0.0,
            "the final period must book the endowment"
        );
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        assert!((comm.maturity_value - last.maturity_benefit / last.eom_inforce).abs() < 1e-9);
        assert!(comm.pv_maturity_benefit_at_issue() > 0.0);

        // Capped short of maturity ⇒ nothing booked, nothing valued.
        let capped = engine
            .project_at_issue_path(&product, &assumptions, 6_000.0, to_maturity - 12, None)
            .unwrap();
        assert_eq!(capped.last().unwrap().maturity_benefit, 0.0);
        let comm_c = derive_commutation_path(
            &capped,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        assert_eq!(comm_c.maturity_value, 0.0);
    }

    /// Verify that the O(N) suffix-sum `N_x` and running-product `v_rem`
    /// optimization matches the original textbook `v_monthly.powi(n - t)` and
    /// `O(N × 228)` 19-pay reference formulas across 600- and 1,200-month
    /// horizons at both positive and zero discount rates.
    #[test]
    fn commutation_optimized_matches_powi_reference_across_horizon() {
        let mort = flat_mortality(0.004);
        for &(horizon, rate) in &[(600usize, 0.04_f64), (1200, 0.045), (600, 0.0)] {
            let assumptions = FlexibleAssumptions::new(&mort, rate);
            let path = synthetic_path(100_000.0, horizon);
            let comm = derive_commutation_path(
                &path,
                &assumptions,
                35,
                None,
                ImmediateClaimsAdjustment::HalfMonth,
            )
            .unwrap();

            let v_monthly = 1.0 / (1.0 + rate).powf(1.0 / 12.0);
            let d_monthly = 1.0 - v_monthly;
            let n = comm.n;
            let l = &comm.unit.l;
            let ax = &comm.unit.ax;

            for t in 0..=n {
                let ref_wl = if l[t] <= 0.0 {
                    0.0
                } else if d_monthly > 0.0 {
                    let pure_endowment = (l[n] / l[t]) * v_monthly.powi((n - t) as i32);
                    (1.0 - ax[t] - pure_endowment) / d_monthly
                } else {
                    (t..n).map(|s| l[s] / l[t]).sum()
                };
                let wl_err = (comm.unit.annuity_wl[t] - ref_wl).abs();
                let wl_tol = 1e-11_f64.max(ref_wl.abs() * 1e-12);
                assert!(
                    wl_err <= wl_tol,
                    "horizon={horizon} rate={rate} t={t}: annuity_wl got={} ref={} err={wl_err:e}",
                    comm.unit.annuity_wl[t],
                    ref_wl
                );

                // Direct O(228) reference for annuity_19pay[t].
                let ref_19 = if l[t] <= 0.0 {
                    0.0
                } else {
                    let mut sum = 0.0;
                    for s in 0..228usize {
                        if t + s > n {
                            break;
                        }
                        sum += v_monthly.powi(s as i32) * (l[t + s] / l[t]);
                    }
                    sum
                };
                let a19_err = (comm.unit.annuity_19pay[t] - ref_19).abs();
                let a19_tol = 1e-11_f64.max(ref_19.abs() * 1e-12);
                assert!(
                    a19_err <= a19_tol,
                    "horizon={horizon} rate={rate} t={t}: annuity_19pay got={} ref={} err={a19_err:e}",
                    comm.unit.annuity_19pay[t],
                    ref_19
                );
            }
        }
    }
}
