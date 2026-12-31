//! The month's conventions, each stated once (REQ-103).
//!
//! Every engine that steps a policy one month decrements, floors and looks up
//! rates the same way. These are the one definition of each; the decision
//! numbers are `spec/fixed-products-in-blocks/design.md` DEC-1 … DEC-5,
//! unchanged by `spec/policy-month-driver`, which moves where they are stated.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::decrement::StaticAssumption;
use crate::decrement::lapse::{LapseLookupParams, LapseTable};
use crate::mortality::{
    MortalityAssumptionSet, UnderwritingAdjustments, get_effective_mortality_rate,
};

use super::PolicyClock;

/// Below this in-force a policy is off the books.
pub const INFORCE_FLOOR: f64 = 1e-12;

/// DEC-1 — an annual rate to a monthly one under constant force within the
/// year: `1 − (1 − q)^(1/12)`, applied to mortality and to lapse. The UL
/// cycle's conversion (`flexible-engine/src/engine.rs`), reproduced so the
/// engines decrement alike. Twelve of these compound to exactly `1 − q`.
#[inline]
pub fn monthly_rate(annual: f64) -> f64 {
    if annual == 0.0 {
        return 0.0;
    }
    1.0 - crate::common::det_math::pow(1.0 - annual, 1.0 / 12.0)
}

/// DEC-1 clamped — convert an annual decrement rate `q` to its compound
/// monthly decrement `1 − (1 − q)^(1/12)`, clamping `q <= 0` to `0` and
/// `q >= 1` to `1`.
#[inline]
pub fn monthly_decrement(annual: f64) -> f64 {
    if annual <= 0.0 {
        0.0
    } else if annual >= 1.0 {
        1.0
    } else {
        monthly_rate(annual)
    }
}

/// The last annual rate converted, and its monthly rate (`spec/ul-driver`
/// D-5). Keyed on the annual rate's bits, not the policy year, because a
/// family may change its lapse within a year.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Memo {
    annual_bits: u64,
    monthly: f64,
}

/// A policy's memo for its monthly rate conversions (mortality, lapse, and COI).
/// The default holds `0.0 → 0.0`, which is `monthly_rate(0.0)` exactly, so a
/// fresh memo is already correct.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct RateMemo {
    pub mortality: Memo,
    pub lapse: Memo,
    pub coi: Memo,
}

/// A cache, not a value: its contents depend on which path last converted a
/// rate, not on the policy. So it renders as its name alone, and a state's
/// `Debug` (which the UL pins hash) reads the same whether or not the memo
/// was used (`spec/ul-driver` D-11).
impl std::fmt::Debug for RateMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RateMemo")
    }
}

/// Outer-loop decrement mode (`spec/discrete-stochastic-decrements`, `#451`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DecrementMode {
    #[default]
    ExpectedFractional,
    DiscreteStochastic {
        seed: u64,
    },
}

impl<'de> serde::Deserialize<'de> for DecrementMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DecrementModeVisitor;
        impl<'de> serde::de::Visitor<'de> for DecrementModeVisitor {
            type Value = DecrementMode;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object with 'mode' and optional 'seed' fields")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut mode: Option<String> = None;
                let mut seed: Option<Option<u64>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "mode" => {
                            if mode.is_some() {
                                return Err(serde::de::Error::duplicate_field("mode"));
                            }
                            mode = Some(map.next_value()?);
                        }
                        "seed" => {
                            if seed.is_some() {
                                return Err(serde::de::Error::duplicate_field("seed"));
                            }
                            seed = Some(map.next_value()?);
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(other, &["mode", "seed"]));
                        }
                    }
                }
                let mode = mode.ok_or_else(|| serde::de::Error::missing_field("mode"))?;
                let seed = seed.flatten();
                match (mode.as_str(), seed) {
                    ("expected_fractional", None) => Ok(DecrementMode::ExpectedFractional),
                    ("expected_fractional", Some(_)) => Err(serde::de::Error::custom(
                        "decrement_mode.seed must be omitted when mode is 'expected_fractional'",
                    )),
                    ("discrete_stochastic", Some(seed)) => {
                        Ok(DecrementMode::DiscreteStochastic { seed })
                    }
                    ("discrete_stochastic", None) => Err(serde::de::Error::custom(
                        "decrement_mode.seed is required when mode is 'discrete_stochastic'",
                    )),
                    (other, _) => Err(serde::de::Error::custom(format!(
                        "decrement_mode.mode must be 'expected_fractional' or 'discrete_stochastic' (got {other:?})"
                    ))),
                }
            }
        }
        deserializer.deserialize_map(DecrementModeVisitor)
    }
}

