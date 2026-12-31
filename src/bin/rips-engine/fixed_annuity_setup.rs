//! A fixed annuity's opening state (`spec/fixed-annuity` D-6, D-7, D-8): the
//! dated withdrawals file, the in-force account value and declared terms, the
//! MGSV the model builds from them, and its check against the admin values.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

use actuarial_math::annuity::{DeferredAnnuitySpec, FixedAnnuityTemplate};
use actuarial_math::policy_month::deferred_annuity::{
    CreditState, DeferredAnnuityState, mgsv_after, surrender,
};
use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDate;
use insurance_core::alm::next_monthiversary_index;

use crate::contracts::FixedAnnuityInforce;

/// Each policy's withdrawals, `(date, amount)`, in file order.
pub(crate) type Withdrawals = HashMap<u64, Vec<(NaiveDate, f64)>>;

/// Load `withdrawals_file` (D-6): columns `policy_id, date, amount`, read by
/// name. A date is `YYYY-MM-DD`; an amount is a finite, non-negative dollar
/// amount for the policy.
#[cfg(test)]
pub(crate) fn load_withdrawals(path: &Path) -> Result<Withdrawals> {
    let bytes =
        std::fs::read(path).with_context(|| format!("cannot open withdrawals file {path:?}"))?;
    load_withdrawals_from_bytes(path, &bytes)
}

/// Parse withdrawals directly from raw CSV bytes so replay capture pins the
/// exact bytes consumed by the loader without a second open (`#849`).
pub(crate) fn load_withdrawals_from_bytes(path: &Path, bytes: &[u8]) -> Result<Withdrawals> {
    let mut lines = BufReader::new(std::io::Cursor::new(bytes)).lines();
    let header = lines
        .next()
        .ok_or_else(|| anyhow!("{path:?}: empty withdrawals file"))?
        .with_context(|| format!("{path:?}"))?;
    let columns: Vec<&str> = header.split(',').map(str::trim).collect();
    let at = |name: &str| {
        columns
            .iter()
            .position(|c| *c == name)
            .ok_or_else(|| anyhow!("{path:?}: missing column '{name}' (policy_id, date, amount)"))
    };
    let (id_at, date_at, amount_at) = (at("policy_id")?, at("date")?, at("amount")?);
    if columns.len() != 3 {
        bail!(
            "{path:?}: the columns are policy_id, date and amount, found {}",
            columns.join(", ")
        );
    }
    let mut out = Withdrawals::new();
    for (i, line) in lines.enumerate() {
        let n = i + 2;
        let line = line.with_context(|| format!("{path:?} line {n}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        if f.len() != 3 {
            bail!("{path:?} line {n}: {} fields, expected 3", f.len());
        }
        let id: u64 = f[id_at]
            .parse()
            .with_context(|| format!("{path:?} line {n}: bad policy_id"))?;
        let date = NaiveDate::parse_from_str(f[date_at], "%Y-%m-%d")
            .with_context(|| format!("{path:?} line {n}: bad date '{}'", f[date_at]))?;
        let amount: f64 = f[amount_at]
            .parse()
            .with_context(|| format!("{path:?} line {n}: bad amount"))?;
        if !amount.is_finite() || amount < 0.0 {
            bail!("{path:?} line {n}: withdrawal amount {amount} is not a non-negative number");
        }
        out.entry(id).or_default().push((date, amount));
    }
    Ok(out)
}

/// A fixed annuity's opening, and any admin value it disagrees with.
pub(crate) struct Opening {
    pub state: DeferredAnnuityState,
    /// One message per admin value beyond tolerance, naming the policy, the
    /// column and both values (R-4). The model's value stands.
    pub mismatches: Vec<String>,
}

/// One policy as the loader knows it.
pub(crate) struct Policy<'a> {
    pub policy_id: u64,
    /// The single premium.
    pub premium: f64,
    pub issue_date: NaiveDate,
    /// The policy month the projection opens on (`initial_aging`'s).
    pub policy_month: u32,
    /// The `FixedAccount` buckets' total (D-8); `None` is new business.
    pub account_value: Option<f64>,
    pub columns: Option<&'a FixedAnnuityInforce>,
    pub withdrawals: &'a [(NaiveDate, f64)],
}

