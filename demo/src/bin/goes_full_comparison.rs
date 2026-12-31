//! GOES-faithful full distributional comparison — RIPS side (goes-verification PR-4).
//!
//! Generates the RIPS GOES-faithful Treasury-yield distribution at 10,000
//! scenarios (matching the NAIC GOES Basic Data Set population) and prints a
//! percentile grid (p5/p50/p95) over a horizon × tenor matrix. The GOES side of
//! the comparison is the full 10k population queried directly from ClickHouse
//! (`projections.goes_basic_data_set_20260331`); this binary supplies the RIPS
//! side, and the two are merged into the verification report.
//!
//! Determinism: fixed seed; identical output run-to-run. The initial curve is
//! read from the local SERT file (`goes_verify::default_sert_path()`, override
//! with `GOES_SERT_CSV`); skip-if-absent (prints a notice, exits 0).
//!
//! Run: `cargo run --release -p rips-demo --bin goes_full_comparison`
//! TSV-only (for merging): `... --bin goes_full_comparison -- --tsv`

use actuarial_math::scenario::goes_verify::{
    GOES_FACTOR_CORR, GOES_TREASURY, default_sert_path, generate_goes_yield_samples,
    generate_goes_yield_samples_anchored, read_goes_initial_spot_curve,
};

/// Horizon checkpoints in months: 0, 1y, 5y, 10y, 20y, 30y, 50y, 100y.
const CHECKPOINTS: &[u32] = &[0, 12, 60, 120, 240, 360, 600, 1200];
/// Tenors in months: 1y, 5y, 10y, 20y, 30y (the GOES spot columns we compare on).
const TENORS: &[u32] = &[12, 60, 120, 240, 360];
const NUM_SCENARIOS: u32 = 10_000;
const SEED: u64 = 20260331;

fn main() {
    let tsv = std::env::args().any(|a| a == "--tsv");
    // `--anchored` uses the GOES-faithful state fit (initial state = real-world
    // stationary means), which removes the long-horizon median drift.
    let anchored = std::env::args().any(|a| a == "--anchored");

    let path = default_sert_path();
    let Some(curve) = read_goes_initial_spot_curve(&path) else {
        eprintln!(
            "GOES SERT initial curve not found at {} — skipping (set GOES_SERT_CSV).",
            path.display()
        );
        return;
    };

    let months = *CHECKPOINTS.iter().max().unwrap();
    let r#gen = if anchored {
        generate_goes_yield_samples_anchored
    } else {
        generate_goes_yield_samples
    };
    let samples = r#gen(
        &curve,
        &GOES_TREASURY,
        GOES_FACTOR_CORR,
        SEED,
        NUM_SCENARIOS,
        months,
        CHECKPOINTS,
        TENORS,
    );

    if tsv {
        // Machine-readable: horizon_months  tenor_months  p5  p50  p95
        println!("horizon_months\ttenor_months\trips_p5\trips_p50\trips_p95");
        for (ci, &cp) in CHECKPOINTS.iter().enumerate() {
            for (ti, &ten) in TENORS.iter().enumerate() {
                let d = samples.dist(ci, ti);
                println!("{}\t{}\t{:.6}\t{:.6}\t{:.6}", cp, ten, d.p5, d.p50, d.p95);
            }
        }
        return;
    }

    let fit = if anchored {
        "mean-anchored state fit"
    } else {
        "curve-fit state (default)"
    };
    println!(
        "RIPS GOES-faithful Treasury-yield distribution — {NUM_SCENARIOS} scenarios, seed {SEED} [{fit}]"
    );
    println!("(p5 / p50 / p95 floored spot, percent)\n");
    print!("{:>8} |", "horizon");
    for &t in TENORS {
        print!("{:>22}", format!("{}y tenor", t / 12));
    }
    println!();
    println!("{}", "-".repeat(9 + TENORS.len() * 22));
    for (ci, &cp) in CHECKPOINTS.iter().enumerate() {
        let label = if cp == 0 {
            "t=0".to_string()
        } else {
            format!("{}y", cp / 12)
        };
        print!("{label:>8} |");
        for ti in 0..TENORS.len() {
            let d = samples.dist(ci, ti);
            print!(
                "{:>22}",
                format!(
                    "{:.2}/{:.2}/{:.2}",
                    d.p5 * 100.0,
                    d.p50 * 100.0,
                    d.p95 * 100.0
                )
            );
        }
        println!();
    }
}
