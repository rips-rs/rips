//! Fixed-Product Statutory Reserve Calculators
//!
//! Net level premium terminal reserves, whole-life actuarial values, and
//! CRVM modified terminal reserves per unit of face on a valuation basis.

use crate::error::{ActuarialError, ActuarialResult};
use crate::fixed::FixedProductSpec;
use crate::mortality::{MortalityAssumptionSet, get_effective_mortality_rate};
use crate::policy_month::schedule::LIMITING_AGE;

/// Net level premium terminal reserves per unit of face, on a valuation basis.
///
/// The classic statutory construction: the net premium `P` is the level
/// annual premium that makes the policy's actuarial present value zero at
/// issue on the valuation mortality and interest, and the terminal reserve at
/// the end of policy year `t` is the prospective difference
///
/// ```text
/// V_t = A_{x+t} − P · ä_{x+t}
/// ```
///
/// where `A` is the present value of the remaining death benefits (and the
/// endowment at the limiting age for whole life) and `ä` the annuity-due of
/// the remaining net premiums. No lapse, no expense, no modification: this is
/// the net level premium reserve, not CRVM's modified one. `V_0` (`terminal[0]`)
/// is pinned to exact `0.0` by construction (matching `crvm_whole_life_reserves`),
/// `V_n = 0` for term and `1` for whole life.
///
/// `terminal[t]` is the reserve at the end of policy year `t`, `t = 0..=n`.
#[derive(Debug, Clone, PartialEq)]
pub struct NetLevelReserves {
    /// The level annual net premium per unit of face.
    pub net_premium: f64,
    /// Terminal reserves per unit of face, index = completed policy years.
    pub terminal: Vec<f64>,
}

impl NetLevelReserves {
    /// The number of policy years the schedule covers.
    pub fn years(&self) -> u32 {
        self.terminal.len().saturating_sub(1) as u32
    }
}

/// The net level premium reserve schedule for one fixed product on a
/// valuation basis of `mortality` and a flat annual `interest`.
///
/// The product's `face_amount` and `annual_premium` are ignored: the result
/// is per unit of face, and the gross premium plays no part in a net premium
/// reserve.
pub fn net_level_premium_reserves(
    spec: &FixedProductSpec,
    mortality: &MortalityAssumptionSet,
    interest: f64,
) -> ActuarialResult<NetLevelReserves> {
    crate::validation::validate_interest_rate(interest)?;
    let x = spec.issue_age();
    // Coverage years `n`, premium years `m`, death benefit per unit in year
    // k+1, and the endowment at the end of year `n`.
    let (n, m, endowment): (u32, u32, f64) = match spec {
        FixedProductSpec::Term(p) => (p.term, p.premium_term.unwrap_or(p.term).min(p.term), 0.0),
        FixedProductSpec::WholeLife(p) => {
            let n = LIMITING_AGE.saturating_sub(x);
            (n, p.premium_years.min(n), 1.0)
        }
    };
    if n == 0 {
        return Err(ActuarialError::FixedProduct(format!(
            "no coverage years for issue age {x}"
        )));
    }
    let benefit = |k: u32| -> f64 {
        match spec {
            FixedProductSpec::Term(p) if p.is_decreasing => {
                // The annual engine's own schedule (DEC-3), unchanged.
                1.0 - ((k + 1) as f64 / p.term as f64)
            }
            _ => 1.0,
        }
    };
    let ProspectiveValues { a, ann, .. } = prospective_values(
        x,
        spec.issue_year(),
        n,
        m,
        benefit,
        endowment,
        mortality,
        interest,
    )?;
    if ann[0] <= 0.0 {
        return Err(ActuarialError::FixedProduct(
            "no premium-paying years: the net premium is undefined".to_string(),
        ));
    }
    let net_premium = a[0] / ann[0];
    // By the equivalence principle, V_0 = A_0 - P * ä_0 = 0 identically;
    // pin t == 0 to literal 0.0 (matching `crvm_whole_life_reserves`) so
    // 1-ULP floating-point cancellation cannot produce a tiny negative V_0.
    let terminal = a
        .iter()
        .zip(&ann)
        .enumerate()
        .map(|(t, (a_t, ann_t))| {
            if t == 0 {
                0.0
            } else {
                a_t - net_premium * ann_t
            }
        })
        .collect();
    Ok(NetLevelReserves {
        net_premium,
        terminal,
    })
}

