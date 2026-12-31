//! Assumption attribution decomposition demo.
//!
//! Runs a 20-year term product through a waterfall with mortality
//! and lapse adjustments to show how each layer moves results.
//!
//! Usage: cargo run -p rips-demo --bin attribution_demo

use actuarial_math::attribution::{
    AttributionConfig, AttributionInput, AttributionProduct, run_attribution,
};
use actuarial_math::decrement::lapse::{
    AdjustmentConditions, LapseAdjustment, LapseBasis, LapseMetadata, LapseTable,
};
use actuarial_math::fixed::TermLifeProduct;
use actuarial_math::mortality::adjustments::AdjustmentType;
use actuarial_math::mortality::{MortalityAdjustment, MortalityTable};

fn main() {
    // --- Base mortality table ---
    // Ages 30-60, up to 30 policy years
    // Simple qx that increases with attained age
    let min_age = 30u32;
    let max_age = 60u32;
    let max_years = 30u32;

    let mut rates = Vec::new();
    for issue_age in min_age..=max_age {
        for year in 1..=max_years {
            let attained_age = issue_age + year - 1;
            // Gompertz-ish: qx roughly doubles every 8-10 years
            let qx = 0.0005 * (1.09_f64).powi(attained_age as i32 - 30);
            rates.push(qx.min(1.0));
        }
    }
    let base_mortality = MortalityTable::new(rates, min_age, max_age, max_years, 0);

    // --- Single mortality adjustment: 10% reduction ---
    let mortality_adjustments = vec![MortalityAdjustment::new(
        "10% Mortality Reduction".to_string(),
        AdjustmentType::OverallFactor(0.90),
    )];

    // --- Lapse table with two adjustments ---
    // Base: typical shock lapse pattern
    let lapse_rates: Vec<f64> = (1..=20)
        .map(|yr| match yr {
            1 => 0.08,
            2 => 0.06,
            3 => 0.05,
            4 => 0.04,
            5..=10 => 0.03,
            _ => 0.02,
        })
        .collect();
    let lapse_metadata = LapseMetadata::new(
        "Sample_Lapse".to_string(),
        "Demo".to_string(),
        "1.0".to_string(),
        LapseBasis::HealthyLife,
    );
    let mut lapse_table = LapseTable::new_simple(lapse_rates, lapse_metadata, 1, 20).unwrap();

    // Adjustment 1: Company experience study shows 15% lower lapse overall
    lapse_table.add_adjustment(LapseAdjustment::multiplicative(
        "Company Experience (-15%)".to_string(),
        0.85,
    ));

    // Adjustment 2: Early-duration shock loading for years 1-3 (+2% additive)
    lapse_table.add_adjustment(
        LapseAdjustment::additive("Early Duration Shock (+2%)".to_string(), 0.02)
            .with_conditions(AdjustmentConditions::new().with_policy_year_range(1, 3)),
    );

    // --- Product: 20-year level term, $500K, age 40 ---
    let product = TermLifeProduct::new("T20-40", 40, 20, 500_000.0, 650.0);

    // --- Run attribution ---
    let input = AttributionInput {
        products: vec![AttributionProduct::TermLife(product)],
        base_mortality_table: &base_mortality,
        mortality_adjustments: &mortality_adjustments,
        lapse_table: &lapse_table,
        underwriting: None,
        config: AttributionConfig {
            discount_rate: 0.05,
            ..Default::default()
        },
    };

    let result = run_attribution(&input).unwrap();

    // --- Print results ---
    println!("=== Assumption Attribution Demo ===");
    println!("Product: 20-year term, $500K face, age 40, $650/yr premium");
    println!("Discount rate: 5%");
    println!("Strategy: {:?}", result.strategy);
    println!(
        "Variants: {} mortality + {} lapse = {} total",
        result.mortality_waterfall.len(),
        result.lapse_waterfall.len(),
        result.stats.total_variants
    );
    println!("Elapsed: {}ms\n", result.stats.elapsed_ms);

    // --- Mortality waterfall ---
    println!("--- Mortality Waterfall ---");
    println!(
        "{:<35} {:>12} {:>12} {:>12} {:>12}",
        "Variant", "PV Premium", "PV Benefit", "NPV", "Delta NPV"
    );
    println!("{}", "-".repeat(87));

    let mut prev_npv = None;
    for v in &result.mortality_waterfall {
        let cf = &v.cash_flows;
        let delta = match prev_npv {
            Some(prev) => format!("{:>12.2}", cf.total_npv - prev),
            None => String::from("           -"),
        };
        println!(
            "{:<35} {:>12.2} {:>12.2} {:>12.2} {}",
            v.label.label, cf.total_pv_premiums, cf.total_pv_benefits, cf.total_npv, delta
        );
        prev_npv = Some(cf.total_npv);
    }

    // --- Lapse waterfall ---
    println!("\n--- Lapse Waterfall (mortality held at final) ---");
    println!(
        "{:<40} {:>12} {:>12} {:>12} {:>12}",
        "Variant", "PV Premium", "PV Benefit", "NPV", "Delta NPV"
    );
    println!("{}", "-".repeat(92));

    prev_npv = None;
    for v in &result.lapse_waterfall {
        let cf = &v.cash_flows;
        let delta = match prev_npv {
            Some(prev) => format!("{:>12.2}", cf.total_npv - prev),
            None => String::from("           -"),
        };
        println!(
            "{:<40} {:>12.2} {:>12.2} {:>12.2} {}",
            v.label.label, cf.total_pv_premiums, cf.total_pv_benefits, cf.total_npv, delta
        );
        prev_npv = Some(cf.total_npv);
    }

    // --- Consistency check ---
    let mort_final = &result.mortality_waterfall.last().unwrap().cash_flows;
    let lapse_final = &result.lapse_waterfall.last().unwrap().cash_flows;
    println!("\n--- Consistency Check ---");
    println!(
        "Mortality waterfall final NPV: {:>12.2}",
        mort_final.total_npv
    );
    println!(
        "Lapse waterfall final NPV:     {:>12.2}",
        lapse_final.total_npv
    );
    println!(
        "Difference:                    {:>12.6}",
        (mort_final.total_npv - lapse_final.total_npv).abs()
    );

    // --- Per-period comparison: base vs production ---
    println!("\n--- Per-Period: Base (no adjustments) vs Production (all adjustments) ---");
    let base_mort = &result.mortality_waterfall[0].cash_flows;
    let production = lapse_final;

    println!(
        "{:>4} {:>12} {:>12} {:>12} {:>12} {:>10} {:>10}",
        "Year", "Base Prem", "Prod Prem", "Base Death", "Prod Death", "Base lx", "Prod lx"
    );
    println!("{}", "-".repeat(82));
    for i in 0..base_mort.periods.len() {
        let bp = &base_mort.periods[i];
        let pp = &production.periods[i];
        println!(
            "{:>4} {:>12.2} {:>12.2} {:>12.2} {:>12.2} {:>10.6} {:>10.6}",
            bp.period,
            bp.total_premium,
            pp.total_premium,
            bp.total_death_benefit,
            pp.total_death_benefit,
            bp.total_eop_inforce,
            pp.total_eop_inforce,
        );
    }
}
