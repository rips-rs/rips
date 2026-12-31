//! Credit spread curves by asset class and credit rating.
//!
//! Loads from CSV with columns `Rating,Asset_Class,Tenor_Months,Spread`
//! where spreads are annualized (e.g., 0.0065 = 65bps). Interpolates
//! linearly on tenor within each (rating, asset_class) pair; flat
//! extrapolation beyond endpoints.
//!
//! # CSV format
//!
//! ```csv
//! Rating,Asset_Class,Tenor_Months,Spread
//! 1,Corporate,12,0.0040
//! 1,Corporate,60,0.0055
//! 1,Corporate,120,0.0065
//! 1,Corporate,360,0.0080
//! 2,Corporate,12,0.0070
//! 2,Corporate,60,0.0090
//! 2,Corporate,120,0.0110
//! ```
//!
//! Rating can be NAIC numeric (1-6) or letter (AAA, AA, A, BBB, BB, B).
//! Asset class is a free-form string matching portfolio holdings.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// A single (rating, asset_class) spread curve.
#[derive(Debug, Clone)]
struct SpreadCurve {
    /// (tenor_months, annualized spread) sorted by tenor.
    tenors: Vec<(u32, f64)>,
}

impl SpreadCurve {
    fn new(mut tenors: Vec<(u32, f64)>) -> Self {
        tenors.sort_by_key(|&(t, _)| t);
        Self { tenors }
    }

    /// Interpolated spread at the given tenor. Linear interpolation,
    /// flat extrapolation at both ends.
    fn spread_at(&self, tenor_months: u32) -> f64 {
        if self.tenors.is_empty() {
            return 0.0;
        }
        if tenor_months <= self.tenors[0].0 {
            return self.tenors[0].1;
        }
        let last = self.tenors.len() - 1;
        if tenor_months >= self.tenors[last].0 {
            return self.tenors[last].1;
        }

        let upper_idx = self
            .tenors
            .iter()
            .position(|&(t, _)| t >= tenor_months)
            .unwrap();

        if self.tenors[upper_idx].0 == tenor_months {
            return self.tenors[upper_idx].1;
        }

        let (t1, s1) = self.tenors[upper_idx - 1];
        let (t2, s2) = self.tenors[upper_idx];
        let alpha = (tenor_months - t1) as f64 / (t2 - t1) as f64;
        s1 + alpha * (s2 - s1)
    }
}

/// Credit spread lookup table indexed by `rating_key -> asset_class -> SpreadCurve`.
///
/// Nested maps allow zero-allocation borrowed lookups (`&str`, `&str`) on the
/// hot asset-valuation path.
#[derive(Debug, Clone)]
pub struct CreditSpreadTable {
    curves: HashMap<String, HashMap<String, SpreadCurve>>,
    /// Fallback flat spread when no matching curve is found.
    pub default_spread: f64,
}

/// NAIC rating classification (1 = highest quality, 6 = in/near default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NaicRating {
    Naic1,
    Naic2,
    Naic3,
    Naic4,
    Naic5,
    Naic6,
}

impl NaicRating {
    /// Parse from string: accepts "1"-"6", "NAIC1"-"NAIC6", or letter grades.
    /// Zero heap allocations (ASCII case-insensitive match).
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s == "1"
            || s.eq_ignore_ascii_case("NAIC1")
            || s.eq_ignore_ascii_case("AAA")
            || s.eq_ignore_ascii_case("AA")
        {
            Some(Self::Naic1)
        } else if s == "2" || s.eq_ignore_ascii_case("NAIC2") || s.eq_ignore_ascii_case("A") {
            Some(Self::Naic2)
        } else if s == "3" || s.eq_ignore_ascii_case("NAIC3") || s.eq_ignore_ascii_case("BBB") {
            Some(Self::Naic3)
        } else if s == "4" || s.eq_ignore_ascii_case("NAIC4") || s.eq_ignore_ascii_case("BB") {
            Some(Self::Naic4)
        } else if s == "5" || s.eq_ignore_ascii_case("NAIC5") || s.eq_ignore_ascii_case("B") {
            Some(Self::Naic5)
        } else if s == "6"
            || s.eq_ignore_ascii_case("NAIC6")
            || s.eq_ignore_ascii_case("CCC")
            || s.eq_ignore_ascii_case("CC")
            || s.eq_ignore_ascii_case("C")
            || s.eq_ignore_ascii_case("D")
        {
            Some(Self::Naic6)
        } else {
            None
        }
    }

    /// Canonical string key for table lookup.
    pub fn as_key(&self) -> &'static str {
        match self {
            Self::Naic1 => "1",
            Self::Naic2 => "2",
            Self::Naic3 => "3",
            Self::Naic4 => "4",
            Self::Naic5 => "5",
            Self::Naic6 => "6",
        }
    }
}