/// The prospective values one schedule is built from, per unit of face: the
/// year's mortality `q[t]` (policy year `t + 1`), the insurance `a[t]` and the
/// premium annuity-due `ann[t]` at `t` completed years, `t = 0..=n`.
struct ProspectiveValues {
    q: Vec<f64>,
    a: Vec<f64>,
    ann: Vec<f64>,
}

/// Backward recursion on a basis of `mortality` and a flat annual `interest`:
/// `A_t = v (q_t b_{t+1} + p_t A_{t+1})`, `A_n = endowment`; and
/// `ä_t = 1 + v p_t ä_{t+1}` while premiums are payable (`t < m`), else 0.
#[allow(clippy::too_many_arguments)]
fn prospective_values(
    x: u32,
    issue_year: Option<u32>,
    n: u32,
    m: u32,
    benefit: impl Fn(u32) -> f64,
    endowment: f64,
    mortality: &MortalityAssumptionSet,
    interest: f64,
) -> ActuarialResult<ProspectiveValues> {
    let v = 1.0 / (1.0 + interest);

    // Annual rates for policy years 1..=n. Once the cohort is exhausted the
    // table has nothing left to say and nothing depends on it: the reserve
    // for a year no one reaches multiplies an in-force of zero.
    let mut q = Vec::with_capacity(n as usize);
    let mut alive = 1.0;
    for k in 0..n {
        let rate = if alive <= 0.0 {
            1.0
        } else {
            get_effective_mortality_rate(mortality, None, x, k + 1, issue_year.map(|iy| iy + k))
                .ok_or_else(|| {
                    ActuarialError::FixedProduct(format!(
                        "Mortality rate not available for issue age {x} policy year {}",
                        k + 1
                    ))
                })?
        };
        q.push(rate);
        alive *= 1.0 - rate;
    }

    let mut a = vec![0.0; n as usize + 1];
    let mut ann = vec![0.0; n as usize + 1];
    a[n as usize] = endowment;
    for t in (0..n).rev() {
        let (qt, i) = (q[t as usize], t as usize);
        let pt = 1.0 - qt;
        a[i] = v * (qt * benefit(t) + pt * a[i + 1]);
        ann[i] = if t < m {
            1.0 + v * pt * ann[i + 1]
        } else {
            0.0
        };
    }
    Ok(ProspectiveValues { q, a, ann })
}

/// Whole-life insurance values on one basis, per unit of face, for a policy
/// issued at `issue_age`: by duration, on the policy's own (select) cell.
#[derive(Debug, Clone, PartialEq)]
pub struct WholeLifeValues {
    /// Annual mortality for policy year `t + 1`, `t = 0..n`.
    pub q: Vec<f64>,
    /// The net single premium `A_{[x]+t}` at `t` completed years,
    /// `t = 0..=n`; `A_n = 1` at the limiting age.
    pub a: Vec<f64>,
    /// The basis's flat annual interest rate.
    pub interest: f64,
}

impl WholeLifeValues {
    /// The one-year term net single premium per unit at `t` completed
    /// years, `v q_{[x]+t}` (`spec/par-wl` REQ-251, REQ-254).
    pub fn one_year_term(&self, t: usize) -> Option<f64> {
        self.q.get(t).map(|q| q / (1.0 + self.interest))
    }
}

/// The whole-life net single premiums by duration on a basis of `mortality`
/// and a flat annual `interest` (`spec/par-wl` D-3). The same recursion CRVM
/// reads its `A` from, so `A_x` is stated once (REQ-203): a paid-up addition
/// bought at duration `t` costs `a[t]` on the guaranteed basis and is
/// reserved at `a[t]` on the valuation basis.
pub fn whole_life_values(
    issue_age: u32,
    issue_year: Option<u32>,
    mortality: &MortalityAssumptionSet,
    interest: f64,
) -> ActuarialResult<WholeLifeValues> {
    crate::validation::validate_interest_rate(interest)?;
    let n = LIMITING_AGE.saturating_sub(issue_age);
    if n == 0 {
        return Err(ActuarialError::FixedProduct(format!(
            "no coverage years for issue age {issue_age}"
        )));
    }
    let ProspectiveValues { q, a, .. } = prospective_values(
        issue_age,
        issue_year,
        n,
        0,
        |_| 1.0,
        1.0,
        mortality,
        interest,
    )?;
    Ok(WholeLifeValues { q, a, interest })
}

