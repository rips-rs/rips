//! Derived reserve calculations.
//!
//! A derived reserve is computed from other reserve values and/or
//! policy-level aggregates using a simple formula. This avoids running
//! a separate inner-loop projection for reserves that are formulaic
//! functions of existing values.
//!
//! # Example: US tax reserves (post-TCJA IRC §807(d))
//!
//! `tax = min(stat, max(0.9281·stat, NSV))` — see [`us_tax_reserve`], which
//! composes a `MinOf` (the statutory cap) over a [`DerivedComponent::Nested`]
//! `MaxOf` (the federally prescribed reserve vs. net surrender value).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Definition of a derived reserve.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DerivedReserve {
    /// Name for the derived reserve (e.g., "tax", "gaap_floor").
    /// This becomes the key in the `total_reserves` HashMap.
    pub name: String,
    /// Formula for computing the reserve.
    pub formula: DerivedFormula,
}

/// How to combine components into the final derived reserve.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DerivedFormula {
    /// Single component (factor of another reserve or aggregate).
    Single(DerivedComponent),
    /// Maximum of multiple components.
    MaxOf { components: Vec<DerivedComponent> },
    /// Minimum of multiple components.
    MinOf { components: Vec<DerivedComponent> },
    /// Sum of multiple components.
    SumOf { components: Vec<DerivedComponent> },
}

/// A single component in a derived reserve formula.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DerivedComponent {
    /// A percentage/factor of an existing computed reserve.
    /// `value = source_reserve × factor`
    FactorOfReserve {
        /// Name of the source reserve (must already be in total_reserves).
        source_reserve: String,
        /// Multiplicative factor (e.g., 0.9281 for 92.81%).
        factor: f64,
    },
    /// A policy-level aggregate value.
    PolicyAggregate(PolicyAggregate),
    /// A fixed constant value (e.g., a regulatory floor).
    Constant(f64),
    /// A factor of a policy-level aggregate.
    FactorOfAggregate {
        aggregate: PolicyAggregate,
        factor: f64,
    },
    /// A nested formula — lets a `MinOf` / `MaxOf` contain another combinator
    /// so compound rules like the §807 tax reserve
    /// `min(stat, max(0.9281·stat, NSV))` are a single derived reserve.
    Nested(Box<DerivedFormula>),
}

/// Policy-level aggregate values available for derived reserve formulas.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PolicyAggregate {
    /// Total net surrender value: Σ(account_value - surrender_charge - loan_balance).
    NetSurrenderValue,
    /// Total account value: Σ(account_value × inforce).
    AccountValue,
    /// Total death benefit: Σ(death_benefit × inforce).
    DeathBenefit,
    /// Total policy loan balance.
    PolicyLoans,
}

/// Block-level aggregates needed for derived reserve computation.
#[derive(Debug, Clone)]
pub struct BlockAggregates {
    pub net_surrender_value: f64,
    pub account_value: f64,
    pub death_benefit: f64,
    pub policy_loans: f64,
}

impl DerivedReserve {
    /// The computed reserves this formula reads, each once, in first-use
    /// order. Empty for a formula built on aggregates and constants alone.
    pub fn reserve_sources(&self) -> Vec<&str> {
        let mut out = Vec::new();
        self.formula.collect_sources(&mut out);
        out
    }

    /// Compute the derived reserve value.
    pub fn compute(
        &self,
        existing_reserves: &HashMap<String, f64>,
        aggregates: &BlockAggregates,
    ) -> f64 {
        self.formula.evaluate(existing_reserves, aggregates)
    }
}

impl DerivedFormula {
    fn collect_sources<'a>(&'a self, out: &mut Vec<&'a str>) {
        let components: &[DerivedComponent] = match self {
            Self::Single(c) => std::slice::from_ref(c),
            Self::MaxOf { components }
            | Self::MinOf { components }
            | Self::SumOf { components } => components,
        };
        for c in components {
            match c {
                DerivedComponent::FactorOfReserve { source_reserve, .. } => {
                    if !out.contains(&source_reserve.as_str()) {
                        out.push(source_reserve);
                    }
                }
                DerivedComponent::Nested(inner) => inner.collect_sources(out),
                DerivedComponent::PolicyAggregate(_)
                | DerivedComponent::Constant(_)
                | DerivedComponent::FactorOfAggregate { .. } => {}
            }
        }
    }

    fn evaluate(&self, reserves: &HashMap<String, f64>, aggregates: &BlockAggregates) -> f64 {
        match self {
            Self::Single(c) => c.evaluate(reserves, aggregates),
            Self::MaxOf { components } => components
                .iter()
                .map(|c| c.evaluate(reserves, aggregates))
                .fold(f64::NEG_INFINITY, f64::max),
            Self::MinOf { components } => components
                .iter()
                .map(|c| c.evaluate(reserves, aggregates))
                .fold(f64::INFINITY, f64::min),
            Self::SumOf { components } => components
                .iter()
                .map(|c| c.evaluate(reserves, aggregates))
                .sum(),
        }
    }
}

