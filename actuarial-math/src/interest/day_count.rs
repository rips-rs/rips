//! Day count conventions for interest calculations
//!
//! Provides various day count conventions used in financial calculations
//! to determine the fraction of a year between two dates.

use crate::interest::error::{InterestError, InterestResult};
use chrono::{Datelike, NaiveDate};

/// Day count conventions for calculating year fractions
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayCountConvention {
    /// 30/360 - Each month has 30 days, year has 360 days
    Thirty360,
    /// Actual/360 - Actual days divided by 360
    Actual360,
    /// Actual/365 - Actual days divided by 365 (ignoring leap years)
    Actual365,
    /// Actual/Actual - Actual days divided by actual days in year
    ActualActual,
    /// Actual/365.25 - Actual days divided by 365.25 (average year length)
    Actual36525,
}

impl DayCountConvention {
    /// Calculate the year fraction between two dates
    ///
    /// # Arguments
    /// * `start` - Start date
    /// * `end` - End date
    ///
    /// # Returns
    /// The fraction of a year between the two dates
    ///
    /// # Examples
    /// ```
    /// use chrono::NaiveDate;
    /// use actuarial_math::interest::day_count::DayCountConvention;
    ///
    /// let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
    /// let end = NaiveDate::from_ymd_opt(2024, 7, 1).unwrap();
    ///
    /// let frac = DayCountConvention::Actual365.year_fraction(start, end).unwrap();
    /// assert!((frac - 0.4986301369863014).abs() < 1e-10);
    /// ```
    pub fn year_fraction(&self, start: NaiveDate, end: NaiveDate) -> InterestResult<f64> {
        if end < start {
            return Err(InterestError::InvalidDate {
                description: format!("End date {} is before start date {}", end, start),
            });
        }

        if start == end {
            return Ok(0.0);
        }

        match self {
            DayCountConvention::Thirty360 => year_fraction_30_360(start, end),
            DayCountConvention::Actual360 => year_fraction_actual_360(start, end),
            DayCountConvention::Actual365 => year_fraction_actual_365(start, end),
            DayCountConvention::ActualActual => year_fraction_actual_actual(start, end),
            DayCountConvention::Actual36525 => year_fraction_actual_36525(start, end),
        }
    }
}

/// Calculate year fraction between two dates using any convention
///
/// # Arguments
/// * `convention` - The day count convention to use
/// * `start` - Start date
/// * `end` - End date
///
/// # Examples
/// ```
/// use chrono::NaiveDate;
/// use actuarial_math::interest::day_count::{DayCountConvention, year_fraction};
///
/// let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
/// let end = NaiveDate::from_ymd_opt(2024, 12, 31).unwrap();
///
/// let frac = year_fraction(DayCountConvention::Actual365, start, end).unwrap();
/// assert!((frac - 1.0).abs() < 0.003); // 365/365 in non-leap year
/// ```
pub fn year_fraction(
    convention: DayCountConvention,
    start: NaiveDate,
    end: NaiveDate,
) -> InterestResult<f64> {
    convention.year_fraction(start, end)
}

/// 30/360 day count convention
///
/// Each month is assumed to have 30 days and the year 360 days.
/// Various adjustments are made for month-end dates.
fn year_fraction_30_360(start: NaiveDate, end: NaiveDate) -> InterestResult<f64> {
    let mut d1 = start.day() as i32;
    let mut d2 = end.day() as i32;
    let m1 = start.month() as i32;
    let m2 = end.month() as i32;
    let y1 = start.year();
    let y2 = end.year();

    // Adjust for end of February
    if m1 == 2 && is_last_day_of_month(start) {
        d1 = 30;
    }

    if m2 == 2 && is_last_day_of_month(end) {
        d2 = 30;
    }

    // Adjust day 31 to day 30
    if d1 == 31 {
        d1 = 30;
    }

    if d2 == 31 && d1 >= 30 {
        d2 = 30;
    }

    let days = (y2 - y1) * 360 + (m2 - m1) * 30 + (d2 - d1);
    Ok(days as f64 / 360.0)
}

/// Actual/360 day count convention
///
/// Actual number of days divided by 360.
fn year_fraction_actual_360(start: NaiveDate, end: NaiveDate) -> InterestResult<f64> {
    let days = (end - start).num_days();
    Ok(days as f64 / 360.0)
}

/// Actual/365 day count convention
///
/// Actual number of days divided by 365 (ignoring leap years).
fn year_fraction_actual_365(start: NaiveDate, end: NaiveDate) -> InterestResult<f64> {
    let days = (end - start).num_days();
    Ok(days as f64 / 365.0)
}

/// Actual/365.25 day count convention
///
/// Actual number of days divided by 365.25 (average year length).
fn year_fraction_actual_36525(start: NaiveDate, end: NaiveDate) -> InterestResult<f64> {
    let days = (end - start).num_days();
    Ok(days as f64 / 365.25)
}

