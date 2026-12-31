//! `assumptions-preview` subcommand (derived-assumptions T-041).
//!
//! Evaluates a scenario-derived blend (a `GoesBlend` JSON file) against the
//! procured GOES table and prints its distribution by month — the percentile
//! fan plus the adverse-tail CTE means. The authoring aid from design §7: see
//! what a blend implies, especially in the tail, before committing the weights.
//! JSON matches the engine's machine-consumable contract (RunConfigs are JSON).

use std::path::PathBuf;
use std::process::ExitCode;

use flexible_engine::{BlendPreview, GoesBlend};

/// Representative projection months when `--months` is omitted.
const DEFAULT_MONTHS: &[u32] = &[1, 6, 12, 24, 60, 120, 240, 360, 600, 1200];

pub(crate) fn run_assumptions_preview(
    blend: PathBuf,
    table: String,
    months: Option<String>,
    bps: bool,
) -> ExitCode {
    let months = match months {
        Some(csv) => match parse_months(&csv) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("invalid --months: {e}");
                return ExitCode::from(1);
            }
        },
        None => DEFAULT_MONTHS.to_vec(),
    };

    let text = match std::fs::read_to_string(&blend) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("could not read blend file {}: {e}", blend.display());
            return ExitCode::from(1);
        }
    };
    let blend: GoesBlend = match serde_json::from_str(&text) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("invalid blend JSON: {e}");
            return ExitCode::from(1);
        }
    };

    let by_month =
        match crate::scenario_clickhouse::preview_samples_by_month(&table, &blend, &months) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        };
    let preview = match BlendPreview::try_from_samples_by_month(&by_month) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    print!("{}", render_preview(&preview, bps));
    ExitCode::SUCCESS
}

fn parse_months(csv: &str) -> anyhow::Result<Vec<u32>> {
    csv.split(',')
        .map(|s| {
            s.trim()
                .parse::<u32>()
                .map_err(|_| anyhow::anyhow!("'{}' is not a month", s.trim()))
        })
        .collect()
}

/// Render a percentile + CTE table. `bps` scales decimal → basis points.
pub(crate) fn render_preview(preview: &BlendPreview, bps: bool) -> String {
    let k = if bps { 10_000.0 } else { 1.0 };
    let unit = if bps { "bps" } else { "decimal" };
    let mut out = String::new();
    out.push_str(&format!(
        "Blend distribution by month ({unit}); CTE90/CTE70 = mean of worst 10%/30%\n"
    ));
    out.push_str(&format!(
        "{:>6}  {:>7}  {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}  {:>9} {:>9}  {:>9}\n",
        "month", "n", "p05", "p25", "p50", "p75", "p95", "p99", "cte70", "cte90", "max"
    ));
    for s in &preview.months {
        out.push_str(&format!(
            "{:>6}  {:>7}  {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>9.2}  {:>9.2} {:>9.2}  {:>9.2}\n",
            s.month,
            s.n,
            s.p05 * k,
            s.p25 * k,
            s.p50 * k,
            s.p75 * k,
            s.p95 * k,
            s.p99 * k,
            s.cte70 * k,
            s.cte90 * k,
            s.max * k,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flexible_engine::MonthStats;

    #[test]
    fn parse_months_parses_csv() {
        assert_eq!(parse_months("1, 6, 12").unwrap(), vec![1, 6, 12]);
        assert!(parse_months("1,x").is_err());
    }

    #[test]
    fn render_preview_includes_header_and_rows() {
        let samples: Vec<f64> = (0..100).map(|i| i as f64 / 10_000.0).collect();
        let preview = BlendPreview {
            months: vec![MonthStats::from_samples(60, &samples).unwrap()],
        };
        let s = render_preview(&preview, true);
        assert!(s.contains("month"), "header: {s}");
        assert!(s.contains("cte90"));
        assert!(s.lines().any(|l| l.trim_start().starts_with("60")));
    }
}
