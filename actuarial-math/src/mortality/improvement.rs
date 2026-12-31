//! Generational mortality improvement (`spec/generational-mortality-improvement`).
//!
//! An improvement scale states annual improvement rates `s(x, y)` by attained
//! age `x` and calendar year `y` — one rate per age (Scale G2, AA, BB) or a
//! grid by age and year (MP-2014) — with a base year `B`. The factor a rate
//! at age `x` carries in year `y ≥ B` is the cumulative product
//! `F(x, y) = Π_{j = B}^{y − 1} (1 − s(x, j))`, so `F(x, B) = 1`. The factors
//! are precomputed here once per scale, so a lookup is one index and one
//! multiply whatever the scale's shape (D-1).
//!
//! Applied at lookup by the calendar year the policy attains each age
//! (`get_effective_mortality_rate`), never baked into the precomputed grid:
//! the grid is shared by every policy in an affinity cell and the issue year
//! is the policy's.

use crate::{ActuarialError, ActuarialResult};

/// Years past the base year the factors are precomputed for; any projection
/// from any base year the tables carry fits inside it.
pub const HORIZON: u32 = 150;

/// A mortality improvement scale with its cumulative factors from the base
/// year (D-1).
#[derive(Debug, Clone, PartialEq)]
pub struct ImprovementScale {
    pub name: String,
    pub base_year: u32,
    min_age: u32,
    max_age: u32,
    /// `F(x, B + k)` for `k in 0..=HORIZON`, row-major by age.
    cumulative: Vec<f64>,
}

impl ImprovementScale {
    const STRIDE: usize = HORIZON as usize + 1;