/// Actual/Actual day count convention (ISDA)
///
/// Actual number of days divided by actual days in the year(s).
/// Handles periods spanning multiple years.
fn year_fraction_actual_actual(start: NaiveDate, end: NaiveDate) -> InterestResult<f64> {
    if start.year() == end.year() {
        // Simple case: both dates in same year
        let days = (end - start).num_days();
        let days_in_year = if is_leap_year(start.year()) {
            366.0
        } else {
            365.0
        };
        Ok(days as f64 / days_in_year)
    } else {
        // Complex case: dates span multiple years
        let mut total_fraction = 0.0;

        // First partial year
        let end_of_start_year = NaiveDate::from_ymd_opt(start.year(), 12, 31).unwrap();
        let days_in_start_year = (end_of_start_year - start).num_days() + 1;
        let total_days_start_year = if is_leap_year(start.year()) {
            366.0
        } else {
            365.0
        };
        total_fraction += days_in_start_year as f64 / total_days_start_year;

        // Complete years in between
        for _year in (start.year() + 1)..end.year() {
            total_fraction += 1.0;
        }

        // Last partial year
        if end.year() > start.year() {
            let start_of_end_year = NaiveDate::from_ymd_opt(end.year(), 1, 1).unwrap();
            let days_in_end_year = (end - start_of_end_year).num_days();
            let total_days_end_year = if is_leap_year(end.year()) {
                366.0
            } else {
                365.0
            };
            total_fraction += days_in_end_year as f64 / total_days_end_year;
        }

        Ok(total_fraction)
    }
}

/// Check if a year is a leap year
fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Check if a date is the last day of its month
fn is_last_day_of_month(date: NaiveDate) -> bool {
    let next_day = date + chrono::Duration::days(1);
    next_day.month() != date.month()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_thirty_360() {
        let conv = DayCountConvention::Thirty360;

        // Simple case: 6 months
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 7, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 0.5);

        // End of month adjustment
        let start = NaiveDate::from_ymd_opt(2024, 1, 31).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert!((frac - 30.0 / 360.0).abs() < 1e-10);

        // Full year
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 1.0);
    }

    #[test]
    fn test_actual_360() {
        let conv = DayCountConvention::Actual360;

        // 30 days
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 1, 31).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 30.0 / 360.0);

        // Leap year February
        let start = NaiveDate::from_ymd_opt(2024, 2, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 3, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 29.0 / 360.0);
    }

    #[test]
    fn test_actual_365() {
        let conv = DayCountConvention::Actual365;

        // Half year (approximately)
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 7, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 182.0 / 365.0);

        // Full non-leap year
        let start = NaiveDate::from_ymd_opt(2023, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 365.0 / 365.0);

        // Full leap year (still divided by 365)
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 366.0 / 365.0);
    }

    #[test]
    fn test_actual_actual() {
        let conv = DayCountConvention::ActualActual;

        // Within non-leap year
        let start = NaiveDate::from_ymd_opt(2023, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2023, 7, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 181.0 / 365.0);

        // Within leap year
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 7, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 182.0 / 366.0);

        // Spanning years
        let start = NaiveDate::from_ymd_opt(2023, 7, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 7, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        // 184 days in 2023 (Jul 1 - Dec 31) / 365 + 182 days in 2024 (Jan 1 - Jun 30) / 366
        let expected = 184.0 / 365.0 + 182.0 / 366.0;
        assert!((frac - expected).abs() < 1e-10);
    }

    #[test]
    fn test_actual_36525() {
        let conv = DayCountConvention::Actual36525;

        // One year
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert_eq!(frac, 366.0 / 365.25); // Leap year

        // Four years should be approximately 4.0
        let start = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let frac = conv.year_fraction(start, end).unwrap();
        assert!((frac - 4.0).abs() < 0.01);
    }

    #[test]
    fn test_same_date() {
        let date = NaiveDate::from_ymd_opt(2024, 6, 15).unwrap();

        for conv in [
            DayCountConvention::Thirty360,
            DayCountConvention::Actual360,
            DayCountConvention::Actual365,
            DayCountConvention::ActualActual,
            DayCountConvention::Actual36525,
        ] {
            let frac = conv.year_fraction(date, date).unwrap();
            assert_eq!(frac, 0.0);
        }
    }

    #[test]
    fn test_invalid_date_order() {
        let start = NaiveDate::from_ymd_opt(2024, 7, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();

        let result = DayCountConvention::Actual365.year_fraction(start, end);
        assert!(result.is_err());
    }

    #[test]
    fn test_leap_year_detection() {
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(2023));
        assert!(is_leap_year(2000));
        assert!(!is_leap_year(1900));
    }
}