/// A whole-life CRVM schedule, per unit of face.
#[derive(Debug, Clone, PartialEq)]
pub struct CrvmReserves {
    /// The first-year modified net premium.
    pub alpha: f64,
    /// The renewal modified net premium.
    pub beta: f64,
    /// Terminal reserves per unit of face, index = completed policy years;
    /// `terminal[0] = 0`, and the reserve reaches 1 at the limiting age.
    pub terminal: Vec<f64>,
}

/// The Commissioners Reserve Valuation Method for whole life with
/// `premium_years` of level premium, on a basis of `mortality` and a flat
/// annual `interest` (`spec/iswl` D-9, DQ-1).
///
/// The expense allowance is full preliminary term's, `β_FPT − c_x`, limited to
/// `₁₉P_{x+1} − c_x`, the 19-payment whole-life net premium at `x + 1` less
/// the first year's term cost `c_x = v q_x`. Then `β = P + E / ä_x`,
/// `α = β − E`, and `V_t = A_t − β ä_t` for `t ≥ 1`. A single premium has no
/// renewal premium to modify, and its reserve is the net single premium.
pub fn crvm_whole_life_reserves(
    issue_age: u32,
    issue_year: Option<u32>,
    premium_years: u32,
    mortality: &MortalityAssumptionSet,
    interest: f64,
) -> ActuarialResult<CrvmReserves> {
    crate::validation::validate_interest_rate(interest)?;
    let x = issue_age;
    let n = LIMITING_AGE.saturating_sub(x);
    let m = premium_years.min(n);
    if n == 0 || m == 0 {
        return Err(ActuarialError::FixedProduct(format!(
            "no coverage or premium years for issue age {x}"
        )));
    }
    let ProspectiveValues { q, a, ann } =
        prospective_values(x, issue_year, n, m, |_| 1.0, 1.0, mortality, interest)?;
    let v = 1.0 / (1.0 + interest);
    if m == 1 || (ann[0] - 1.0).abs() <= 1e-15 {
        let mut terminal = a.clone();
        terminal[0] = 0.0;
        return Ok(CrvmReserves {
            alpha: a[0],
            beta: 0.0,
            terminal,
        });
    }
    let c_x = v * q[0];
    let p = a[0] / ann[0];
    let beta_fpt = (a[0] - c_x) / (ann[0] - 1.0);
    // ₁₉P_{x+1}: A_{x+1} over a 19-year annuity-due from x + 1, on the same
    // rates (policy years 2..=20).
    let years_19 = 19.min(n - 1);
    let mut ann_19 = 0.0;
    for t in (1..=years_19).rev() {
        ann_19 = 1.0 + v * (1.0 - q[t as usize]) * ann_19;
    }
    let cap = if ann_19 > 0.0 {
        a[1] / ann_19
    } else {
        beta_fpt
    };
    let allowance = beta_fpt.min(cap) - c_x;
    let beta = p + allowance / ann[0];
    let alpha = beta - allowance;
    let terminal = a
        .iter()
        .zip(&ann)
        .enumerate()
        .map(|(t, (a_t, ann_t))| if t == 0 { 0.0 } else { a_t - beta * ann_t })
        .collect();
    Ok(CrvmReserves {
        alpha,
        beta,
        terminal,
    })
}

