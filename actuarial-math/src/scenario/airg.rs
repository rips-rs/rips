//! AIRG (Academy Interest Rate Generator) CSV scenario reader.
//!
//! Parses CSV output from the AIRG tool (or the airg-stochastic-rust
//! Rust implementation) into [`GeneratedScenario`] paths that the ALM
//! orchestrator can consume identically to CIR-generated scenarios.
//!
//! # File format
//!
//! Interest rate files (`UST_*.csv`): one row per scenario, columns
//! `Scenario, Period1, Period2, …, PeriodN` with annualized rates.
//!
//! Equity files (`AGGR.csv`, `US.csv`, etc.): same layout with
//! cumulative total-return index values.
//!
//! # Usage
//!
//! ```ignore
//! use actuarial_math::scenario::airg::{AirgReader, AirgConfig};
//!
//! let config = AirgConfig {
//!     directory: "./data/scenarios/airg-sample".into(),
//!     credit_spread: 0.01,
//!     tenor_files: AirgConfig::standard_tenor_files(),
//!     equity_file: Some("AGGR.csv".into()),
//! };
//!
//! let scenarios = AirgReader::load(&config)?;
//! ```

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use super::ScenarioError;
use super::generator::{GeneratedMonth, GeneratedScenario};

/// Maps AIRG CSV filenames to Treasury tenor months.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenorFile {
    pub filename: String,
    pub tenor_months: u32,
}

/// Configuration for loading AIRG scenario output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AirgConfig {
    /// Directory containing the AIRG CSV output files.
    pub directory: PathBuf,
    /// Credit spread to apply (AIRG outputs risk-free rates only).
    pub credit_spread: f64,
    /// Mapping of CSV filenames to tenor months, ordered by maturity.
    pub tenor_files: Vec<TenorFile>,
    /// Optional equity return file (cumulative total-return index).
    pub equity_file: Option<String>,
    /// Optional limit on number of scenarios to load (None = all).
    pub max_scenarios: Option<u32>,
}

impl AirgConfig {
    /// Standard AIRG tenor file mapping matching the default output.
    pub fn standard_tenor_files() -> Vec<TenorFile> {
        vec![
            TenorFile {
                filename: "UST_3m.csv".into(),
                tenor_months: 3,
            },
            TenorFile {
                filename: "UST_6m.csv".into(),
                tenor_months: 6,
            },
            TenorFile {
                filename: "UST_1y.csv".into(),
                tenor_months: 12,
            },
            TenorFile {
                filename: "UST_2y.csv".into(),
                tenor_months: 24,
            },
            TenorFile {
                filename: "UST_3y.csv".into(),
                tenor_months: 36,
            },
            TenorFile {
                filename: "UST_5y.csv".into(),
                tenor_months: 60,
            },
            TenorFile {
                filename: "UST_7y.csv".into(),
                tenor_months: 84,
            },
            TenorFile {
                filename: "UST_10y.csv".into(),
                tenor_months: 120,
            },
            TenorFile {
                filename: "UST_20y.csv".into(),
                tenor_months: 240,
            },
            TenorFile {
                filename: "UST_30y.csv".into(),
                tenor_months: 360,
            },
        ]
    }
}

pub type RawAirgFile = (String, Vec<u8>);
type LoadedTenorFile = (u32, String, Vec<u8>, RateMatrix);

/// Reads AIRG CSV output and produces `GeneratedScenario` paths.
pub struct AirgReader;

/// Raw matrix: rows = scenarios, cols = periods.
struct RateMatrix {
    data: Vec<Vec<f64>>,
}

impl AirgReader {
    /// Load scenarios from AIRG CSV files.
    ///
    /// Returns one `GeneratedScenario` per row (scenario) found in the
    /// interest rate files. All tenor files must have the same number of
    /// scenarios and periods.
    pub fn load(config: &AirgConfig) -> Result<Vec<GeneratedScenario>, ScenarioError> {
        Self::load_with_raw_files(config).map(|(scenarios, _)| scenarios)
    }

