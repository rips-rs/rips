//! Shared helpers for the demo and benchmark binaries.

use std::path::PathBuf;

/// Resolve the data root for demo/benchmark binaries:
/// `--data-dir <path>` or `--data-dir=<path>` CLI flag, then `RIPS_DATA_DIR`,
/// then `"data"`.
pub fn resolve_data_dir() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            if let Some(dir) = args.next() {
                return PathBuf::from(dir);
            }
        } else if let Some(dir) = arg.strip_prefix("--data-dir=") {
            return PathBuf::from(dir);
        }
    }
    if let Ok(dir) = std::env::var("RIPS_DATA_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    PathBuf::from("data")
}

/// Synthetic monthly mortality table (1440 entries, ages 0–120) for remote-worker
/// demo/scale benchmarks so batches satisfy the worker's required-mortality gate (A7).
pub fn synthetic_mortality_table() -> Vec<f32> {
    (0..1440u32)
        .map(|age_month| {
            let age_years = age_month as f64 / 12.0;
            let annual_qx = 0.0005 * 1.1_f64.powf(age_years / 10.0);
            (1.0 - (1.0 - annual_qx).powf(1.0 / 12.0)) as f32
        })
        .collect()
}

pub mod contracts {
    //! The contract rows the benchmarks project, read from the engine's
    //! header-driven inforce CSV (columns by name, any order).

    use std::fs::File;
    use std::io::{BufRead, BufReader};
    use std::path::Path;

    /// The fields a benchmark needs to build a product and a policy.
    pub struct Contract {
        pub gender: String,
        pub risk_class: String,
        pub issue_age: u32,
        pub face_amount: f64,
    }

    /// Load contracts from an inforce CSV, reading `gender`, `risk_class`,
    /// `issue_age` and `face_amount` by column name. Panics on a missing
    /// column or an unparseable field — these are fixed benchmark inputs.
    pub fn load_contracts(path: impl AsRef<Path>) -> Vec<Contract> {
        let path = path.as_ref();
        let file = File::open(path).unwrap_or_else(|e| panic!("Cannot open {path:?}: {e}"));
        let mut lines = BufReader::new(file).lines();
        let header = lines.next().expect("empty contracts CSV").unwrap();
        let columns: Vec<&str> = header.split(',').map(str::trim).collect();
        let col = |name: &str| {
            columns
                .iter()
                .position(|c| *c == name)
                .unwrap_or_else(|| panic!("{path:?} has no '{name}' column"))
        };
        let (g, rc, age, face) = (
            col("gender"),
            col("risk_class"),
            col("issue_age"),
            col("face_amount"),
        );
        lines
            .map(Result::unwrap)
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let fields: Vec<&str> = line.split(',').map(str::trim).collect();
                Contract {
                    gender: fields[g].to_string(),
                    risk_class: fields[rc].to_string(),
                    issue_age: fields[age].parse().unwrap(),
                    face_amount: fields[face].parse().unwrap(),
                }
            })
            .collect()
    }
}