/// Independently verify [`net_level_premium_reserves`] against direct closed-form
/// prospective summation and forward retrospective accumulation (`#639` VAL-03, `REQ-301`),
/// plus boundary values (`V_0 == 0`, `V_n == endowment`) and pre- vs. post-premium
/// anniversary jump (`V_t_post - V_t_pre == net_premium` for `0 <= t < m`).
pub fn verify_net_level_cross_forms(
    scope: impl Into<String>,
    spec: &FixedProductSpec,
    mortality: &MortalityAssumptionSet,
    interest: f64,
    tol: f64,
) -> ActuarialResult<crate::common::CrossFormCheckRecord> {
    let rec = net_level_premium_reserves(spec, mortality, interest)?;
    let x = spec.issue_age();
    let (n, m, endowment): (u32, u32, f64) = match spec {
        FixedProductSpec::Term(p) => (p.term, p.premium_term.unwrap_or(p.term).min(p.term), 0.0),
        FixedProductSpec::WholeLife(p) => {
            let n = LIMITING_AGE.saturating_sub(x);
            (n, p.premium_years.min(n), 1.0)
        }
    };
    let benefit = |k: u32| -> f64 {
        match spec {
            FixedProductSpec::Term(p) if p.is_decreasing => 1.0 - ((k + 1) as f64 / p.term as f64),
            _ => 1.0,
        }
    };
    let ProspectiveValues { q, a, ann } = prospective_values(
        x,
        spec.issue_year(),
        n,
        m,
        benefit,
        endowment,
        mortality,
        interest,
    )?;
    let v = 1.0 / (1.0 + interest);
    let n_us = n as usize;

    let mut max_rec_vs_direct = 0.0_f64;
    let mut max_pros_vs_retro = 0.0_f64;
    let mut past_prem_pv0 = 0.0_f64;
    let mut past_ben_pv0 = 0.0_f64;
    let mut surv_from_0 = 1.0_f64;
    let mut disc_from_0 = 1.0_f64;

    for t in 0..=n_us {
        // 1. Direct closed-form prospective summation from duration `t` to `n`.
        let mut surv_k = 1.0_f64;
        let mut disc_k = 1.0_f64;
        let mut direct_ben = 0.0_f64;
        let mut direct_ann = 0.0_f64;
        for k in 0..(n_us - t) {
            let idx = t + k;
            if (idx as u32) < m {
                direct_ann += surv_k * disc_k;
            }
            direct_ben += surv_k * q[idx] * (disc_k * v) * benefit(idx as u32);
            surv_k *= 1.0 - q[idx];
            disc_k *= v;
        }
        direct_ben += surv_k * disc_k * endowment;
        let direct_v_t = direct_ben - rec.net_premium * direct_ann;
        max_rec_vs_direct = max_rec_vs_direct.max((rec.terminal[t] - direct_v_t).abs());

        // 2. Retrospective equivalence:
        // Compare cohort-discounted retrospective fund `(past_prem_pv0 - past_ben_pv0)`
        // against `t_E_x * V_t` (exact even when `t_p_x -> 0`), and per-survivor
        // `V_t_retro` wherever `t_E_x >= 1e-6`. Note at `t == n` the pure endowment
        // `n_E_x * endowment` settles at maturity.
        let t_e_x = surv_from_0 * disc_from_0;
        let retro_pv0 = past_prem_pv0 - past_ben_pv0;
        let pros_pv0 = t_e_x * rec.terminal[t];
        let diff_retro = if t_e_x >= 1e-6 {
            (rec.terminal[t] - (retro_pv0 / t_e_x)).abs()
        } else {
            (pros_pv0 - retro_pv0).abs()
        };
        max_pros_vs_retro = max_pros_vs_retro.max(diff_retro);

        // 3. Pre- vs. post-premium payment anniversary jump (`#639` VAL-02):
        // Immediately before premium `t+1` is paid: `A_t - P * ann_t == V_t`;
        // immediately after premium `t+1` is paid (`t < m`): `A_t - P * (ann_t - 1) == V_t + P`.
        if (t as u32) < m {
            let v_pre = a[t] - rec.net_premium * ann[t];
            let v_post = a[t] - rec.net_premium * (ann[t] - 1.0);
            if ((v_post - v_pre) - rec.net_premium).abs() > tol {
                return Err(ActuarialError::FixedProduct(format!(
                    "VAL-02 pre/post-premium jump failed at t={t}: pre={v_pre}, post={v_post}, P={}",
                    rec.net_premium
                )));
            }
        }

        if t < n_us {
            if (t as u32) < m {
                past_prem_pv0 += t_e_x * rec.net_premium;
            }
            past_ben_pv0 += surv_from_0 * q[t] * (disc_from_0 * v) * benefit(t as u32);
            surv_from_0 *= 1.0 - q[t];
            disc_from_0 *= v;
        }
    }

    // With `terminal[0]` pinned to `0.0`, `opening_reserve_zero` passes trivially;
    // `max_rec_vs_direct` at `t == 0` still compares `0.0` against independent
    // `direct_ben - rec.net_premium * direct_ann`, so a wrong `net_premium` still fails.
    // Do not derive `direct_v_t` or `v_pre` from the pinned value.
    let opening_reserve_zero = rec.terminal[0].abs() <= tol;
    let terminal_endowment_matched = (rec.terminal[n_us] - endowment).abs() <= tol;
    if !opening_reserve_zero
        || !terminal_endowment_matched
        || max_rec_vs_direct > tol
        || max_pros_vs_retro > tol
    {
        return Err(ActuarialError::FixedProduct(format!(
            "VAL-03 cross-form mismatch: rec_vs_direct={max_rec_vs_direct:.3e}, pros_vs_retro={max_pros_vs_retro:.3e}, V_0={}, V_n={} (expected {endowment}), tol={tol:.2e}",
            rec.terminal[0], rec.terminal[n_us]
        )));
    }

    Ok(crate::common::CrossFormCheckRecord {
        scope: scope.into(),
        durations_checked: n_us + 1,
        max_abs_diff_recursive_vs_direct: max_rec_vs_direct,
        max_abs_diff_prospective_vs_retrospective: max_pros_vs_retro,
        opening_reserve_zero,
        terminal_endowment_matched,
    })
}