impl CreditSpreadTable {
    /// Create an empty table with the given default fallback spread.
    pub fn new(default_spread: f64) -> Self {
        Self {
            curves: HashMap::new(),
            default_spread,
        }
    }

    /// Create a flat table where every lookup returns the same spread.
    pub fn flat(spread: f64) -> Self {
        Self::new(spread)
    }

    /// Load from a CSV file.
    ///
    /// Expected columns: `Rating,Asset_Class,Tenor_Months,Spread`
    /// Rating is normalized via `NaicRating::from_str` when possible,
    /// otherwise stored as-is (allows custom rating schemes).
    pub fn from_csv(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("Cannot open credit spread CSV {:?}: {}", path, e))?;
        Self::from_csv_bytes(&bytes)
    }

    /// Parse credit spreads directly from raw CSV bytes so replay capture can
    /// pin the exact bytes consumed (`#849`).
    pub fn from_csv_bytes(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = csv::Reader::from_reader(bytes);

        let mut raw: HashMap<(String, String), Vec<(u32, f64)>> = HashMap::new();

        for (i, result) in reader.records().enumerate() {
            let record = result.map_err(|e| format!("CSV parse error at row {}: {}", i + 2, e))?;

            if record.len() < 4 {
                return Err(format!(
                    "Row {} has {} columns, expected 4 (Rating,Asset_Class,Tenor_Months,Spread)",
                    i + 2,
                    record.len()
                ));
            }

            let rating_raw = record[0].trim();
            let rating_key = NaicRating::parse(rating_raw)
                .map(|r| r.as_key().to_string())
                .unwrap_or_else(|| rating_raw.to_uppercase());

            let asset_class = record[1].trim().to_string();

            let tenor: u32 = record[2]
                .trim()
                .parse()
                .map_err(|e| format!("Row {} bad Tenor_Months: {}", i + 2, e))?;

            let spread: f64 = record[3]
                .trim()
                .parse()
                .map_err(|e| format!("Row {} bad Spread: {}", i + 2, e))?;

            raw.entry((rating_key, asset_class))
                .or_default()
                .push((tenor, spread));
        }

        let mut curves: HashMap<String, HashMap<String, SpreadCurve>> = HashMap::new();
        for ((rating_key, asset_class), tenors) in raw {
            curves
                .entry(rating_key)
                .or_default()
                .insert(asset_class, SpreadCurve::new(tenors));
        }

        Ok(Self {
            curves,
            default_spread: 0.01,
        })
    }

    fn get_curve(&self, rating: &str, asset_class: &str) -> Option<&SpreadCurve> {
        if let Some(naic) = NaicRating::parse(rating) {
            return self
                .curves
                .get(naic.as_key())
                .and_then(|by_class| by_class.get(asset_class));
        }
        let upper = rating.to_uppercase();
        self.curves
            .get(&upper)
            .and_then(|by_class| by_class.get(asset_class))
    }

    /// Look up the spread for a given rating, asset class, and tenor, returning
    /// `None` if no matching curve exists (distinguishing genuine matches from
    /// `default_spread` in a single zero-allocation lookup).
    pub fn try_spread(&self, rating: &str, asset_class: &str, tenor_months: u32) -> Option<f64> {
        self.get_curve(rating, asset_class)
            .map(|curve| curve.spread_at(tenor_months))
    }

    /// Look up the spread for a given rating, asset class, and tenor.
    ///
    /// Falls back to `default_spread` if no matching curve exists.
    pub fn spread(&self, rating: &str, asset_class: &str, tenor_months: u32) -> f64 {
        self.try_spread(rating, asset_class, tenor_months)
            .unwrap_or(self.default_spread)
    }

    /// Look up spread using a `NaicRating` enum directly.
    pub fn spread_by_naic(&self, rating: NaicRating, asset_class: &str, tenor_months: u32) -> f64 {
        self.spread(rating.as_key(), asset_class, tenor_months)
    }

    /// Whether a per-tenor curve exists for the given (rating, asset_class) pair.
    pub fn has_rating_curve(&self, rating: &str, asset_class: &str) -> bool {
        self.get_curve(rating, asset_class).is_some()
    }

    /// Weighted-average spread for a portfolio of holdings.
    ///
    /// Each holding is `(rating, asset_class, tenor_months, market_value)`.
    /// Returns the MV-weighted average spread across all holdings.
    pub fn portfolio_spread(&self, holdings: &[(&str, &str, u32, f64)]) -> f64 {
        let total_mv: f64 = holdings.iter().map(|h| h.3).sum();
        if total_mv <= 0.0 {
            return self.default_spread;
        }
        holdings
            .iter()
            .map(|&(rating, asset_class, tenor, mv)| self.spread(rating, asset_class, tenor) * mv)
            .sum::<f64>()
            / total_mv
    }

    /// Number of distinct (rating, asset_class) curves loaded.
    pub fn curve_count(&self) -> usize {
        self.curves.values().map(HashMap::len).sum()
    }

    /// All (rating, asset_class) keys in the table.
    pub fn keys(&self) -> Vec<(String, String)> {
        let mut keys: Vec<_> = self
            .curves
            .iter()
            .flat_map(|(r, by_class)| by_class.keys().map(move |ac| (r.clone(), ac.clone())))
            .collect();
        keys.sort();
        keys
    }
}