    /// Load scenarios from AIRG CSV files, returning both the generated
    /// scenarios and the exact sorted `(filename, raw_bytes)` consumed so
    /// replay capture can pin the exact open-time bytes (`#849`).
    pub fn load_with_raw_files(
        config: &AirgConfig,
    ) -> Result<(Vec<GeneratedScenario>, Vec<RawAirgFile>), ScenarioError> {
        if config.tenor_files.is_empty() {
            return Err(ScenarioError::InvalidParameters(
                "At least one tenor file is required".into(),
            ));
        }

        // Load all tenor matrices in parallel, retaining raw bytes once read.
        let tenor_results: Vec<Result<LoadedTenorFile, ScenarioError>> = config
            .tenor_files
            .par_iter()
            .map(|tf| {
                let path = config.directory.join(&tf.filename);
                let bytes = std::fs::read(&path).map_err(|e| {
                    ScenarioError::InvalidParameters(format!(
                        "Cannot open {}: {}",
                        path.display(),
                        e
                    ))
                })?;
                let label = path.display().to_string();
                let matrix = Self::read_csv_bytes(&label, &bytes)?;
                Ok((tf.tenor_months, tf.filename.clone(), bytes, matrix))
            })
            .collect();

        let mut tenor_data: Vec<(u32, RateMatrix)> = Vec::with_capacity(tenor_results.len());
        let mut raw_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(tenor_results.len() + 1);
        for result in tenor_results {
            let (tenor, filename, bytes, matrix) = result?;
            tenor_data.push((tenor, matrix));
            raw_files.push((filename, bytes));
        }

        // Sort by tenor for consistent yield curve ordering
        tenor_data.sort_by_key(|(tenor, _)| *tenor);

        // Validate dimensions match across all tenor files
        let num_scenarios = tenor_data[0].1.data.len();
        let num_periods = tenor_data[0].1.data[0].len();

        for (tenor, matrix) in &tenor_data {
            if matrix.data.len() != num_scenarios {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Tenor {}m has {} scenarios, expected {}",
                    tenor,
                    matrix.data.len(),
                    num_scenarios
                )));
            }
            if !matrix.data.is_empty() && matrix.data[0].len() != num_periods {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Tenor {}m has {} periods, expected {}",
                    tenor,
                    matrix.data[0].len(),
                    num_periods
                )));
            }
        }

        // Load equity data if configured
        let equity_data = if let Some(ref equity_file) = config.equity_file {
            let path = config.directory.join(equity_file);
            let bytes = std::fs::read(&path).map_err(|e| {
                ScenarioError::InvalidParameters(format!("Cannot open {}: {}", path.display(), e))
            })?;
            let label = path.display().to_string();
            let matrix = Self::read_csv_bytes(&label, &bytes)?;
            raw_files.push((equity_file.clone(), bytes));
            if matrix.data.len() != num_scenarios {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Equity file has {} scenarios, expected {}",
                    matrix.data.len(),
                    num_scenarios
                )));
            }
            if matrix.data[0].len() < num_periods {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Equity file has {} periods, expected at least {}",
                    matrix.data[0].len(),
                    num_periods
                )));
            }
            Some(matrix)
        } else {
            None
        };

        // Detect whether the equity series is a multiplicative wealth index
        // starting near 1.0 (e.g. `va-rw-sample/US.csv`, Period1 ~ 0.970)
        // vs an additive cumulative return series starting near 0.0 (e.g.
        // `airg-sample/AGGR.csv`, Period1 ~ 0.012).
        let equity_is_wealth_index = equity_data
            .as_ref()
            .and_then(|eq| eq.data.first().and_then(|row| row.first()))
            .is_some_and(|&v| v > 0.5);

        if equity_is_wealth_index && let Some(ref eq) = equity_data {
            for (s_idx, row) in eq.data.iter().enumerate() {
                for (p_idx, &v) in row.iter().take(num_periods).enumerate() {
                    if v <= 0.0 {
                        return Err(ScenarioError::NumericalError(format!(
                            "Equity wealth index value must be > 0.0 (scenario {}, period {}: {v})",
                            s_idx + 1,
                            p_idx + 1
                        )));
                    }
                }
            }
        }

        // Cap scenarios if configured
        let effective_scenarios = match config.max_scenarios {
            Some(max) => (max as usize).min(num_scenarios),
            None => num_scenarios,
        };

        // Assemble GeneratedScenarios
        let scenarios: Vec<GeneratedScenario> = (0..effective_scenarios)
            .into_par_iter()
            .map(|scenario_idx| {
                let mut months = Vec::with_capacity(num_periods);

                for period in 0..num_periods {
                    // Build yield curve from all tenor files
                    let yield_curve: Vec<(u32, f64)> = tenor_data
                        .iter()
                        .map(|(tenor, matrix)| (*tenor, matrix.data[scenario_idx][period]))
                        .collect();

                    // Use shortest tenor as proxy for risk-free short rate
                    let risk_free_rate = yield_curve[0].1;

                    // Compute monthly equity return from either a multiplicative
                    // total-return wealth index (starting at 1.0) or an additive
                    // cumulative return series (starting at 0.0).
                    let equity_return = equity_data.as_ref().map(|eq| {
                        let current = eq.data[scenario_idx][period];
                        if equity_is_wealth_index {
                            let prev = if period == 0 {
                                1.0
                            } else {
                                eq.data[scenario_idx][period - 1]
                            };
                            current / prev - 1.0
                        } else if period == 0 {
                            current
                        } else {
                            current - eq.data[scenario_idx][period - 1]
                        }
                    });

                    months.push(GeneratedMonth {
                        month: period as u32,
                        risk_free_rate,
                        credit_spread: config.credit_spread,
                        yield_curve,
                        equity_return,
                        // AIRG uses a 2-factor Vasicek model, not 3-factor CIR,
                        // so factor values are zeroed out. Inner-loop reserves
                        // will use deterministic fallback.
                        asset_class_returns: None,
                        factor_values: [0.0, 0.0, 0.0],
                        derived: Vec::new(),
                    });
                }

                GeneratedScenario {
                    scenario_index: scenario_idx as u32,
                    months,
                }
            })
            .collect();

        raw_files.sort_by(|a, b| a.0.cmp(&b.0));
        Ok((scenarios, raw_files))
    }

    /// Read a single AIRG CSV file from raw bytes into a rate matrix.
    ///
    /// Expected format: `Scenario,Period1,Period2,...,PeriodN`
    fn read_csv_bytes(label: &str, bytes: &[u8]) -> Result<RateMatrix, ScenarioError> {
        let mut reader = csv::Reader::from_reader(bytes);

        let mut data: Vec<Vec<f64>> = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();

        for result in reader.records() {
            let record = result.map_err(|e| {
                ScenarioError::InvalidParameters(format!("CSV parse error in {label}: {e}"))
            })?;

            let scen_id = record.get(0).map(str::trim).unwrap_or("");
            if scen_id.is_empty() {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Empty scenario ID in {label}"
                )));
            }
            if !seen_ids.insert(scen_id.to_string()) {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Duplicate scenario ID '{scen_id}' in {label}"
                )));
            }

            // Skip the first column (Scenario number), parse remaining as finite f64
            let row: Vec<f64> = record
                .iter()
                .skip(1)
                .map(|val| {
                    let parsed = val.parse::<f64>().map_err(|e| {
                        ScenarioError::NumericalError(format!(
                            "Cannot parse '{val}' as f64 in {label}: {e}"
                        ))
                    })?;
                    if !parsed.is_finite() {
                        return Err(ScenarioError::NumericalError(format!(
                            "Non-finite value '{val}' in {label}"
                        )));
                    }
                    Ok(parsed)
                })
                .collect::<Result<Vec<_>, _>>()?;

            if let Some(first) = data.first()
                && row.len() != first.len()
            {
                return Err(ScenarioError::InvalidParameters(format!(
                    "Inconsistent period count in {label}: row {} has {} periods, expected {}",
                    data.len() + 1,
                    row.len(),
                    first.len()
                )));
            }

            data.push(row);
        }

        if data.is_empty() {
            return Err(ScenarioError::InvalidParameters(format!(
                "No data rows in {label}"
            )));
        }

        Ok(RateMatrix { data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    fn write_csv(path: &std::path::Path, rows: &[Vec<f64>]) {
        let periods = rows[0].len();
        let mut out = String::from("Scenario");
        for p in 1..=periods {
            out.push_str(&format!(",Period{p}"));
        }
        out.push('\n');
        for (i, row) in rows.iter().enumerate() {
            out.push_str(&(i + 1).to_string());
            for v in row {
                out.push_str(&format!(",{v:.6}"));
            }
            out.push('\n');
        }
        std::fs::write(path, out).unwrap();
    }

    fn sample_dir() -> PathBuf {
        static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
        let dir = DIR.get_or_init(|| {
            let tmp = tempfile::tempdir().unwrap();
            let n_scenarios = 11usize;
            let n_periods = 360usize;
            let tenors = [
                ("UST_3m.csv", 0.025),
                ("UST_1y.csv", 0.030),
                ("UST_2y.csv", 0.035),
                ("UST_5y.csv", 0.042),
                ("UST_10y.csv", 0.050),
                ("UST_30y.csv", 0.060),
            ];
            for (name, base) in tenors {
                let rows: Vec<Vec<f64>> = (0..n_scenarios)
                    .map(|s| {
                        (0..n_periods)
                            .map(|p| {
                                let wave = 0.005 * ((p as f64) * 0.05 + (s as f64) * 0.3).sin();
                                (base + (s as f64) * 0.001 + wave).max(0.001)
                            })
                            .collect()
                    })
                    .collect();
                write_csv(&tmp.path().join(name), &rows);
            }
            // Wealth index starting at 1.0 with modest deterministic monthly returns (|r0| < 0.5).
            let eq_rows: Vec<Vec<f64>> = (0..n_scenarios)
                .map(|s| {
                    let mut idx = 1.0;
                    let mut row = Vec::with_capacity(n_periods);
                    for p in 0..n_periods {
                        let r = 0.005 + 0.01 * ((p as f64) * 0.1 + (s as f64) * 0.4).sin();
                        idx *= 1.0 + r;
                        row.push(idx);
                    }
                    row
                })
                .collect();
            write_csv(&tmp.path().join("AGGR.csv"), &eq_rows);
            tmp
        });
        dir.path().to_path_buf()
    }

    #[test]
    fn test_load_interest_rates_only() {
        let config = AirgConfig {
            directory: sample_dir(),
            credit_spread: 0.01,
            tenor_files: vec![
                TenorFile {
                    filename: "UST_3m.csv".into(),
                    tenor_months: 3,
                },
                TenorFile {
                    filename: "UST_1y.csv".into(),
                    tenor_months: 12,
                },
                TenorFile {
                    filename: "UST_2y.csv".into(),
                    tenor_months: 24,
                },
                TenorFile {
                    filename: "UST_5y.csv".into(),
                    tenor_months: 60,
                },
                TenorFile {
                    filename: "UST_10y.csv".into(),
                    tenor_months: 120,
                },
                TenorFile {
                    filename: "UST_30y.csv".into(),
                    tenor_months: 360,
                },
            ],
            equity_file: None,
            max_scenarios: None,
        };

        let scenarios = AirgReader::load(&config).unwrap();

        // Sample file has 11 scenarios (header + 11 data rows)
        assert_eq!(scenarios.len(), 11);

        // Each scenario should have 360 periods
        for s in &scenarios {
            assert_eq!(s.months.len(), 360);
        }

        // Yield curve should have 6 tenors at each month
        let first_month = &scenarios[0].months[0];
        assert_eq!(first_month.yield_curve.len(), 6);

        // Tenors should be sorted
        let tenors: Vec<u32> = first_month.yield_curve.iter().map(|(t, _)| *t).collect();
        assert_eq!(tenors, vec![3, 12, 24, 60, 120, 360]);

        // Rates should be reasonable (positive, < 20%)
        for (_, rate) in &first_month.yield_curve {
            assert!(*rate > 0.0 && *rate < 0.20, "Rate {} out of range", rate);
        }

        // No equity when not configured
        assert!(first_month.equity_return.is_none());

        // Factor values should be zeroed (not CIR)
        assert_eq!(first_month.factor_values, [0.0, 0.0, 0.0]);
    }

    #[test]
    fn test_load_with_equity() {
        let config = AirgConfig {
            directory: sample_dir(),
            credit_spread: 0.01,
            tenor_files: vec![TenorFile {
                filename: "UST_10y.csv".into(),
                tenor_months: 120,
            }],
            equity_file: Some("AGGR.csv".into()),
            max_scenarios: None,
        };

        let scenarios = AirgReader::load(&config).unwrap();
        assert_eq!(scenarios.len(), 11);

        // Equity returns should be present
        for s in &scenarios {
            for m in &s.months {
                assert!(m.equity_return.is_some());
                let ret = m.equity_return.unwrap();
                assert!(ret.is_finite(), "Equity return must be finite");
            }
        }

        // First month return should be small (one month of growth)
        let first_ret = scenarios[0].months[0].equity_return.unwrap();
        assert!(
            first_ret.abs() < 0.5,
            "First month return {} seems unreasonable",
            first_ret
        );
    }

    #[test]
    fn test_load_wealth_index_equity() {
        let tmp = tempfile::tempdir().unwrap();
        let ust_rows: Vec<Vec<f64>> = (0..2)
            .map(|s| (0..12).map(|p| 0.035 + 0.001 * ((s + p) as f64)).collect())
            .collect();
        write_csv(&tmp.path().join("UST_10y.csv"), &ust_rows);
        let us_rows = vec![
            vec![
                0.970473, 1.024173, 0.99, 1.01, 1.02, 1.03, 1.01, 1.04, 1.05, 1.06, 1.07, 1.08,
            ],
            vec![
                1.01, 1.02, 1.03, 1.04, 1.05, 1.06, 1.07, 1.08, 1.09, 1.10, 1.11, 1.12,
            ],
        ];
        write_csv(&tmp.path().join("US.csv"), &us_rows);
        let config = AirgConfig {
            directory: tmp.path().to_path_buf(),
            credit_spread: 0.01,
            tenor_files: vec![TenorFile {
                filename: "UST_10y.csv".into(),
                tenor_months: 120,
            }],
            equity_file: Some("US.csv".into()),
            max_scenarios: Some(2),
        };
        let scenarios = AirgReader::load(&config).unwrap();
        assert_eq!(scenarios.len(), 2);
        // Clean-room synthetic Scenario 1: Period1 = 0.970473 (wealth index from 1.0 -> r0 = -0.029527),
        // Period2 = 1.024173 (r1 = 1.024173 / 0.970473 - 1.0 = +0.055334).
        let r0 = scenarios[0].months[0].equity_return.unwrap();
        let r1 = scenarios[0].months[1].equity_return.unwrap();
        assert!((r0 - (0.970473 - 1.0)).abs() < 1e-6, "unexpected r0={r0}");
        assert!(
            (r1 - (1.024173 / 0.970473 - 1.0)).abs() < 1e-6,
            "unexpected r1={r1}"
        );
    }

    #[test]
    fn test_max_scenarios_cap() {
        let config = AirgConfig {
            directory: sample_dir(),
            credit_spread: 0.01,
            tenor_files: vec![TenorFile {
                filename: "UST_10y.csv".into(),
                tenor_months: 120,
            }],
            equity_file: None,
            max_scenarios: Some(5),
        };

        let scenarios = AirgReader::load(&config).unwrap();
        assert_eq!(scenarios.len(), 5);
    }

    #[test]
    fn test_risk_free_rate_from_short_tenor() {
        let config = AirgConfig {
            directory: sample_dir(),
            credit_spread: 0.01,
            tenor_files: vec![
                TenorFile {
                    filename: "UST_3m.csv".into(),
                    tenor_months: 3,
                },
                TenorFile {
                    filename: "UST_10y.csv".into(),
                    tenor_months: 120,
                },
            ],
            equity_file: None,
            max_scenarios: Some(1),
        };

        let scenarios = AirgReader::load(&config).unwrap();
        let month = &scenarios[0].months[0];

        // risk_free_rate should equal the 3m tenor (shortest)
        let three_month_rate = month.yield_curve.iter().find(|(t, _)| *t == 3).unwrap().1;
        assert!(
            (month.risk_free_rate - three_month_rate).abs() < 1e-10,
            "risk_free_rate should come from shortest tenor"
        );
    }

    #[test]
    fn test_credit_spread_applied() {
        let config = AirgConfig {
            directory: sample_dir(),
            credit_spread: 0.015,
            tenor_files: vec![TenorFile {
                filename: "UST_10y.csv".into(),
                tenor_months: 120,
            }],
            equity_file: None,
            max_scenarios: Some(1),
        };

        let scenarios = AirgReader::load(&config).unwrap();
        assert!(
            (scenarios[0].months[0].credit_spread - 0.015).abs() < 1e-10,
            "Credit spread should be passed through from config"
        );
    }

    #[test]
    fn test_missing_file_error() {
        let config = AirgConfig {
            directory: sample_dir(),
            credit_spread: 0.01,
            tenor_files: vec![TenorFile {
                filename: "NONEXISTENT.csv".into(),
                tenor_months: 120,
            }],
            equity_file: None,
            max_scenarios: None,
        };

        let result = AirgReader::load(&config);
        assert!(result.is_err());
    }

    #[test]
    fn test_empty_tenor_files_error() {
        let config = AirgConfig {
            directory: sample_dir(),
            credit_spread: 0.01,
            tenor_files: vec![],
            equity_file: None,
            max_scenarios: None,
        };

        let result = AirgReader::load(&config);
        assert!(result.is_err());
    }

    #[test]
    fn test_short_equity_file_returns_error_instead_of_panicking() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("UST10.csv"),
            "Scenario,P1,P2,P3\n1,0.03,0.031,0.032\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("EQ.csv"), "Scenario,P1,P2\n1,0.01,0.02\n").unwrap();

        let config = AirgConfig {
            directory: dir.path().to_path_buf(),
            credit_spread: 0.005,
            tenor_files: vec![TenorFile {
                filename: "UST10.csv".into(),
                tenor_months: 120,
            }],
            equity_file: Some("EQ.csv".into()),
            max_scenarios: None,
        };

        let err = AirgReader::load(&config).unwrap_err().to_string();
        assert!(err.contains("periods"), "{err}");
    }

    #[test]
    fn test_duplicate_scenario_id_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("UST10.csv"),
            "Scenario,P1,P2,P3\n1,0.03,0.031,0.032\n1,0.04,0.041,0.042\n",
        )
        .unwrap();

        let config = AirgConfig {
            directory: dir.path().to_path_buf(),
            credit_spread: 0.005,
            tenor_files: vec![TenorFile {
                filename: "UST10.csv".into(),
                tenor_months: 120,
            }],
            equity_file: None,
            max_scenarios: None,
        };

        let err = AirgReader::load(&config).unwrap_err().to_string();
        assert!(err.contains("Duplicate scenario ID '1'"), "{err}");
    }
}