#[cfg(test)]
mod net_level_tests {
    use super::*;
    use crate::fixed::{TermLifeProduct, WholeLifeProduct};
    use crate::mortality::{MortalityTable, PrecomputedMortalityTable};

    fn mortality() -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for issue_age in 20..=85 {
            for policy_year in 1..=100 {
                let attained = issue_age + policy_year;
                // Gompertz-like, and everyone is gone by 100 as in a CSO table.
                let q = if attained >= 100 {
                    1.0
                } else {
                    (0.001 * (1.06_f64).powi(attained - 30)).min(1.0)
                };
                rates.push(q);
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 100, 0);
        MortalityAssumptionSet::new(PrecomputedMortalityTable::from_base_and_adjustments(
            &table,
            &[],
        ))
    }

    /// Whole-life CRVM against an independent statement by commutation
    /// functions (D, N, M), not this module's recursion — a script written
    /// from the Standard Valuation Law's rule (spec/iswl T-107, DQ-1), run on
    /// 2026-11-02. Issue age 40 at 4%: life pay takes full preliminary term;
    /// ten-pay hits the 19-payment cap. Year 59 is the last anyone reaches on
    /// this table (all are gone by attained age 100); later years multiply an
    /// in-force of zero, and the two methods fill them differently.
    #[test]
    fn crvm_whole_life_matches_an_independent_commutation_calculation() {
        let mort = mortality();
        let close = |a: f64, b: f64| (a - b).abs() < 1e-10;
        for (m, alpha, beta, at) in [
            (
                80,
                0.0018252870753225243,
                0.009056193662736162,
                [
                    0.0,
                    0.03085590292238391,
                    0.07398715297864109,
                    0.3033384634172551,
                    0.9524822678757253,
                    1.0,
                ],
            ),
            (
                10,
                0.011154156023509961,
                0.02359216164069407,
                [
                    0.009720476071828382,
                    0.10689551035625465,
                    0.2504718314745449,
                    0.4361120936101332,
                    0.9615384615384615,
                    1.0,
                ],
            ),
        ] {
            let r = crvm_whole_life_reserves(40, None, m, &mort, 0.04).unwrap();
            assert!(close(r.alpha, alpha), "m {m} alpha {}", r.alpha);
            assert!(close(r.beta, beta), "m {m} beta {}", r.beta);
            assert_eq!(r.terminal[0], 0.0);
            for (t, want) in [1usize, 5, 10, 30, 59, 80].into_iter().zip(at) {
                assert!(
                    close(r.terminal[t], want),
                    "m {m} V_{t} {} vs {want}",
                    r.terminal[t]
                );
            }
            // Full preliminary term: the first year's reserve is nil.
            if m == 80 {
                assert!(r.terminal[1].abs() < 1e-12);
            }
        }
    }

    fn q(m: &MortalityAssumptionSet, x: u32, year: u32) -> f64 {
        get_effective_mortality_rate(m, None, x, year, None).unwrap()
    }

    /// Fackler's recursion, the retrospective statement of the same reserve:
    /// `(V_t + P_t)(1 + i) = q b_{t+1} + p V_{t+1}`. If the prospective values
    /// satisfy it year by year, the schedule is self-consistent.
    fn fackler_holds(
        r: &NetLevelReserves,
        m: &MortalityAssumptionSet,
        x: u32,
        prem_years: u32,
        benefit: impl Fn(u32) -> f64,
        i: f64,
    ) {
        let n = r.years();
        for t in 0..n {
            let p_t = if t < prem_years { r.net_premium } else { 0.0 };
            let qt = q(m, x, t + 1);
            let lhs = (r.terminal[t as usize] + p_t) * (1.0 + i);
            let rhs = qt * benefit(t) + (1.0 - qt) * r.terminal[t as usize + 1];
            assert!((lhs - rhs).abs() < 1e-12, "year {t}: {lhs} vs {rhs}");
        }
    }