impl DecrementMode {
    #[inline]
    pub const fn is_expected_fractional(&self) -> bool {
        matches!(self, Self::ExpectedFractional)
    }
}

/// Independent random stream selector for discrete policy-month transitions (`#451`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecrementStream {
    Mortality = 1,
    Lapse = 2,
}

/// Pair of uniform `[0.0, 1.0)` draws for one policy-month transition (`#451`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiscreteDecrementDraws {
    pub mortality: f64,
    pub lapse: f64,
}

impl DiscreteDecrementDraws {
    /// Derive independent mortality and lapse uniforms for `(seed, scenario_index, policy_id, month)`.
    #[inline]
    pub fn from_key(seed: u64, scenario_index: u32, policy_id: &str, month: u32) -> Self {
        Self {
            mortality: discrete_uniform(
                seed,
                scenario_index,
                policy_id,
                month,
                DecrementStream::Mortality,
            ),
            lapse: discrete_uniform(
                seed,
                scenario_index,
                policy_id,
                month,
                DecrementStream::Lapse,
            ),
        }
    }
}

/// Realized discrete decrement outcome for one policy-month (`#451`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RealizedDecrement {
    #[default]
    ExpectedFractional = 0,
    Survived = 1,
    Died = 2,
    Lapsed = 3,
}

impl RealizedDecrement {
    #[inline]
    pub const fn is_expected_fractional(&self) -> bool {
        matches!(self, Self::ExpectedFractional)
    }
}