impl DerivedComponent {
    fn evaluate(&self, reserves: &HashMap<String, f64>, aggregates: &BlockAggregates) -> f64 {
        match self {
            Self::FactorOfReserve {
                source_reserve,
                factor,
            } => reserves.get(source_reserve).copied().unwrap_or(0.0) * factor,
            Self::PolicyAggregate(agg) => agg.value(aggregates),
            Self::Constant(v) => *v,
            Self::FactorOfAggregate { aggregate, factor } => aggregate.value(aggregates) * factor,
            Self::Nested(formula) => formula.evaluate(reserves, aggregates),
        }
    }
}

impl PolicyAggregate {
    fn value(&self, agg: &BlockAggregates) -> f64 {
        match self {
            Self::NetSurrenderValue => agg.net_surrender_value,
            Self::AccountValue => agg.account_value,
            Self::DeathBenefit => agg.death_benefit,
            Self::PolicyLoans => agg.policy_loans,
        }
    }
}

/// Convenience: create a US tax reserve definition (post-TCJA IRC §807(d)).
///
/// `tax = min(stat, max(0.9281 · stat, NSV))` — the greater of the net surrender
/// value and the 92.81% applicable percentage of the statutory reserve, **not
/// exceeding** the statutory reserve. The outer `min` (the statutory cap) rarely
/// binds — `0.9281·stat ≤ stat`, and `NSV ≤ stat` whenever statutory reserves
/// hold their cash-value floor — but it is in the statute, so it is modeled.
pub fn us_tax_reserve(statutory_basis_name: &str) -> DerivedReserve {
    DerivedReserve {
        name: "tax".to_string(),
        // min(stat, max(0.9281·stat, NSV))
        formula: DerivedFormula::MinOf {
            components: vec![
                // statutory cap
                DerivedComponent::FactorOfReserve {
                    source_reserve: statutory_basis_name.to_string(),
                    factor: 1.0,
                },
                // greater of the federally prescribed reserve and NSV
                DerivedComponent::Nested(Box::new(DerivedFormula::MaxOf {
                    components: vec![
                        DerivedComponent::FactorOfReserve {
                            source_reserve: statutory_basis_name.to_string(),
                            factor: 0.9281,
                        },
                        DerivedComponent::PolicyAggregate(PolicyAggregate::NetSurrenderValue),
                    ],
                })),
            ],
        },
    }
}