/// How current spreads grade toward ultimate (long-term) spreads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GradingMethod {
    /// Linear interpolation: `current + (ultimate - current) * min(month / grading_months, 1)`
    Linear {
        /// Months over which grading completes.
        grading_months: u32,
    },
    /// Exponential mean reversion: `ultimate + (current - ultimate) * exp(-kappa * month / 12)`
    /// At kappa=0.5, half-life ≈ 17 months; at kappa=0.25, half-life ≈ 33 months.
    MeanReversion {
        /// Mean reversion speed (annualized).
        kappa: f64,
    },
}

/// Credit spreads that grade from current market levels to long-term
/// historical averages over a configurable horizon.
///
/// At month 0, returns the current spread. As months increase, the
/// spread transitions toward the ultimate level per the grading method.
#[derive(Debug, Clone)]
pub struct GradedCreditSpreads {
    /// Spreads as of the valuation date.
    pub current: CreditSpreadTable,
    /// Long-term historical average spreads.
    pub ultimate: CreditSpreadTable,
    /// How the transition occurs.
    pub grading: GradingMethod,
}

impl GradedCreditSpreads {
    /// Create a graded spread model.
    pub fn new(
        current: CreditSpreadTable,
        ultimate: CreditSpreadTable,
        grading: GradingMethod,
    ) -> Self {
        Self {
            current,
            ultimate,
            grading,
        }
    }

    /// Create from two CSV files (current and ultimate) with the given grading method.
    pub fn from_csv(
        current_path: &Path,
        ultimate_path: &Path,
        grading: GradingMethod,
    ) -> Result<Self, String> {
        let current = CreditSpreadTable::from_csv(current_path)?;
        let ultimate = CreditSpreadTable::from_csv(ultimate_path)?;
        Ok(Self::new(current, ultimate, grading))
    }

    /// Whether a per-tenor curve exists for the given (rating, asset_class)
    /// pair (checked against the current table; current and ultimate carry
    /// the same curve set in practice). Distinguishes a genuine match from
    /// the silent `default_spread` fallback — the reinvest-asset-classes
    /// valuation path uses this to decide between table-graded and
    /// purchase-spread valuation.
    pub fn has_rating_curve(&self, rating: &str, asset_class: &str) -> bool {
        self.current.has_rating_curve(rating, asset_class)
    }