    #[test]
    fn term_reserve_starts_and_ends_at_zero_and_satisfies_fackler() {
        let m = mortality();
        let spec = FixedProductSpec::Term(TermLifeProduct::new("T", 35, 20, 1.0, 0.0));
        let r = net_level_premium_reserves(&spec, &m, 0.04).unwrap();
        assert_eq!(r.years(), 20);
        assert_eq!(r.terminal[0], 0.0, "V_0 = 0 by construction");
        assert!(r.terminal[20].abs() < 1e-15, "term pays nothing at expiry");
        assert!(r.net_premium > 0.0);
        assert!(
            r.terminal[10] > 0.0,
            "a level term reserve is positive mid-term"
        );
        fackler_holds(&r, &m, 35, 20, |_| 1.0, 0.04);
    }

    #[test]
    fn whole_life_reserve_endows_at_the_limiting_age() {
        let m = mortality();
        let spec = FixedProductSpec::WholeLife(WholeLifeProduct::new("W", 40, 1.0, 0.0, 20));
        let r = net_level_premium_reserves(&spec, &m, 0.04).unwrap();
        assert_eq!(r.years(), 80);
        assert_eq!(r.terminal[0], 0.0);
        assert!(
            (r.terminal[80] - 1.0).abs() < 1e-15,
            "face to the survivors at 120"
        );
        // Paid-up after 20 years: the reserve is the whole-life single
        // premium from then on and it climbs toward the face.
        for t in 20..80 {
            assert!(r.terminal[t] >= r.terminal[t - 1] - 1e-12, "year {t}");
        }
        fackler_holds(&r, &m, 40, 20, |_| 1.0, 0.04);
    }

    #[test]
    fn one_year_term_net_premium_is_the_discounted_rate() {
        let m = mortality();
        let spec = FixedProductSpec::Term(TermLifeProduct::new("T", 50, 1, 1.0, 0.0));
        let r = net_level_premium_reserves(&spec, &m, 0.05).unwrap();
        let expected = q(&m, 50, 1) / 1.05;
        assert!((r.net_premium - expected).abs() < 1e-15);
        assert_eq!(r.terminal, vec![0.0, 0.0]);
    }

    #[test]
    fn decreasing_term_uses_the_engines_face_schedule() {
        let m = mortality();
        let spec =
            FixedProductSpec::Term(TermLifeProduct::new("D", 35, 10, 1.0, 0.0).with_decreasing());
        let r = net_level_premium_reserves(&spec, &m, 0.04).unwrap();
        fackler_holds(&r, &m, 35, 10, |k| 1.0 - (k + 1) as f64 / 10.0, 0.04);
    }

    #[test]
    fn face_and_gross_premium_do_not_move_a_per_unit_schedule() {
        let m = mortality();
        let a = net_level_premium_reserves(
            &FixedProductSpec::Term(TermLifeProduct::new("T", 35, 20, 1.0, 0.0)),
            &m,
            0.04,
        )
        .unwrap();
        let b = net_level_premium_reserves(
            &FixedProductSpec::Term(TermLifeProduct::new("T", 35, 20, 500_000.0, 650.0)),
            &m,
            0.04,
        )
        .unwrap();
        assert_eq!(a, b);
    }

    /// `whole_life_values` is CRVM's own `A` (spec/par-wl T-103): a single
    /// premium's CRVM reserve is the net single premium, so the two must
    /// agree to the bit at every duration, and `A` reaches 1 at the
    /// limiting age.
    #[test]
    fn whole_life_values_are_crvms_net_single_premiums() {
        let mort = mortality();
        let values = whole_life_values(40, None, &mort, 0.04).unwrap();
        let crvm = crvm_whole_life_reserves(40, None, 1, &mort, 0.04).unwrap();
        assert_eq!(values.a.len(), crvm.terminal.len());
        assert_eq!(values.a[0].to_bits(), crvm.alpha.to_bits());
        for t in 1..values.a.len() {
            assert_eq!(values.a[t].to_bits(), crvm.terminal[t].to_bits(), "t = {t}");
        }
        assert_eq!(*values.a.last().unwrap(), 1.0);
        assert_eq!(values.q.len() + 1, values.a.len());
        let c_x = values.one_year_term(0).unwrap();
        assert_eq!(c_x.to_bits(), (values.q[0] / 1.04).to_bits());
        assert!(values.one_year_term(values.q.len()).is_none());
    }