    /// One rate per age: `F(x, B + k) = (1 − s_x)^k`. Ages outside the
    /// published range hold the nearest published age's rate.
    ///
    /// Rejects empty inputs, duplicate ages, non-finite or `> 1.0` rates, and
    /// interior age gaps rather than silently substituting `0.0`.
    pub fn one_dimensional(
        name: impl Into<String>,
        base_year: u32,
        rates: &[(u32, f64)],
    ) -> ActuarialResult<Self> {
        let name = name.into();
        if rates.is_empty() {
            return Err(ActuarialError::Validation(format!(
                "improvement scale '{name}': rate table must not be empty"
            )));
        }

        let (min_age, max_age) = extent(rates.iter().map(|(a, _)| *a));
        let n_ages = (max_age - min_age + 1) as usize;
        let mut grid: Vec<Option<f64>> = vec![None; n_ages];
        for &(age, s) in rates {
            if !s.is_finite() || s > 1.0 {
                return Err(ActuarialError::Validation(format!(
                    "improvement scale '{name}': invalid rate {s} at age {age} \
                     (must be finite and <= 1.0)"
                )));
            }
            let idx = (age - min_age) as usize;
            if grid[idx].is_some() {
                return Err(ActuarialError::Validation(format!(
                    "improvement scale '{name}': duplicate rate for age {age}"
                )));
            }
            grid[idx] = Some(s);
        }

        let mut cumulative = Vec::with_capacity(n_ages * Self::STRIDE);
        for (idx, cell) in grid.into_iter().enumerate() {
            let age = min_age + idx as u32;
            let s = cell.ok_or_else(|| {
                ActuarialError::Validation(format!(
                    "improvement scale '{name}': missing rate for interior age {age} \
                     (published range {min_age}..={max_age})"
                ))
            })?;
            let mut f = 1.0_f64;
            for k in 0..Self::STRIDE as u32 {
                if !f.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "improvement scale '{name}': non-finite cumulative factor at age {age}, \
                         year {}",
                        base_year.saturating_add(k)
                    )));
                }
                cumulative.push(f);
                f *= 1.0 - s;
            }
        }
        Ok(Self {
            name,
            base_year,
            min_age,
            max_age,
            cumulative,
        })
    }

    /// A grid by age and calendar year, `(age, year, rate)`, held at the last
    /// published year beyond it and at the nearest published age.
    ///
    /// Indexes the grid once in O(N) and rejects empty inputs, duplicate
    /// `(age, year)` cells, non-finite or `> 1.0` rates, and interior age or
    /// year gaps rather than silently substituting `0.0`.
    pub fn two_dimensional(
        name: impl Into<String>,
        base_year: u32,
        rates: &[(u32, u32, f64)],
    ) -> ActuarialResult<Self> {
        let name = name.into();
        if rates.is_empty() {
            return Err(ActuarialError::Validation(format!(
                "improvement scale '{name}': rate table must not be empty"
            )));
        }

        let (min_age, max_age) = extent(rates.iter().map(|(a, _, _)| *a));
        let (min_year, max_year) = extent(rates.iter().map(|(_, y, _)| *y));
        let n_ages = (max_age - min_age + 1) as usize;
        let n_years = (max_year - min_year + 1) as usize;
        let grid_len = n_ages.checked_mul(n_years).ok_or_else(|| {
            ActuarialError::Validation(format!(
                "improvement scale '{name}': grid dimensions {n_ages} x {n_years} overflow"
            ))
        })?;

        let mut grid: Vec<Option<f64>> = vec![None; grid_len];
        for &(age, year, s) in rates {
            if !s.is_finite() || s > 1.0 {
                return Err(ActuarialError::Validation(format!(
                    "improvement scale '{name}': invalid rate {s} at age {age}, year {year} \
                     (must be finite and <= 1.0)"
                )));
            }
            let idx = (age - min_age) as usize * n_years + (year - min_year) as usize;
            if grid[idx].is_some() {
                return Err(ActuarialError::Validation(format!(
                    "improvement scale '{name}': duplicate rate for age {age}, year {year}"
                )));
            }
            grid[idx] = Some(s);
        }

        let mut dense = Vec::with_capacity(grid_len);
        for a_idx in 0..n_ages {
            for y_idx in 0..n_years {
                let s = grid[a_idx * n_years + y_idx].ok_or_else(|| {
                    ActuarialError::Validation(format!(
                        "improvement scale '{name}': missing rate for age {}, year {} \
                         (ages {min_age}..={max_age}, years {min_year}..={max_year})",
                        min_age + a_idx as u32,
                        min_year + y_idx as u32
                    ))
                })?;
                dense.push(s);
            }
        }

        let mut cumulative = Vec::with_capacity(n_ages * Self::STRIDE);
        for a_idx in 0..n_ages {
            let row = &dense[a_idx * n_years..(a_idx + 1) * n_years];
            let mut f = 1.0_f64;
            for k in 0..Self::STRIDE as u32 {
                if !f.is_finite() {
                    return Err(ActuarialError::Validation(format!(
                        "improvement scale '{name}': non-finite cumulative factor at age {}, \
                         year {}",
                        min_age + a_idx as u32,
                        base_year.saturating_add(k)
                    )));
                }
                cumulative.push(f);
                let y = base_year.saturating_add(k).clamp(min_year, max_year);
                let s = row[(y - min_year) as usize];
                f *= 1.0 - s;
            }
        }
        Ok(Self {
            name,
            base_year,
            min_age,
            max_age,
            cumulative,
        })
    }

    /// `F(x, y)`: the cumulative factor at attained age `x` for calendar
    /// year `y`. One for a year at or before the base year (scope: out — the
    /// caller warns once); the horizon's last factor beyond it.
    pub fn factor(&self, attained_age: u32, calendar_year: u32) -> f64 {
        let k = calendar_year.saturating_sub(self.base_year).min(HORIZON) as usize;
        let x = attained_age.clamp(self.min_age, self.max_age) - self.min_age;
        self.cumulative[x as usize * Self::STRIDE + k]
    }

    pub fn age_range(&self) -> (u32, u32) {
        (self.min_age, self.max_age)
    }
}