    /// Graded spread when a genuine current curve exists for `(rating, asset_class)`,
    /// or `None` when absent (avoiding a redundant `has_rating_curve` + `spread` pair).
    pub fn try_spread(
        &self,
        rating: &str,
        asset_class: &str,
        tenor_months: u32,
        projection_month: u32,
    ) -> Option<f64> {
        let current = self.current.try_spread(rating, asset_class, tenor_months)?;
        let ultimate = self.ultimate.spread(rating, asset_class, tenor_months);
        let weight = self.grading_weight(projection_month);
        Some(current + (ultimate - current) * weight)
    }

    /// Graded spread at a given projection month for a specific holding.
    pub fn spread(
        &self,
        rating: &str,
        asset_class: &str,
        tenor_months: u32,
        projection_month: u32,
    ) -> f64 {
        let current = self.current.spread(rating, asset_class, tenor_months);
        let ultimate = self.ultimate.spread(rating, asset_class, tenor_months);

        let weight = self.grading_weight(projection_month);
        current + (ultimate - current) * weight
    }

    /// Grading weight: 0.0 at month 0 (fully current), 1.0 at convergence (fully ultimate).
    fn grading_weight(&self, projection_month: u32) -> f64 {
        match &self.grading {
            GradingMethod::Linear { grading_months } => {
                if *grading_months == 0 {
                    1.0
                } else {
                    (projection_month as f64 / *grading_months as f64).min(1.0)
                }
            }
            GradingMethod::MeanReversion { kappa } => {
                // weight = 1 - exp(-kappa * t), where t is in years
                1.0 - actuarial_math::common::det_math::exp(-kappa * projection_month as f64 / 12.0)
            }
        }
    }

    /// Graded portfolio-weighted spread at a given projection month.
    pub fn portfolio_spread(
        &self,
        holdings: &[(&str, &str, u32, f64)],
        projection_month: u32,
    ) -> f64 {
        let total_mv: f64 = holdings.iter().map(|h| h.3).sum();
        if total_mv <= 0.0 {
            return self.current.default_spread;
        }
        holdings
            .iter()
            .map(|&(rating, asset_class, tenor, mv)| {
                self.spread(rating, asset_class, tenor, projection_month) * mv
            })
            .sum::<f64>()
            / total_mv
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_csv(content: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f
    }

    #[test]
    fn test_load_csv() {
        let csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,12,0.0040\n\
             1,Corporate,60,0.0055\n\
             1,Corporate,120,0.0065\n\
             2,Corporate,12,0.0070\n\
             2,Corporate,60,0.0090\n",
        );

        let table = CreditSpreadTable::from_csv(csv.path()).unwrap();
        assert_eq!(table.curve_count(), 2);

        // Exact tenor
        assert!((table.spread("1", "Corporate", 12) - 0.0040).abs() < 1e-10);
        assert!((table.spread("2", "Corporate", 60) - 0.0090).abs() < 1e-10);
    }

    #[test]
    fn test_interpolation() {
        let csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,12,0.0040\n\
             1,Corporate,120,0.0100\n",
        );

        let table = CreditSpreadTable::from_csv(csv.path()).unwrap();