/// Compute all derived reserves and insert them into the reserves map.
pub fn apply_derived_reserves(
    reserves: &mut HashMap<String, f64>,
    definitions: &[DerivedReserve],
    aggregates: &BlockAggregates,
) {
    for def in definitions {
        let value = def.compute(reserves, aggregates);
        reserves.insert(def.name.clone(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_reserves() -> HashMap<String, f64> {
        let mut m = HashMap::new();
        m.insert("statutory".to_string(), 1_000_000.0);
        m.insert("guaranteed".to_string(), 900_000.0);
        m
    }

    fn sample_aggregates() -> BlockAggregates {
        BlockAggregates {
            net_surrender_value: 850_000.0,
            account_value: 950_000.0,
            death_benefit: 1_500_000.0,
            policy_loans: 100_000.0,
        }
    }

    #[test]
    fn test_us_tax_reserve_statutory_wins() {
        let tax = us_tax_reserve("statutory");
        let reserves = sample_reserves();
        let agg = sample_aggregates();

        // 92.81% × 1,000,000 = 928,100 vs CSV = 850,000 → max = 928,100
        let value = tax.compute(&reserves, &agg);
        assert!(
            (value - 928_100.0).abs() < 1.0,
            "Tax reserve should be 92.81% of statutory: {value:.0}"
        );
    }

    #[test]
    fn test_us_tax_reserve_nsv_wins_below_cap() {
        // NSV between 0.9281·stat and stat: NSV wins the inner max, the
        // statutory cap does not bind. stat=900k → 0.9281·900k = 835,290 < NSV
        // (850k) < stat ⇒ tax = min(900k, max(835290, 850000)) = 850,000.
        let tax = us_tax_reserve("statutory");
        let mut reserves = HashMap::new();
        reserves.insert("statutory".to_string(), 900_000.0);
        let agg = sample_aggregates(); // NSV = 850,000
        let value = tax.compute(&reserves, &agg);
        assert!(
            (value - 850_000.0).abs() < 1.0,
            "Tax reserve should be NSV when it exceeds the factor and is below the cap: {value:.0}"
        );
    }

    #[test]
    fn test_us_tax_reserve_statutory_cap_binds() {
        // §807 cap: tax must not exceed the statutory reserve. When NSV (850k)
        // exceeds stat (800k), max(742480, 850000)=850000 is capped to stat.
        let tax = us_tax_reserve("statutory");
        let mut reserves = HashMap::new();
        reserves.insert("statutory".to_string(), 800_000.0);
        let agg = sample_aggregates(); // NSV = 850,000 > stat
        let value = tax.compute(&reserves, &agg);
        assert!(
            (value - 800_000.0).abs() < 1.0,
            "Tax reserve must be capped at the statutory reserve: {value:.0}"
        );
    }

    #[test]
    fn test_factor_of_reserve() {
        let def = DerivedReserve {
            name: "deficiency".to_string(),
            formula: DerivedFormula::Single(DerivedComponent::FactorOfReserve {
                source_reserve: "statutory".to_string(),
                factor: 1.05,
            }),
        };
        let reserves = sample_reserves();
        let agg = sample_aggregates();
        let value = def.compute(&reserves, &agg);
        assert!((value - 1_050_000.0).abs() < 1.0);
    }

    #[test]
    fn test_sum_of_components() {
        let def = DerivedReserve {
            name: "total".to_string(),
            formula: DerivedFormula::SumOf {
                components: vec![
                    DerivedComponent::FactorOfReserve {
                        source_reserve: "statutory".to_string(),
                        factor: 1.0,
                    },
                    DerivedComponent::PolicyAggregate(PolicyAggregate::PolicyLoans),
                ],
            },
        };
        let reserves = sample_reserves();
        let agg = sample_aggregates();
        // 1,000,000 + 100,000 = 1,100,000
        let value = def.compute(&reserves, &agg);
        assert!((value - 1_100_000.0).abs() < 1.0);
    }

    #[test]
    fn test_min_of_components() {
        let def = DerivedReserve {
            name: "floor".to_string(),
            formula: DerivedFormula::MinOf {
                components: vec![
                    DerivedComponent::PolicyAggregate(PolicyAggregate::AccountValue),
                    DerivedComponent::PolicyAggregate(PolicyAggregate::DeathBenefit),
                ],
            },
        };
        let agg = sample_aggregates();
        // min(950K, 1.5M) = 950K
        let value = def.compute(&HashMap::new(), &agg);
        assert!((value - 950_000.0).abs() < 1.0);
    }

    #[test]
    fn test_missing_source_reserve_defaults_to_zero() {
        let def = DerivedReserve {
            name: "test".to_string(),
            formula: DerivedFormula::Single(DerivedComponent::FactorOfReserve {
                source_reserve: "nonexistent".to_string(),
                factor: 0.5,
            }),
        };
        let value = def.compute(&HashMap::new(), &sample_aggregates());
        assert!(value.abs() < 1e-10, "Missing source should give 0: {value}");
    }

    #[test]
    fn test_apply_derived_reserves() {
        let mut reserves = sample_reserves();
        let agg = sample_aggregates();
        let definitions = vec![
            us_tax_reserve("statutory"),
            DerivedReserve {
                name: "gaap_floor".to_string(),
                formula: DerivedFormula::Single(DerivedComponent::PolicyAggregate(
                    PolicyAggregate::NetSurrenderValue,
                )),
            },
        ];

        apply_derived_reserves(&mut reserves, &definitions, &agg);

        assert!(reserves.contains_key("tax"), "Should have tax reserve");
        assert!(
            reserves.contains_key("gaap_floor"),
            "Should have gaap_floor"
        );
        assert!((reserves["gaap_floor"] - 850_000.0).abs() < 1.0);
    }

    #[test]
    fn test_constant_component() {
        let def = DerivedReserve {
            name: "minimum".to_string(),
            formula: DerivedFormula::MaxOf {
                components: vec![
                    DerivedComponent::Constant(500_000.0),
                    DerivedComponent::FactorOfReserve {
                        source_reserve: "statutory".to_string(),
                        factor: 0.5,
                    },
                ],
            },
        };
        let reserves = sample_reserves();
        let agg = sample_aggregates();
        // max(500K, 500K) = 500K (equal in this case)
        let value = def.compute(&reserves, &agg);
        assert!((value - 500_000.0).abs() < 1.0);
    }

    #[test]
    fn us_tax_reserve_matches_canonical_irc_807_tax_reserve_across_regimes() {
        let tax = us_tax_reserve("statutory");
        let stat = 1_000_000.0;
        let reserves = HashMap::from([("statutory".to_string(), stat)]);
        // 1. Statutory multiplier wins (NSV < 0.9281 * stat)
        // 2. CSV floor wins (0.9281 * stat < NSV < stat)
        // 3. Statutory cap binds (NSV > stat)
        for nsv in [850_000.0, 960_000.0, 1_050_000.0] {
            let agg = BlockAggregates {
                net_surrender_value: nsv,
                account_value: nsv,
                death_benefit: 1_500_000.0,
                policy_loans: 0.0,
            };
            let alm_val = tax.compute(&reserves, &agg);
            let canonical = flexible_engine::product_config::irc_807_tax_reserve(stat, 0.9281, nsv);
            assert_eq!(alm_val, canonical, "mismatch at nsv={nsv}");
        }
    }
}