    #[test]
    fn crvm_whole_life_handles_year_one_certain_mortality_without_nan() {
        // q[0] == 1.0 means nobody survives year 1 (ann[0] == 1.0): must not divide 0/0 -> NaN.
        let base = MortalityTable::new(vec![1.0; 10], 80, 80, 10, 0);
        let mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]),
        );
        let crvm = crvm_whole_life_reserves(80, None, 10, &mort, 0.04).unwrap();
        assert!(crvm.alpha.is_finite() && (crvm.alpha - 1.0 / 1.04).abs() < 1e-12);
        assert_eq!(crvm.beta, 0.0);
        assert!(crvm.terminal.iter().all(|v| v.is_finite()));
        assert_eq!(crvm.terminal[0], 0.0);
    }

    #[test]
    fn val03_recursive_direct_and_retrospective_cross_forms_agree_across_term_and_whole_life() {
        use crate::fixed::WholeLifeProduct;
        let mort = mortality();
        let term = FixedProductSpec::Term(TermLifeProduct::new("T20", 35, 20, 100_000.0, 500.0));
        let rec_t =
            verify_net_level_cross_forms("T20:statutory", &term, &mort, 0.04, 1e-11).unwrap();
        assert_eq!(rec_t.durations_checked, 21);
        assert!(rec_t.opening_reserve_zero && rec_t.terminal_endowment_matched);

        let wl =
            FixedProductSpec::WholeLife(WholeLifeProduct::new("WL20", 40, 100_000.0, 2_000.0, 20));
        let rec_wl =
            verify_net_level_cross_forms("WL20:statutory", &wl, &mort, 0.045, 1e-10).unwrap();
        assert!(rec_wl.opening_reserve_zero && rec_wl.terminal_endowment_matched);
        assert!(rec_wl.max_abs_diff_recursive_vs_direct <= 1e-12);
        assert!(rec_wl.max_abs_diff_prospective_vs_retrospective <= 1e-10);
    }

    #[test]
    fn term_20_age_34_opening_reserve_is_exactly_zero() {
        // 1980 CSO male ALB issue age 34 rates (20 policy years), 4% interest, $200k face.
        let rates = vec![
            0.00205, 0.00217, 0.00232, 0.00249, 0.00268, 0.00290, 0.00315, 0.00342, 0.00371,
            0.00403, 0.00437, 0.00473, 0.00512, 0.00553, 0.00597, 0.00646, 0.00700, 0.00763,
            0.00833, 0.00913,
        ];
        let table = MortalityTable::new(rates, 34, 34, 20, 0);
        let mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
        );
        let spec =
            FixedProductSpec::Term(TermLifeProduct::new("TERM_20", 34, 20, 200_000.0, 1_000.0));
        let pv = prospective_values(34, None, 20, 20, |_| 1.0, 0.0, &mort, 0.04).unwrap();
        let raw_p = pv.a[0] / pv.ann[0];
        let raw_v0 = pv.a[0] - raw_p * pv.ann[0];
        assert!(
            raw_v0 < 0.0,
            "fixture must reproduce negative 1-ULP V_0 residual (got {raw_v0})"
        );

        let r = net_level_premium_reserves(&spec, &mort, 0.04).unwrap();
        assert_eq!(r.terminal[0], 0.0, "V_0 must be exactly 0.0");
        assert_eq!(200_000.0 * r.terminal[0], 0.0);
        assert_eq!(r.net_premium.to_bits(), raw_p.to_bits());
        for t in 1..r.terminal.len() {
            assert_eq!(
                r.terminal[t].to_bits(),
                (pv.a[t] - raw_p * pv.ann[t]).to_bits(),
                "terminal[{t}] must be bit-identical to original formula"
            );
        }
        verify_net_level_cross_forms("term20_age34", &spec, &mort, 0.04, 1e-11).unwrap();
    }
}