/// The opening state of one fixed annuity (D-7).
///
/// - **New business** opens empty on the product's terms: the consideration
///   arrives in month 1 and opens the MGSV there.
/// - **In force** opens on the account value, with the counters on it as the
///   VA's do. The locked rate and the guarantee's end are the row's if
///   stated, else the product's; so is the nonforfeiture rate. The MGSV is
///   built by `mgsv_after` from the premium and each withdrawal in its own
///   policy month, the month's own arithmetic (D-6).
pub(crate) fn opening(
    template: &FixedAnnuityTemplate,
    spec: &DeferredAnnuitySpec,
    p: &Policy<'_>,
    projection_date: NaiveDate,
) -> Result<Opening> {
    let id = p.policy_id;
    let nonforfeiture = p
        .columns
        .and_then(|c| c.nonforfeiture_rate)
        .unwrap_or(template.nonforfeiture_rate);
    let (locked_rate, guarantee_end_month) = match p.columns.and_then(|c| c.locked) {
        Some((rate, end)) => {
            if end < p.issue_date {
                bail!(
                    "policy {id}: fa_guarantee_end {end} is before the issue date {}",
                    p.issue_date
                );
            }
            // The months whose start is before the guarantee's end.
            (rate, next_monthiversary_index(p.issue_date, end))
        }
        None => (template.declared_rate, template.guarantee_years * 12),
    };
    if !locked_rate.is_finite() || locked_rate < 0.0 {
        bail!("policy {id}: fa_locked_rate {locked_rate} is not a non-negative rate");
    }
    if !nonforfeiture.is_finite() || nonforfeiture < 0.0 {
        bail!("policy {id}: nonforfeiture_rate {nonforfeiture} is not a non-negative rate");
    }
    let credit = CreditState::declared(locked_rate, guarantee_end_month, nonforfeiture);
    let CreditState::Declared {
        nonforfeiture_rate_monthly,
        ..
    } = credit
    else {
        unreachable!("CreditState::declared builds the declared arm")
    };

    // Every withdrawal is dated from issue to the valuation date.
    for (date, _) in p.withdrawals {
        if *date < p.issue_date || *date > projection_date {
            bail!(
                "policy {id}: a withdrawal dated {date} is outside issue ({}) to the valuation \
                 date ({projection_date})",
                p.issue_date
            );
        }
    }

    let Some(av) = p.account_value else {
        if !p.withdrawals.is_empty() {
            bail!(
                "policy {id}: withdrawals are dated but the policy has no FixedAccount bucket, \
                 so it is new business"
            );
        }
        return Ok(Opening {
            state: DeferredAnnuityState {
                credit,
                ..Default::default()
            },
            mismatches: Vec::new(),
        });
    };

    // The months already run before the projection's first, and each
    // withdrawal in the month that holds its date. One dated inside the month
    // the projection opens on has already left the floor, so it is taken in
    // the last month run.
    let months = p.policy_month.saturating_sub(1);
    let dated: Vec<(u32, f64)> = p
        .withdrawals
        .iter()
        .map(|(date, amount)| {
            let day_after = date.succ_opt().unwrap_or(*date);
            let m = next_monthiversary_index(p.issue_date, day_after).clamp(1, months.max(1));
            (m, *amount)
        })
        .collect();
    let mgsv = mgsv_after(p.premium, nonforfeiture_rate_monthly, months, &dated);
    let free = template.free_withdrawal_pct * av;
    let state = DeferredAnnuityState {
        account_value: av,
        free_wd_base: av,
        free_wd_remaining: free,
        credit,
        mgsv,
        ..Default::default()
    };

    // The check (R-4, DQ-3): a cent per year since issue, at least a cent.
    let years = months / 12;
    let tolerance = 0.01 * f64::from(years.max(1));
    let mut mismatches = Vec::new();
    let mut check = |column: &str, admin: Option<f64>, model: f64, note: &str| {
        if let Some(admin) = admin
            && (admin - model).abs() > tolerance
        {
            mismatches.push(format!(
                "policy {id}: {column} {admin:.2} from the admin system, {model:.2} from the \
                 model, a difference of {:.2} beyond the tolerance of {tolerance:.2}{note}",
                admin - model
            ));
        }
    };
    let columns = p.columns.cloned().unwrap_or_default();
    check("admin_mgsv", columns.admin_mgsv, mgsv, "");
    let (_, csv) = surrender(spec, years + 1, av, free, Some(mgsv));
    check(
        "admin_csv",
        columns.admin_csv,
        csv,
        "; the free-withdrawal allowance opens on the account value, which the extract does \
         not carry, so the counters may differ as well as the floor",
    );
    Ok(Opening { state, mismatches })
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::policy_month::deferred_annuity::mgsv_after;

    fn myga() -> FixedAnnuityTemplate {
        FixedAnnuityTemplate {
            product_code: "MYGA_US_S".into(),
            declared_rate: 0.0445,
            gmir: 0.0025,
            guarantee_years: 5,
            nonforfeiture_rate: 0.028,
            surrender_charge: vec![0.09, 0.08, 0.07, 0.06, 0.05],
            free_withdrawal_pct: 0.10,
        }
    }

    fn date(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn policy<'a>(
        columns: Option<&'a FixedAnnuityInforce>,
        withdrawals: &'a [(NaiveDate, f64)],
    ) -> Policy<'a> {
        // Issued 2024-01-01, valued 2026-01-01. The policy month is the
        // loader's (`initial_aging`, T-311): the valuation date is the 24th
        // monthiversary, so the projection opens on month 24 and 23 months
        // have run.
        Policy {
            policy_id: 7,
            premium: 100_000.0,
            issue_date: date("2024-01-01"),
            policy_month: crate::alm_setup::initial_aging(
                date("2024-01-01"),
                date("2026-01-01"),
                60,
            )
            .0,
            account_value: Some(108_000.0),
            columns,
            withdrawals,
        }
    }

    fn open(p: &Policy<'_>) -> Result<Opening> {
        let t = myga();
        open_on(&t, p)
    }

    fn open_on(t: &FixedAnnuityTemplate, p: &Policy<'_>) -> Result<Opening> {
        opening(t, &t.spec_for(60), p, date("2026-01-01"))
    }

    fn i_nf() -> f64 {
        1.028_f64.powf(1.0 / 12.0) - 1.0
    }

    #[test]
    fn new_business_opens_empty_on_the_products_terms() {
        let p = Policy {
            account_value: None,
            policy_month: 1,
            ..policy(None, &[])
        };
        let o = open(&p).unwrap();
        assert_eq!(o.state.account_value, 0.0);
        assert_eq!(o.state.mgsv, 0.0);
        assert_eq!(o.state.credit, CreditState::declared(0.0445, 60, 0.028));
    }

    /// The MGSV in force is `mgsv_after` over the months run, each withdrawal
    /// in the month holding its date; the counters open on the account value.
    #[test]
    fn in_force_opens_on_the_account_value_and_builds_the_floor() {
        let w = [(date("2025-03-10"), 5_000.0)];
        let o = open(&policy(None, &w)).unwrap();
        assert_eq!(o.state.account_value, 108_000.0);
        assert_eq!(o.state.free_wd_base, 108_000.0);
        assert_eq!(o.state.free_wd_remaining, 10_800.0);
        // 2025-03-10 is in policy month 15 (2025-03-01 .. 2025-04-01).
        assert_eq!(
            o.state.mgsv,
            mgsv_after(100_000.0, i_nf(), 23, &[(15, 5_000.0)])
        );
        assert!(o.state.mgsv < mgsv_after(100_000.0, i_nf(), 23, &[]));
        assert!(o.mismatches.is_empty());
    }

    /// A withdrawal on a monthiversary is the new month's.
    #[test]
    fn a_withdrawal_on_a_monthiversary_belongs_to_the_month_it_opens() {
        let w = [(date("2025-03-01"), 5_000.0)];
        let o = open(&policy(None, &w)).unwrap();
        assert_eq!(
            o.state.mgsv,
            mgsv_after(100_000.0, i_nf(), 23, &[(15, 5_000.0)])
        );
    }

    /// The row's terms override the product's wholesale.
    #[test]
    fn the_rows_locked_rate_guarantee_and_floor_rate_are_used() {
        let cols = FixedAnnuityInforce {
            locked: Some((0.05, date("2027-01-01"))),
            nonforfeiture_rate: Some(0.01),
            ..Default::default()
        };
        let o = open(&policy(Some(&cols), &[])).unwrap();
        assert_eq!(o.state.credit, CreditState::declared(0.05, 36, 0.01));
        let i = 1.01_f64.powf(1.0 / 12.0) - 1.0;
        assert_eq!(o.state.mgsv, mgsv_after(100_000.0, i, 23, &[]));
    }

    #[test]
    fn a_withdrawal_outside_issue_to_valuation_is_refused() {
        for d in ["2023-12-31", "2026-01-02"] {
            let w = [(date(d), 1.0)];
            let e = open(&policy(None, &w)).err().expect("refused");
            assert!(
                e.to_string().contains("policy 7") && e.to_string().contains(d),
                "{e}"
            );
        }
    }

    #[test]
    fn withdrawals_on_new_business_are_refused() {
        let w = [(date("2024-01-01"), 1.0)];
        let p = Policy {
            account_value: None,
            ..policy(None, &w)
        };
        assert!(open(&p).err().unwrap().to_string().contains("policy 7"));
    }

    /// R-4: a mismatch beyond a cent a year warns, naming the policy, the
    /// column and both values, and the model's value stands.
    #[test]
    fn the_admin_check_warns_beyond_tolerance_and_keeps_the_models_value() {
        let model = mgsv_after(100_000.0, i_nf(), 23, &[]);
        // One whole year since issue: a cent.
        let close = FixedAnnuityInforce {
            admin_mgsv: Some(model + 0.009),
            ..Default::default()
        };
        assert!(
            open(&policy(Some(&close), &[]))
                .unwrap()
                .mismatches
                .is_empty()
        );
        let far = FixedAnnuityInforce {
            admin_mgsv: Some(model + 25.0),
            admin_csv: Some(1.0),
            ..Default::default()
        };
        let o = open(&policy(Some(&far), &[])).unwrap();
        assert_eq!(o.state.mgsv, model, "the model's value stands");
        assert_eq!(o.mismatches.len(), 2);
        assert!(o.mismatches[0].contains("policy 7") && o.mismatches[0].contains("admin_mgsv"));
        assert!(o.mismatches[0].contains(&format!("{:.2}", model + 25.0)));
        assert!(o.mismatches[0].contains(&format!("{model:.2}")));
        // The CSV in year 2: 108,000 less 8% of the excess over the 10% free.
        let csv = 108_000.0 - 0.08 * (108_000.0 - 10_800.0);
        assert!(o.mismatches[1].contains("admin_csv"));
        assert!(
            o.mismatches[1].contains(&format!("{csv:.2}")),
            "{}",
            o.mismatches[1]
        );
    }

    #[test]
    fn the_withdrawals_file_reads_by_name_and_refuses_bad_rows() {
        let dir = std::env::temp_dir().join(format!("fa_wd_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("w.csv");
        std::fs::write(
            &path,
            "amount,policy_id,date\n500,7,2025-03-10\n250.5,7,2025-06-01\n",
        )
        .unwrap();
        let w = load_withdrawals(&path).unwrap();
        assert_eq!(
            w[&7],
            vec![(date("2025-03-10"), 500.0), (date("2025-06-01"), 250.5)]
        );
        std::fs::write(&path, "policy_id,date,amount\n7,2025-03-10,-1\n").unwrap();
        assert!(load_withdrawals(&path).is_err());
        std::fs::write(&path, "policy_id,when,amount\n").unwrap();
        assert!(
            load_withdrawals(&path)
                .unwrap_err()
                .to_string()
                .contains("date")
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