fn extent(values: impl Iterator<Item = u32>) -> (u32, u32) {
    let mut min = u32::MAX;
    let mut max = 0;
    for v in values {
        min = min.min(v);
        max = max.max(v);
    }
    if min == u32::MAX { (0, 0) } else { (min, max) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g2_like() -> ImprovementScale {
        // Contiguous Scale G2-like fixture over ages 60..=90 (0.015 through 89, 0.010 at 90).
        let rates: Vec<(u32, f64)> = (60..=90)
            .map(|age| (age, if age < 90 { 0.015 } else { 0.010 }))
            .collect();
        ImprovementScale::one_dimensional("g2", 2012, &rates).unwrap()
    }

    /// Acceptance 1, one-dimensional: `F(65, 2026) = (1 − 0.015)^14`.
    #[test]
    fn one_dimensional_factor_is_the_power() {
        let s = g2_like();
        assert_eq!(s.factor(65, 2012), 1.0);
        assert!((s.factor(65, 2026) - (0.985_f64).powi(14)).abs() < 1e-15);
        // The static table's ratio at age 65 (PR #185): 0.0072893263 / 0.009007.
        assert!((0.009007 * s.factor(65, 2026) - 0.0072893263).abs() < 1e-9);
    }

    #[test]
    fn ages_and_years_outside_the_scale_hold() {
        let s = g2_like();
        assert_eq!(
            s.factor(30, 2013),
            s.factor(60, 2013),
            "below the first age: held"
        );
        assert_eq!(
            s.factor(120, 2013),
            s.factor(90, 2013),
            "above the last age: held"
        );
        assert_eq!(s.factor(65, 2000), 1.0, "before the base year: one");
        assert_eq!(
            s.factor(65, 2012 + HORIZON + 40),
            s.factor(65, 2012 + HORIZON),
            "beyond the horizon: the horizon's factor"
        );
    }

    /// Acceptance 1, two-dimensional: a three-year contiguous grid whose product is
    /// checked by hand, held beyond the last published year.
    #[test]
    fn two_dimensional_factor_is_the_product_and_holds_the_last_year() {
        let mut rates = Vec::new();
        for age in 70..=80 {
            if age == 70 {
                rates.push((age, 2014, 0.02));
                rates.push((age, 2015, 0.015));
                rates.push((age, 2016, 0.01));
            } else {
                rates.push((age, 2014, 0.01));
                rates.push((age, 2015, 0.01));
                rates.push((age, 2016, 0.01));
            }
        }
        let s = ImprovementScale::two_dimensional("mp", 2014, &rates).unwrap();
        assert_eq!(s.factor(70, 2014), 1.0);
        assert!((s.factor(70, 2015) - 0.98).abs() < 1e-15);
        assert!((s.factor(70, 2016) - 0.98 * 0.985).abs() < 1e-15);
        assert!((s.factor(70, 2017) - 0.98 * 0.985 * 0.99).abs() < 1e-15);
        // 2017 and after hold 2016's rate.
        assert!((s.factor(70, 2019) - 0.98 * 0.985 * 0.99 * 0.99 * 0.99).abs() < 1e-15);
        assert!((s.factor(80, 2017) - 0.99_f64.powi(3)).abs() < 1e-15);
        assert_eq!(s.age_range(), (70, 80));
    }

    #[test]
    fn one_dimensional_rejects_interior_age_gaps_and_invalid_rates() {
        let err = ImprovementScale::one_dimensional("g2_gap", 2012, &[(60, 0.015), (62, 0.015)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing rate for interior age 61"), "{err}");

        assert!(ImprovementScale::one_dimensional("empty", 2012, &[]).is_err());
        assert!(ImprovementScale::one_dimensional("dup", 2012, &[(60, 0.01), (60, 0.02)]).is_err());
        assert!(ImprovementScale::one_dimensional("nan", 2012, &[(60, f64::NAN)]).is_err());
        assert!(ImprovementScale::one_dimensional("gt1", 2012, &[(60, 1.01)]).is_err());
    }

    #[test]
    fn two_dimensional_rejects_interior_age_or_year_gaps_and_invalid_rates() {
        // Interior year gap at (70, 2015)
        let err = ImprovementScale::two_dimensional(
            "mp_year_gap",
            2014,
            &[(70, 2014, 0.02), (70, 2016, 0.01)],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("missing rate for age 70, year 2015"), "{err}");

        // Interior age gap at age 71
        let err = ImprovementScale::two_dimensional(
            "mp_age_gap",
            2014,
            &[(70, 2014, 0.02), (72, 2014, 0.01)],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("missing rate for age 71, year 2014"), "{err}");

        // Duplicate cell and non-finite rate
        assert!(
            ImprovementScale::two_dimensional("dup", 2014, &[(70, 2014, 0.01), (70, 2014, 0.02)],)
                .is_err()
        );
        assert!(
            ImprovementScale::two_dimensional("nan", 2014, &[(70, 2014, f64::INFINITY)]).is_err()
        );
    }
}