        // Midpoint: 66 months → linear interp between 12 and 120
        let s66 = table.spread("1", "Corporate", 66);
        let expected = 0.0040 + (66.0 - 12.0) / (120.0 - 12.0) * (0.0100 - 0.0040);
        assert!(
            (s66 - expected).abs() < 1e-10,
            "Got {s66}, expected {expected}"
        );
    }

    #[test]
    fn test_flat_extrapolation() {
        let csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,12,0.0040\n\
             1,Corporate,120,0.0100\n",
        );

        let table = CreditSpreadTable::from_csv(csv.path()).unwrap();

        // Below shortest tenor
        assert!((table.spread("1", "Corporate", 3) - 0.0040).abs() < 1e-10);
        // Above longest tenor
        assert!((table.spread("1", "Corporate", 360) - 0.0100).abs() < 1e-10);
    }

    #[test]
    fn test_letter_rating_mapping() {
        let csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             AAA,Corporate,60,0.0030\n\
             BBB,Corporate,60,0.0120\n",
        );

        let table = CreditSpreadTable::from_csv(csv.path()).unwrap();

        // AAA maps to NAIC 1
        assert!((table.spread("1", "Corporate", 60) - 0.0030).abs() < 1e-10);
        assert!((table.spread("AAA", "Corporate", 60) - 0.0030).abs() < 1e-10);
        // BBB maps to NAIC 3
        assert!((table.spread("3", "Corporate", 60) - 0.0120).abs() < 1e-10);
        assert!((table.spread("BBB", "Corporate", 60) - 0.0120).abs() < 1e-10);
    }

    #[test]
    fn test_default_fallback() {
        let table = CreditSpreadTable::new(0.015);
        // No curves loaded — should return default
        assert!((table.spread("1", "Corporate", 60) - 0.015).abs() < 1e-10);
    }

    #[test]
    fn test_has_rating_curve() {
        let csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             AAA,Corporate,60,0.0030\n\
             3,MBS,60,0.0120\n",
        );
        let table = CreditSpreadTable::from_csv(csv.path()).unwrap();
        // Present: letter and numeric forms both normalize to the stored key.
        assert!(table.has_rating_curve("AAA", "Corporate"));
        assert!(table.has_rating_curve("1", "Corporate"));
        assert!(table.has_rating_curve("BBB", "MBS"));
        // Absent: wrong asset class, missing rating, or unparseable rating.
        assert!(!table.has_rating_curve("1", "MBS"));
        assert!(!table.has_rating_curve("6", "Corporate"));
        assert!(!table.has_rating_curve("ZZZ", "Corporate"));
    }

    #[test]
    fn test_flat_table() {
        let table = CreditSpreadTable::flat(0.008);
        assert!((table.spread("1", "Corporate", 60) - 0.008).abs() < 1e-10);
        assert!((table.spread("6", "MBS", 360) - 0.008).abs() < 1e-10);
    }

    #[test]
    fn test_portfolio_spread() {
        let csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,60,0.0050\n\
             3,Corporate,60,0.0100\n",
        );

        let table = CreditSpreadTable::from_csv(csv.path()).unwrap();

        // 60% NAIC 1 at 50bps, 40% NAIC 3 at 100bps → weighted = 70bps
        let holdings = vec![
            ("1", "Corporate", 60, 600_000.0),
            ("3", "Corporate", 60, 400_000.0),
        ];
        let avg = table.portfolio_spread(&holdings);
        assert!((avg - 0.0070).abs() < 1e-10, "Expected 70bps, got {avg}");
    }

    #[test]
    fn test_naic_rating_enum() {
        assert_eq!(NaicRating::parse("AAA"), Some(NaicRating::Naic1));
        assert_eq!(NaicRating::parse("AA"), Some(NaicRating::Naic1));
        assert_eq!(NaicRating::parse("A"), Some(NaicRating::Naic2));
        assert_eq!(NaicRating::parse("BBB"), Some(NaicRating::Naic3));
        assert_eq!(NaicRating::parse("BB"), Some(NaicRating::Naic4));
        assert_eq!(NaicRating::parse("B"), Some(NaicRating::Naic5));
        assert_eq!(NaicRating::parse("CCC"), Some(NaicRating::Naic6));
        assert_eq!(NaicRating::parse("1"), Some(NaicRating::Naic1));
        assert_eq!(NaicRating::parse("6"), Some(NaicRating::Naic6));
        assert_eq!(NaicRating::parse("XYZ"), None);
    }

    #[test]
    fn test_multiple_asset_classes() {
        let csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,60,0.0050\n\
             1,MBS,60,0.0080\n\
             1,Muni,60,0.0020\n",
        );

        let table = CreditSpreadTable::from_csv(csv.path()).unwrap();
        assert_eq!(table.curve_count(), 3);

        assert!((table.spread("1", "Corporate", 60) - 0.0050).abs() < 1e-10);
        assert!((table.spread("1", "MBS", 60) - 0.0080).abs() < 1e-10);
        assert!((table.spread("1", "Muni", 60) - 0.0020).abs() < 1e-10);
    }

    // ── Graded spread tests ──────────────────────────────────────

    fn make_graded_linear() -> GradedCreditSpreads {
        let current_csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,60,0.0030\n",
        );
        let ultimate_csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,60,0.0080\n",
        );

        GradedCreditSpreads::from_csv(
            current_csv.path(),
            ultimate_csv.path(),
            GradingMethod::Linear { grading_months: 60 },
        )
        .unwrap()
    }

    #[test]
    fn test_graded_linear_month_zero() {
        let graded = make_graded_linear();
        // Month 0: fully current (30bps)
        let s = graded.spread("1", "Corporate", 60, 0);
        assert!((s - 0.0030).abs() < 1e-10, "Month 0 should be current: {s}");
    }

    #[test]
    fn test_graded_linear_midpoint() {
        let graded = make_graded_linear();
        // Month 30 = halfway through 60-month grading → 55bps
        let s = graded.spread("1", "Corporate", 60, 30);
        let expected = 0.0030 + (0.0080 - 0.0030) * 0.5;
        assert!(
            (s - expected).abs() < 1e-10,
            "Month 30: got {s}, expected {expected}"
        );
    }

    #[test]
    fn test_graded_linear_at_horizon() {
        let graded = make_graded_linear();
        // Month 60: fully ultimate (80bps)
        let s = graded.spread("1", "Corporate", 60, 60);
        assert!(
            (s - 0.0080).abs() < 1e-10,
            "At horizon should be ultimate: {s}"
        );
    }

    #[test]
    fn test_graded_linear_beyond_horizon() {
        let graded = make_graded_linear();
        // Month 120: stays at ultimate
        let s = graded.spread("1", "Corporate", 60, 120);
        assert!(
            (s - 0.0080).abs() < 1e-10,
            "Beyond horizon should stay ultimate: {s}"
        );
    }

    #[test]
    fn test_graded_mean_reversion() {
        let current_csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,60,0.0030\n",
        );
        let ultimate_csv = write_csv(
            "Rating,Asset_Class,Tenor_Months,Spread\n\
             1,Corporate,60,0.0080\n",
        );

        let graded = GradedCreditSpreads::from_csv(
            current_csv.path(),
            ultimate_csv.path(),
            GradingMethod::MeanReversion { kappa: 0.5 },
        )
        .unwrap();

        // Month 0: fully current
        let s0 = graded.spread("1", "Corporate", 60, 0);
        assert!((s0 - 0.0030).abs() < 1e-10);

        // Month 12 (1 year): weight = 1 - exp(-0.5) ≈ 0.3935
        let s12 = graded.spread("1", "Corporate", 60, 12);
        let w12 = 1.0 - (-0.5_f64).exp();
        let expected12 = 0.0030 + (0.0080 - 0.0030) * w12;
        assert!(
            (s12 - expected12).abs() < 1e-10,
            "Month 12: got {s12}, expected {expected12}"
        );

        // Month 60 (5 years): weight = 1 - exp(-2.5) ≈ 0.9179 — nearly ultimate
        let s60 = graded.spread("1", "Corporate", 60, 60);
        assert!(
            s60 > 0.0070,
            "5 years in should be close to ultimate: {s60}"
        );

        // Monotonically increasing toward ultimate
        assert!(s12 > s0);
        assert!(s60 > s12);
    }

    #[test]
    fn test_graded_portfolio_spread() {
        let graded = make_graded_linear();

        let holdings = vec![("1", "Corporate", 60, 1_000_000.0)];

        // Month 0: current
        let s0 = graded.portfolio_spread(&holdings, 0);
        assert!((s0 - 0.0030).abs() < 1e-10);

        // Month 60: ultimate
        let s60 = graded.portfolio_spread(&holdings, 60);
        assert!((s60 - 0.0080).abs() < 1e-10);
    }
}