/// Cross-platform deterministic 53-bit uniform draw in `[0.0, 1.0)` using domain-separated
/// SHA-256 (`spec/discrete-stochastic-decrements` REQ-102, `#451`).
pub fn discrete_uniform(
    seed: u64,
    scenario_index: u32,
    policy_id: &str,
    month: u32,
    stream: DecrementStream,
) -> f64 {
    let mut hasher = Sha256::new();
    hasher.update(b"rips.decrement.v1\0");
    hasher.update(seed.to_le_bytes());
    hasher.update(scenario_index.to_le_bytes());
    hasher.update(month.to_le_bytes());
    hasher.update([stream as u8]);
    hasher.update((policy_id.len() as u64).to_le_bytes());
    hasher.update(policy_id.as_bytes());
    let digest = hasher.finalize();
    let x = u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    ((x >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

/// One discrete stochastic decrement step (`REQ-103`, `#451`).
///
/// Propagates `NaN` on any non-finite input (`inforce`, `rate`, or `uniform`) so
/// invalid inputs never silently survive or exit.
#[inline]
pub fn decrement_stochastic(inforce: f64, rate: f64, uniform: f64) -> (f64, f64) {
    if !inforce.is_finite() || !rate.is_finite() || !uniform.is_finite() {
        return (f64::NAN, f64::NAN);
    }
    if inforce <= 0.0 {
        (0.0, 0.0)
    } else if rate <= 0.0 {
        (0.0, inforce)
    } else if rate >= 1.0 || uniform < rate {
        (inforce, 0.0)
    } else {
        (0.0, inforce)
    }
}

/// One decrement: `count` of the `inforce` leave at the monthly `rate`, and
/// `survivors` remain (`spec/ul-driver` D-15, REQ-404). The arithmetic of
/// every decrement, the driver's and UL's alike, so the engines decrement
/// alike to the bit.
#[inline]
pub fn decrement(inforce: f64, rate: f64) -> (f64, f64) {
    (inforce * rate, inforce * (1.0 - rate))
}

/// DEC-1 through the memo: [`monthly_rate`] of `annual`, computed only when
/// `annual`'s bits differ from the last call's. The same input bits give the
/// same output bits, so a hit returns exactly what the conversion would.
#[inline]
pub fn monthly_rate_memo(memo: &mut Memo, annual: f64) -> f64 {
    let bits = annual.to_bits();
    if bits != memo.annual_bits {
        *memo = Memo {
            annual_bits: bits,
            monthly: monthly_rate(annual),
        };
    }
    memo.monthly
}

#[inline]
fn modal_interval(premium_mode: u32) -> u32 {
    12 / premium_mode.clamp(1, 12)
}

/// DEC-2 — whether a policy month is a due date under a payment mode
/// (payments per year: 1, 2, 4 or 12). The schedule `modal_premium_due` pays
/// on, and the one ISWL's modal COI is assessed on, even after the premium
/// stops (`spec/iswl` R-2).
#[inline]
pub fn is_modal_due_month(premium_mode: u32, policy_month: u32) -> bool {
    let interval = modal_interval(premium_mode);
    let month_in_year = policy_month.saturating_sub(1) % 12;
    month_in_year.is_multiple_of(interval)
}

/// DEC-2 — `(premium_per_payment, payment_interval_months)` for an annual
/// premium and payment mode (`1, 2, 4, 12`, clamped to `1..=12`).
///
/// Divides `annual_premium` by the exact number of due months per year
/// (`12 / interval`), so `payment_interval` is always in `1..=12` (never `0`
/// for `premium_mode > 12`) and even non-divisor modes conserve
/// `annual_premium` over 12 months.
#[inline]
pub fn modal_schedule(annual_premium: f64, premium_mode: u32) -> (f64, u32) {
    let interval = modal_interval(premium_mode);
    let payments_per_year = 12 / interval;
    (annual_premium / payments_per_year as f64, interval)
}

/// DEC-2 — the premium due in a policy month under a payment mode.
///
/// Modal by `premium_mode` (payments per year: 1, 2, 4 or 12) on the block's
/// anniversary convention: annual mode pays at policy months 1, 13, 25 …;
/// semi-annual at 1, 7, 13 …; quarterly at 1, 4, 7, 10 …; monthly every month.
/// Each payment divides `annual_premium` by the exact number of due months per
/// year (`12 / interval`), so even non-divisor modes (e.g. `5`, `7`) conserve
/// the annual premium over 12 months instead of over-collecting.
#[inline]
pub fn modal_premium_due(annual_premium: f64, premium_mode: u32, policy_month: u32) -> f64 {
    let (per_payment, interval) = modal_schedule(annual_premium, premium_mode);
    let month_in_year = policy_month.saturating_sub(1) % 12;
    if month_in_year.is_multiple_of(interval) {
        per_payment
    } else {
        0.0
    }
}

/// The annual mortality rate for the clock's policy year, by issue age, policy
/// year and (for a generational table) calendar year. `None` when the table
/// has no rate; each caller turns that into its own error (REQ-109).
#[inline]
pub fn annual_mortality(
    mortality: &MortalityAssumptionSet,
    underwriting: Option<&UnderwritingAdjustments>,
    issue_age: u32,
    clock: &PolicyClock,
) -> Option<f64> {
    get_effective_mortality_rate(
        mortality,
        underwriting,
        issue_age,
        clock.policy_year(),
        clock.calendar_year(),
    )
}

/// The base annual lapse rate for a policy year; zero with no table, or where
/// the table has no rate.
#[inline]
pub fn annual_lapse(lapse: Option<&LapseTable>, issue_age: u32, policy_year: u32) -> f64 {
    lapse
        .and_then(|table| {
            <LapseTable as StaticAssumption>::base_rate(
                table,
                &LapseLookupParams {
                    issue_age,
                    policy_year,
                },
            )
        })
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D-5: the memo returns exactly what the conversion would, whether it
    /// hits or misses, and a rate that changes within a year (as ISWL's lapse
    /// can) is converted afresh.
    #[test]
    fn the_rate_memo_returns_the_conversions_bits() {
        let mut m = Memo::default();
        assert_eq!(
            monthly_rate_memo(&mut m, 0.0).to_bits(),
            monthly_rate(0.0).to_bits(),
            "fresh"
        );
        for annual in [0.06, 0.06, 0.0, 0.12, 0.12, 0.06, 1.0, 1e-300, 0.999_999] {
            assert_eq!(
                monthly_rate_memo(&mut m, annual).to_bits(),
                monthly_rate(annual).to_bits(),
                "{annual}"
            );
        }
    }

    /// D-15: the kernel's decrement is exactly the two expressions the driver
    /// and UL's steps wrote before it, so moving them onto it moves no bit.
    #[test]
    fn a_decrement_is_the_count_and_the_survivors() {
        for (inforce, rate) in [
            (1.0, 0.003),
            (0.8123, 0.07),
            (0.0, 0.5),
            (1e-12, 1.0),
            (0.5, 0.0),
        ] {
            let (count, survivors) = decrement(inforce, rate);
            assert_eq!(count.to_bits(), (inforce * rate).to_bits());
            assert_eq!(survivors.to_bits(), (inforce * (1.0 - rate)).to_bits());
        }
    }
    use crate::mortality::{MortalityTable, PrecomputedMortalityTable};

    #[test]
    fn twelve_monthly_survivorships_compound_to_the_annual_one() {
        for &q in &[0.0, 0.0001, 0.003, 0.05, 0.25, 0.9] {
            let survive = (0..12).fold(1.0, |s, _| s * (1.0 - monthly_rate(q)));
            assert!((survive - (1.0 - q)).abs() < 1e-15, "q {q}: {survive}");
        }
    }

    fn close(a: f64, b: f64, rel: f64) -> bool {
        (a - b).abs() <= rel * a.abs().max(b.abs()).max(1e-300)
    }

    // Ported unchanged from `fixed/monthly.rs` (REQ-303).
    #[test]
    fn modal_premium_sums_to_annual_and_pays_in_the_named_months() {
        for &mode in &[1u32, 2, 4, 12] {
            let paid: Vec<u32> = (1..=12)
                .filter(|&m| modal_premium_due(1_200.0, mode, m) > 0.0)
                .collect();
            let total: f64 = (1..=12).map(|m| modal_premium_due(1_200.0, mode, m)).sum();
            assert!(close(total, 1_200.0, 1e-12), "mode {mode}");
            let expected: Vec<u32> = match mode {
                1 => vec![1],
                2 => vec![1, 7],
                4 => vec![1, 4, 7, 10],
                _ => (1..=12).collect(),
            };
            assert_eq!(paid, expected, "mode {mode}");
        }
        // The rule is on policy months, not calendar: year two annual pays at 13.
        assert!(modal_premium_due(1_200.0, 1, 13) > 0.0);
        assert_eq!(modal_premium_due(1_200.0, 1, 14), 0.0);

        // Even non-divisor modes (0, 5, 7, 10, 15) must sum to annual_premium over 12 months.
        for mode in [0u32, 3, 5, 6, 7, 8, 9, 10, 11, 15] {
            let total: f64 = (1..=12).map(|m| modal_premium_due(1_200.0, mode, m)).sum();
            assert!(
                close(total, 1_200.0, 1e-11),
                "mode {mode} summed to {total}, expected 1200.0"
            );
        }
    }

    #[test]
    fn mortality_is_none_for_an_issue_age_the_table_does_not_cover() {
        let table = MortalityTable::new(vec![0.01; 10], 40, 41, 5, 0);
        let mort = MortalityAssumptionSet::new(
            PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]),
        );
        let clock = PolicyClock::at_issue(40, None);
        assert!(annual_mortality(&mort, None, 40, &clock).is_some());
        assert!(annual_mortality(&mort, None, 70, &PolicyClock::at_issue(70, None)).is_none());
    }

    #[test]
    fn lapse_is_zero_with_no_table() {
        assert_eq!(annual_lapse(None, 40, 1), 0.0);
    }

    #[test]
    fn monthly_decrement_clamps_and_compounds_to_annual() {
        assert_eq!(monthly_decrement(-0.1), 0.0);
        assert_eq!(monthly_decrement(0.0), 0.0);
        assert_eq!(monthly_decrement(1.0), 1.0);
        assert_eq!(monthly_decrement(1.5), 1.0);
        for &q in &[0.001, 0.05, 0.25, 0.75] {
            let m = monthly_decrement(q);
            assert!(close(1.0 - (1.0 - m).powi(12), q, 1e-12), "q={q}");
        }
    }

    #[test]
    fn modal_schedule_clamps_extreme_modes() {
        let (per_pay, interval) = modal_schedule(1_200.0, 24);
        assert_eq!(interval, 1);
        assert!(close(per_pay, 100.0, 1e-12));
        let (per_pay0, interval0) = modal_schedule(1_200.0, 0);
        assert_eq!(interval0, 12);
        assert!(close(per_pay0, 1_200.0, 1e-12));
    }

    #[test]
    fn discrete_uniform_is_deterministic_in_range_and_domain_separated() {
        let u0 = discrete_uniform(42, 0, "P1", 1, DecrementStream::Mortality);
        assert_eq!(
            u0.to_bits(),
            discrete_uniform(42, 0, "P1", 1, DecrementStream::Mortality).to_bits()
        );
        assert!((0.0..1.0).contains(&u0));
        assert_ne!(u0, discrete_uniform(42, 0, "P1", 1, DecrementStream::Lapse));
        assert_ne!(
            u0,
            discrete_uniform(43, 0, "P1", 1, DecrementStream::Mortality)
        );
        assert_ne!(
            u0,
            discrete_uniform(42, 1, "P1", 1, DecrementStream::Mortality)
        );
        assert_ne!(
            u0,
            discrete_uniform(42, 0, "P1", 2, DecrementStream::Mortality)
        );
        assert_ne!(
            discrete_uniform(7, 0, "ab", 1, DecrementStream::Mortality),
            discrete_uniform(7, 0, "a", 1, DecrementStream::Mortality)
        );
        for m in 1..=200 {
            let d = DiscreteDecrementDraws::from_key(99, m, "POL", m);
            assert!((0.0..1.0).contains(&d.mortality) && (0.0..1.0).contains(&d.lapse));
        }
        assert_eq!(
            serde_json::to_string(&DecrementMode::ExpectedFractional).unwrap(),
            r#"{"mode":"expected_fractional"}"#
        );
        assert_eq!(
            serde_json::to_string(&DecrementMode::DiscreteStochastic { seed: 42 }).unwrap(),
            r#"{"mode":"discrete_stochastic","seed":42}"#
        );
        let rt: DecrementMode =
            serde_json::from_str(r#"{"mode":"discrete_stochastic","seed":42}"#).unwrap();
        assert_eq!(rt, DecrementMode::DiscreteStochastic { seed: 42 });
    }

    #[test]
    fn decrement_stochastic_boundaries_and_non_finite_propagation() {
        assert_eq!(decrement_stochastic(0.0, 0.5, 0.0), (0.0, 0.0));
        assert_eq!(decrement_stochastic(-1.0, 0.5, 0.0), (0.0, 0.0));
        assert_eq!(decrement_stochastic(1.0, 0.0, 0.0), (0.0, 1.0));
        assert_eq!(decrement_stochastic(1.0, -0.2, 0.0), (0.0, 1.0));
        assert_eq!(decrement_stochastic(1.0, 1.0, 0.9999), (1.0, 0.0));
        assert_eq!(decrement_stochastic(1.0, 1.5, 0.9999), (1.0, 0.0));
        assert_eq!(decrement_stochastic(1.0, 0.3, 0.2999), (1.0, 0.0));
        assert_eq!(decrement_stochastic(1.0, 0.3, 0.3), (0.0, 1.0));
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let (d1, s1) = decrement_stochastic(bad, 0.3, 0.1);
            assert!(d1.is_nan() && s1.is_nan());
            let (d2, s2) = decrement_stochastic(1.0, bad, 0.1);
            assert!(d2.is_nan() && s2.is_nan());
            let (d3, s3) = decrement_stochastic(1.0, 0.3, bad);
            assert!(d3.is_nan() && s3.is_nan());
        }
    }

    #[test]
    fn decrement_mode_serde_rejects_mismatched_seed() {
        for bad in [
            r#"{"mode":"expected_fractional","seed":42}"#,
            r#"{"mode":"discrete_stochastic"}"#,
            r#"["discrete_stochastic",451]"#,
            r#"["expected_fractional"]"#,
            r#"{"mode":"expected_fractional","extra":1}"#,
            r#"{"mode":"expected_fractional","mode":"expected_fractional"}"#,
        ] {
            assert!(
                serde_json::from_str::<DecrementMode>(bad).is_err(),
                "expected error for {bad}"
            );
        }
        assert_eq!(
            serde_json::from_str::<DecrementMode>(r#"{"mode":"expected_fractional"}"#).unwrap(),
            DecrementMode::ExpectedFractional
        );
        assert_eq!(
            serde_json::from_str::<DecrementMode>(r#"{"mode":"discrete_stochastic","seed":42}"#)
                .unwrap(),
            DecrementMode::DiscreteStochastic { seed: 42 }
        );
    }
}
