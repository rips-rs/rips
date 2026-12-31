//! Contract loading (CSV and database) and audit policy selection.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::Path;

use flexible_engine::DeathBenefitOption;

// ── Contract type ───────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Contract {
    pub policy_id: u64,
    pub product_id: String,
    pub gender: String,
    pub risk_class: String,
    pub issue_age: u32,
    pub face_amount: f64,
    pub annual_premium: f64,
    /// Payments per year (1, 2, 4, 12). `None` when the source carries no
    /// mode (blank or absent CSV field, NULL database column) —
    /// the engine falls back to the product TOML `default_premium_mode`.
    pub premium_mode: Option<u32>,
    pub issue_date: String,
    pub loan_balance: f64,
    pub audit: bool,
    /// UL death-benefit option. `None` when the source carries none (blank
    /// or absent CSV field) — the product TOML `default_db_option` governs.
    pub db_option: Option<DeathBenefitOption>,
    /// Minimum Monthly Premium for the basic no-lapse guarantee, as printed
    /// on the policy schedule. `None` (blank, absent, NULL) falls back to
    /// the product's rate table.
    pub minimum_monthly_premium: Option<f64>,
    /// ISWL's side fund at the valuation date, per policy (`spec/iswl`
    /// REQ-304). Zero for new business and for every other product. May be
    /// negative: a negative fund continues.
    pub fund_value: f64,
    /// ISWL's premium-offset (vanishing premium) election.
    pub premium_offset: bool,
    /// Par WL's per-policy data (`spec/par-wl` D-13): `Some` when the row
    /// states a dividend election, `None` for every other product.
    pub par_wl: Option<ParWlInforce>,
    /// A whole-life loan's interest accrued since the last anniversary, per
    /// policy (`spec/policy-loans` REQ-503, Q-1); blank ⇒ 0. `loan_balance`
    /// is the principal with the capitalised interest.
    pub loan_accrued_interest: f64,
    /// The policy's own loan terms (REQ-105): the rate, and for ISWL the
    /// loaned fund spread. `None` ⇒ the product's.
    pub loan_rate: Option<f64>,
    pub loaned_fund_spread: Option<f64>,
    /// A fixed annuity's per-policy data (`spec/fixed-annuity` D-7): `Some`
    /// when the row states any of its columns, `None` otherwise.
    pub fixed_annuity: Option<FixedAnnuityInforce>,
    /// A variable annuity's in-force guarantee bases and contract value from
    /// PostgreSQL (`inforce_va`). `None` for CSV loads or non-VA rows.
    pub va_inforce: Option<VaInforceDetail>,
    /// Optional in-force RILA mid-term state (`rila_term_start_level`,
    /// `rila_current_index_level`, `rila_term_start_mvr`; audit items C5/C7).
    pub rila_inforce: Option<RilaInforceDetail>,
    /// Optional initial `inforce` fraction read from CSV when present (`#451`).
    /// `None` preserves the engine default (`1.0`).
    pub inforce: Option<f64>,
}

/// Optional RILA mid-term in-force detail loaded from CSV `rila_*` columns (C5/C7).
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RilaInforceDetail {
    pub term_start_level: Option<f64>,
    pub current_index_level: Option<f64>,
    pub term_start_mvr: Option<f64>,
}

/// Variable annuity in-force detail loaded from `inforce_va` or optional CSV
/// `va_*` columns (`spec/va-rider-extensions` FR-4).
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaInforceDetail {
    pub contract_value: f64,
    pub gmdb_base: f64,
    pub gmwb_base: f64,
    pub gmab_base: f64,
    pub maturity_date: Option<chrono::NaiveDate>,
    pub gmmb_base: f64,
    pub gmib_base: f64,
    /// Remaining finite GMWB pool. `None` distinguishes a `NULL`/blank input
    /// from an explicitly exhausted `Some(0.0)` balance (audit item C1).
    pub gmwb_balance: Option<f64>,
    pub gmwb_withdrawal_rate: Option<f64>,
    pub rollup_rate: Option<f64>,
    pub cumulative_withdrawals: f64,
}

/// Optional VA rider columns accepted in policy CSV extracts.
const VA_INFORCE_COLUMNS: [&str; 10] = [
    "va_maturity_date",
    "va_gmdb_base",
    "va_gmwb_base",
    "va_gmwb_balance",
    "va_gmab_base",
    "va_gmmb_base",
    "va_gmib_base",
    "va_rollup_rate",
    "va_wb_rate",
    "va_cumulative_withdrawals",
];

/// Optional RILA mid-term columns accepted in policy CSV extracts (C5/C7).
const RILA_INFORCE_COLUMNS: [&str; 3] = [
    "rila_term_start_level",
    "rila_current_index_level",
    "rila_term_start_mvr",
];

fn parse_va_inforce<'a>(get: &impl Fn(&str) -> &'a str) -> anyhow::Result<Option<VaInforceDetail>> {
    if VA_INFORCE_COLUMNS.iter().all(|c| get(c).is_empty()) {
        return Ok(None);
    }
    let number = |c: &str| -> anyhow::Result<Option<f64>> {
        optional_f64(get(c)).map_err(|e| anyhow::anyhow!("bad {c}: {e}"))
    };
    let maturity_date = match get("va_maturity_date") {
        "" => None,
        s => Some(
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map_err(|e| anyhow::anyhow!("bad va_maturity_date '{s}': {e}"))?,
        ),
    };
    Ok(Some(VaInforceDetail {
        contract_value: 0.0,
        gmdb_base: number("va_gmdb_base")?.unwrap_or(0.0),
        gmwb_base: number("va_gmwb_base")?.unwrap_or(0.0),
        gmab_base: number("va_gmab_base")?.unwrap_or(0.0),
        maturity_date,
        gmmb_base: number("va_gmmb_base")?.unwrap_or(0.0),
        gmib_base: number("va_gmib_base")?.unwrap_or(0.0),
        gmwb_balance: number("va_gmwb_balance")?,
        gmwb_withdrawal_rate: number("va_wb_rate")?,
        rollup_rate: number("va_rollup_rate")?,
        cumulative_withdrawals: number("va_cumulative_withdrawals")?.unwrap_or(0.0),
    }))
}

fn parse_rila_inforce<'a>(
    get: &impl Fn(&str) -> &'a str,
) -> anyhow::Result<Option<RilaInforceDetail>> {
    if RILA_INFORCE_COLUMNS.iter().all(|c| get(c).is_empty()) {
        return Ok(None);
    }
    let number = |c: &str| -> anyhow::Result<Option<f64>> {
        optional_f64(get(c)).map_err(|e| anyhow::anyhow!("bad {c}: {e}"))
    };
    Ok(Some(RilaInforceDetail {
        term_start_level: number("rila_term_start_level")?,
        current_index_level: number("rila_current_index_level")?,
        term_start_mvr: number("rila_term_start_mvr")?,
    }))
}

/// A fixed annuity's in-force columns (`spec/fixed-annuity` D-7, REQ-303).
/// The account value is the policy's `FixedAccount` buckets (D-8); the MGSV
/// is built by the model, and the admin values only check it (R-4).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixedAnnuityInforce {
    /// The rate locked at issue and the date its guarantee period ends,
    /// stated together (REQ-303). `None` ⇒ the product's.
    pub locked: Option<(f64, chrono::NaiveDate)>,
    /// The MGSV's nonforfeiture rate. `None` ⇒ the product's.
    pub nonforfeiture_rate: Option<f64>,
    /// The admin system's MGSV and cash surrender value at the valuation
    /// date, for the check alone.
    pub admin_mgsv: Option<f64>,
    pub admin_csv: Option<f64>,
}

/// The fixed annuity's columns, in their header order.
const FIXED_ANNUITY_COLUMNS: [&str; 5] = [
    "fa_locked_rate",
    "fa_guarantee_end",
    "nonforfeiture_rate",
    "admin_mgsv",
    "admin_csv",
];

/// A row's fixed-annuity data: `None` when it states none of the columns.
/// The locked rate and the guarantee's end are both stated or neither.
fn parse_fixed_annuity<'a>(
    get: &impl Fn(&str) -> &'a str,
) -> anyhow::Result<Option<FixedAnnuityInforce>> {
    if FIXED_ANNUITY_COLUMNS.iter().all(|c| get(c).is_empty()) {
        return Ok(None);
    }
    let number = |c: &str| -> anyhow::Result<Option<f64>> {
        optional_f64(get(c)).map_err(|e| anyhow::anyhow!("bad {c}: {e}"))
    };
    let locked = match (number("fa_locked_rate")?, get("fa_guarantee_end")) {
        (None, "") => None,
        (Some(rate), end) if !end.is_empty() => Some((
            rate,
            chrono::NaiveDate::parse_from_str(end, "%Y-%m-%d")
                .map_err(|e| anyhow::anyhow!("bad fa_guarantee_end '{end}': {e}"))?,
        )),
        _ => {
            return Err(anyhow::anyhow!(
                "fa_locked_rate and fa_guarantee_end: state both or neither"
            ));
        }
    };
    Ok(Some(FixedAnnuityInforce {
        locked,
        nonforfeiture_rate: number("nonforfeiture_rate")?,
        admin_mgsv: number("admin_mgsv")?,
        admin_csv: number("admin_csv")?,
    }))
}

/// A par WL policy's inforce data (`spec/par-wl` REQ-504, D-13).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParWlInforce {
    /// The dividend election, held at its extract value (Q-14).
    pub election: actuarial_math::policy_month::par_wl::Election,
    pub pua_face: f64,
    /// The accumulate deposit.
    pub div_accumulation: f64,
    /// The premium-reduction deposit.
    pub div_pr_deposit: f64,
    /// One-year term bought at the last anniversary.
    pub oyt_amount: f64,
    /// The dividend declared for the policy year in force, per unit,
    /// unfloored (D-6): `None` for new business, which works its first
    /// year's out in month 1.
    pub declared: Option<actuarial_math::policy_month::par_wl::DividendYear>,
}

// ── CSV loading ─────────────────────────────────────────────────

/// Parse an optional per-policy `audit` flag. Truthy = `"true"`
/// (case-insensitive) or `"1"`; empty ⇒ `false`. A flagged policy is selected
/// for full per-policy tracestore detail via [`resolve_audit_set`].
fn parse_audit_flag(field: &str) -> bool {
    let t = field.trim();
    t.eq_ignore_ascii_case("true") || t == "1"
}

/// Parse a premium mode: blank ⇒ `None` (the product TOML
/// `default_premium_mode` governs); a name or a payments-per-year number.
fn parse_premium_mode(s: &str) -> anyhow::Result<Option<u32>> {
    Ok(match s.trim() {
        "" => None,
        "Annual" => Some(1),
        "Semi-Annual" | "SemiAnnual" => Some(2),
        "Quarterly" => Some(4),
        "Monthly" => Some(12),
        other => Some(
            other
                .parse::<u32>()
                .map_err(|e| anyhow::anyhow!("bad premium_mode '{other}': {e}"))?,
        ),
    })
}

/// Parse a yes/no column: blank ⇒ `false`; `true`/`false` (any case) or
/// `1`/`0`. Anything else is an error — an election that half parses must not
/// silently read as "no".
fn parse_flag(name: &str, s: &str) -> anyhow::Result<bool> {
    match s.trim() {
        "" | "0" => Ok(false),
        "1" => Ok(true),
        t if t.eq_ignore_ascii_case("true") => Ok(true),
        t if t.eq_ignore_ascii_case("false") => Ok(false),
        other => Err(anyhow::anyhow!("bad {name} '{other}' (true/false or 1/0)")),
    }
}

/// The election shares, in their column order.
const ELECTION_COLUMNS: [&str; 5] = [
    "div_cash",
    "div_premium_reduction",
    "div_accumulate",
    "div_pua",
    "div_oyt",
];
/// The declared dividend's components, in their column order.
const DECLARED_COLUMNS: [&str; 5] = [
    "div_base_interest",
    "div_base_mortality",
    "div_base_expense",
    "div_pua_interest",
    "div_pua_mortality",
];

/// A row's par WL data (`spec/par-wl` D-13): `None` when it states no
/// election; the election's five shares together; the declared dividend's
/// five components together or not at all. Each group is all or nothing, so
/// a half-stated one is an error, not a zero.
fn parse_par_wl<'a>(
    get: &impl Fn(&str) -> &'a str,
    parse_f64: &impl Fn(&str, f64) -> anyhow::Result<f64>,
) -> anyhow::Result<Option<ParWlInforce>> {
    let all_or_none = |cols: &[&str; 5], what: &str| -> anyhow::Result<Option<[f64; 5]>> {
        let stated = cols.iter().filter(|c| !get(c).is_empty()).count();
        match stated {
            0 => Ok(None),
            5 => {
                let mut v = [0.0; 5];
                for (x, c) in v.iter_mut().zip(cols) {
                    *x = parse_f64(c, 0.0)?;
                }
                Ok(Some(v))
            }
            _ => Err(anyhow::anyhow!(
                "{what}: state all of {} or none",
                cols.join(", ")
            )),
        }
    };
    let Some(e) = all_or_none(&ELECTION_COLUMNS, "the par WL dividend election")? else {
        for c in [
            "pua_face",
            "div_accumulation",
            "div_pr_deposit",
            "oyt_amount",
        ]
        .iter()
        .chain(DECLARED_COLUMNS.iter())
        {
            if !get(c).is_empty() {
                return Err(anyhow::anyhow!(
                    "{c} is set but the row states no par WL dividend election"
                ));
            }
        }
        return Ok(None);
    };
    use actuarial_math::policy_month::dividend::DividendComponents;
    use actuarial_math::policy_month::par_wl::{DividendYear, Election};
    let pua_face = parse_f64("pua_face", 0.0)?;
    Ok(Some(ParWlInforce {
        election: Election {
            cash: e[0],
            premium_reduction: e[1],
            accumulate: e[2],
            pua: e[3],
            oyt: e[4],
        },
        pua_face,
        div_accumulation: parse_f64("div_accumulation", 0.0)?,
        div_pr_deposit: parse_f64("div_pr_deposit", 0.0)?,
        oyt_amount: parse_f64("oyt_amount", 0.0)?,
        declared: all_or_none(&DECLARED_COLUMNS, "the par WL declared dividend")?.map(|d| {
            DividendYear {
                base: DividendComponents {
                    interest: d[0],
                    mortality: d[1],
                    expense: d[2],
                },
                pua: DividendComponents {
                    interest: d[3],
                    mortality: d[4],
                    expense: 0.0,
                },
                pua_face,
            }
        }),
    }))
}

/// Parse a UL death-benefit option: blank ⇒ `None` (the product TOML
/// `default_db_option` governs); `LevelA`/`A`, `IncreasingB`/`B`,
/// `ReturnOfPremiumC`/`C`.
fn parse_db_option(s: &str) -> anyhow::Result<Option<DeathBenefitOption>> {
    Ok(match s.trim() {
        "" => None,
        "LevelA" | "A" => Some(DeathBenefitOption::LevelA),
        "IncreasingB" | "B" => Some(DeathBenefitOption::IncreasingB),
        "ReturnOfPremiumC" | "C" => Some(DeathBenefitOption::ReturnOfPremiumC),
        other => {
            return Err(anyhow::anyhow!(
                "bad db_option '{other}' (LevelA/A, IncreasingB/B, ReturnOfPremiumC/C)"
            ));
        }
    })
}

/// Columns every contract row must carry.
const REQUIRED_COLUMNS: [&str; 6] = [
    "policy_id",
    "product_id",
    "issue_age",
    "gender",
    "risk_class",
    "face_amount",
];
/// Columns a file may carry; blank or absent takes the stated default.
const OPTIONAL_COLUMNS: [&str; 45] = [
    "annual_premium",          // 0 ⇒ derived downstream
    "premium_mode",            // product default_premium_mode
    "issue_date",              // empty
    "loan_balance",            // 0
    "audit",                   // false
    "db_option",               // product default_db_option (UL only)
    "minimum_monthly_premium", // product basic-guarantee rate table
    "fund_value",              // 0 (ISWL new business)
    "premium_offset",          // false (ISWL)
    // Par WL (spec/par-wl D-13). The five election shares are stated
    // together; a row with none is not par WL.
    "div_cash",
    "div_premium_reduction",
    "div_accumulate",
    "div_pua",
    "div_oyt",
    "pua_face",         // 0
    "div_accumulation", // 0
    "div_pr_deposit",   // 0
    "oyt_amount",       // 0
    // The dividend declared for the year in force, per unit, unfloored:
    // stated together, or not at all (new business).
    "div_base_interest",
    "div_base_mortality",
    "div_base_expense",
    "div_pua_interest",
    "div_pua_mortality",
    // Whole-life loans (spec/policy-loans REQ-503).
    "loan_accrued_interest", // 0
    "loan_rate",             // the product's
    "loaned_fund_spread",    // the product's (ISWL)
    "inforce",               // optional initial inforce (#451); default 1.0
    // The fixed annuity (spec/fixed-annuity D-7).
    "fa_locked_rate",     // the product's declared rate, with fa_guarantee_end
    "fa_guarantee_end",   // the product's guarantee period, with fa_locked_rate
    "nonforfeiture_rate", // the product's
    "admin_mgsv",         // no check
    "admin_csv",          // no check
    // Variable annuity rider detail (spec/va-rider-extensions FR-4).
    "va_maturity_date",
    "va_gmdb_base",
    "va_gmwb_base",
    "va_gmwb_balance",
    "va_gmab_base",
    "va_gmmb_base",
    "va_gmib_base",
    "va_rollup_rate",
    "va_wb_rate",
    "va_cumulative_withdrawals",
    // RILA mid-term in-force detail (audit items C5/C7).
    "rila_term_start_level",
    "rila_current_index_level",
    "rila_term_start_mvr",
];

/// Pre-resolved CSV header column indices, computed once per file so the row
/// loop performs O(1) field access without per-field linear header scans.
struct CsvColumns {
    num_columns: usize,
    policy_id: usize,
    product_id: usize,
    issue_age: usize,
    gender: usize,
    risk_class: usize,
    face_amount: usize,
    annual_premium: Option<usize>,
    premium_mode: Option<usize>,
    issue_date: Option<usize>,
    loan_balance: Option<usize>,
    audit: Option<usize>,
    db_option: Option<usize>,
    minimum_monthly_premium: Option<usize>,
    fund_value: Option<usize>,
    premium_offset: Option<usize>,
    loan_accrued_interest: Option<usize>,
    loan_rate: Option<usize>,
    loaned_fund_spread: Option<usize>,
    inforce: Option<usize>,
    div_cash: Option<usize>,
    div_premium_reduction: Option<usize>,
    div_accumulate: Option<usize>,
    div_pua: Option<usize>,
    div_oyt: Option<usize>,
    pua_face: Option<usize>,
    div_accumulation: Option<usize>,
    div_pr_deposit: Option<usize>,
    oyt_amount: Option<usize>,
    div_base_interest: Option<usize>,
    div_base_mortality: Option<usize>,
    div_base_expense: Option<usize>,
    div_pua_interest: Option<usize>,
    div_pua_mortality: Option<usize>,
    fa_locked_rate: Option<usize>,
    fa_guarantee_end: Option<usize>,
    nonforfeiture_rate: Option<usize>,
    admin_mgsv: Option<usize>,
    admin_csv: Option<usize>,
    va_maturity_date: Option<usize>,
    va_gmdb_base: Option<usize>,
    va_gmwb_base: Option<usize>,
    va_gmwb_balance: Option<usize>,
    va_gmab_base: Option<usize>,
    va_gmmb_base: Option<usize>,
    va_gmib_base: Option<usize>,
    va_rollup_rate: Option<usize>,
    va_wb_rate: Option<usize>,
    va_cumulative_withdrawals: Option<usize>,
    rila_term_start_level: Option<usize>,
    rila_current_index_level: Option<usize>,
    rila_term_start_mvr: Option<usize>,
    has_any_par_wl: bool,
    has_any_fa: bool,
    has_any_va: bool,
    has_any_rila: bool,
}

impl CsvColumns {
    fn from_header(path: &Path, header: &str) -> anyhow::Result<Self> {
        let columns: Vec<&str> = header.split(',').map(str::trim).collect();
        for &c in &columns {
            if !REQUIRED_COLUMNS.contains(&c) && !OPTIONAL_COLUMNS.contains(&c) {
                return Err(anyhow::anyhow!(
                    "{path:?}: unknown column '{c}'. Required: {}; optional: {}",
                    REQUIRED_COLUMNS.join(", "),
                    OPTIONAL_COLUMNS.join(", ")
                ));
            }
        }
        let idx = |name: &str| columns.iter().position(|&c| c == name);
        let req = |name: &str| -> anyhow::Result<usize> {
            idx(name).ok_or_else(|| anyhow::anyhow!("{path:?}: missing required column '{name}'"))
        };

        let div_cash = idx("div_cash");
        let div_premium_reduction = idx("div_premium_reduction");
        let div_accumulate = idx("div_accumulate");
        let div_pua = idx("div_pua");
        let div_oyt = idx("div_oyt");
        let pua_face = idx("pua_face");
        let div_accumulation = idx("div_accumulation");
        let div_pr_deposit = idx("div_pr_deposit");
        let oyt_amount = idx("oyt_amount");
        let div_base_interest = idx("div_base_interest");
        let div_base_mortality = idx("div_base_mortality");
        let div_base_expense = idx("div_base_expense");
        let div_pua_interest = idx("div_pua_interest");
        let div_pua_mortality = idx("div_pua_mortality");
        let has_any_par_wl = [
            div_cash,
            div_premium_reduction,
            div_accumulate,
            div_pua,
            div_oyt,
            pua_face,
            div_accumulation,
            div_pr_deposit,
            oyt_amount,
            div_base_interest,
            div_base_mortality,
            div_base_expense,
            div_pua_interest,
            div_pua_mortality,
        ]
        .iter()
        .any(Option::is_some);

        let fa_locked_rate = idx("fa_locked_rate");
        let fa_guarantee_end = idx("fa_guarantee_end");
        let nonforfeiture_rate = idx("nonforfeiture_rate");
        let admin_mgsv = idx("admin_mgsv");
        let admin_csv = idx("admin_csv");
        let has_any_fa = [
            fa_locked_rate,
            fa_guarantee_end,
            nonforfeiture_rate,
            admin_mgsv,
            admin_csv,
        ]
        .iter()
        .any(Option::is_some);

        let va_maturity_date = idx("va_maturity_date");
        let va_gmdb_base = idx("va_gmdb_base");
        let va_gmwb_base = idx("va_gmwb_base");
        let va_gmwb_balance = idx("va_gmwb_balance");
        let va_gmab_base = idx("va_gmab_base");
        let va_gmmb_base = idx("va_gmmb_base");
        let va_gmib_base = idx("va_gmib_base");
        let va_rollup_rate = idx("va_rollup_rate");
        let va_wb_rate = idx("va_wb_rate");
        let va_cumulative_withdrawals = idx("va_cumulative_withdrawals");
        let has_any_va = [
            va_maturity_date,
            va_gmdb_base,
            va_gmwb_base,
            va_gmwb_balance,
            va_gmab_base,
            va_gmmb_base,
            va_gmib_base,
            va_rollup_rate,
            va_wb_rate,
            va_cumulative_withdrawals,
        ]
        .iter()
        .any(Option::is_some);
        let rila_term_start_level = idx("rila_term_start_level");
        let rila_current_index_level = idx("rila_current_index_level");
        let rila_term_start_mvr = idx("rila_term_start_mvr");
        let has_any_rila = [
            rila_term_start_level,
            rila_current_index_level,
            rila_term_start_mvr,
        ]
        .iter()
        .any(Option::is_some);

        Ok(Self {
            num_columns: columns.len(),
            policy_id: req("policy_id")?,
            product_id: req("product_id")?,
            issue_age: req("issue_age")?,
            gender: req("gender")?,
            risk_class: req("risk_class")?,
            face_amount: req("face_amount")?,
            annual_premium: idx("annual_premium"),
            premium_mode: idx("premium_mode"),
            issue_date: idx("issue_date"),
            loan_balance: idx("loan_balance"),
            audit: idx("audit"),
            db_option: idx("db_option"),
            minimum_monthly_premium: idx("minimum_monthly_premium"),
            fund_value: idx("fund_value"),
            premium_offset: idx("premium_offset"),
            loan_accrued_interest: idx("loan_accrued_interest"),
            loan_rate: idx("loan_rate"),
            loaned_fund_spread: idx("loaned_fund_spread"),
            inforce: idx("inforce"),
            div_cash,
            div_premium_reduction,
            div_accumulate,
            div_pua,
            div_oyt,
            pua_face,
            div_accumulation,
            div_pr_deposit,
            oyt_amount,
            div_base_interest,
            div_base_mortality,
            div_base_expense,
            div_pua_interest,
            div_pua_mortality,
            fa_locked_rate,
            fa_guarantee_end,
            nonforfeiture_rate,
            admin_mgsv,
            admin_csv,
            va_maturity_date,
            va_gmdb_base,
            va_gmwb_base,
            va_gmwb_balance,
            va_gmab_base,
            va_gmmb_base,
            va_gmib_base,
            va_rollup_rate,
            va_wb_rate,
            va_cumulative_withdrawals,
            rila_term_start_level,
            rila_current_index_level,
            rila_term_start_mvr,
            has_any_par_wl,
            has_any_fa,
            has_any_va,
            has_any_rila,
        })
    }

    #[inline]
    fn by_name(&self, name: &str) -> Option<usize> {
        match name {
            "div_cash" => self.div_cash,
            "div_premium_reduction" => self.div_premium_reduction,
            "div_accumulate" => self.div_accumulate,
            "div_pua" => self.div_pua,
            "div_oyt" => self.div_oyt,
            "pua_face" => self.pua_face,
            "div_accumulation" => self.div_accumulation,
            "div_pr_deposit" => self.div_pr_deposit,
            "oyt_amount" => self.oyt_amount,
            "div_base_interest" => self.div_base_interest,
            "div_base_mortality" => self.div_base_mortality,
            "div_base_expense" => self.div_base_expense,
            "div_pua_interest" => self.div_pua_interest,
            "div_pua_mortality" => self.div_pua_mortality,
            "fa_locked_rate" => self.fa_locked_rate,
            "fa_guarantee_end" => self.fa_guarantee_end,
            "nonforfeiture_rate" => self.nonforfeiture_rate,
            "admin_mgsv" => self.admin_mgsv,
            "admin_csv" => self.admin_csv,
            "va_maturity_date" => self.va_maturity_date,
            "va_gmdb_base" => self.va_gmdb_base,
            "va_gmwb_base" => self.va_gmwb_base,
            "va_gmwb_balance" => self.va_gmwb_balance,
            "va_gmab_base" => self.va_gmab_base,
            "va_gmmb_base" => self.va_gmmb_base,
            "va_gmib_base" => self.va_gmib_base,
            "va_rollup_rate" => self.va_rollup_rate,
            "va_wb_rate" => self.va_wb_rate,
            "va_cumulative_withdrawals" => self.va_cumulative_withdrawals,
            "rila_term_start_level" => self.rila_term_start_level,
            "rila_current_index_level" => self.rila_current_index_level,
            "rila_term_start_mvr" => self.rila_term_start_mvr,
            _ => None,
        }
    }
}

/// Load contracts from a CSV file. The header names the columns and the
/// order is free: rows are read by column name, never by position.
///
/// Required: `policy_id, product_id, issue_age, gender, risk_class,
/// face_amount`. Optional (blank or absent ⇒ default): `annual_premium`,
/// `premium_mode`, `issue_date`, `loan_balance`, `audit`, `db_option`,
/// `minimum_monthly_premium`, `fund_value`, `premium_offset`. An unknown column is
/// an error, so a misspelt optional column fails instead of silently taking
/// its default.
#[cfg(test)]
pub(crate) fn load_contracts(path: &Path) -> anyhow::Result<Vec<Contract>> {
    let bytes = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("Cannot open contracts file {:?}: {}", path, e))?;
    load_contracts_from_bytes(path, &bytes)
}

/// Parse contracts directly from raw CSV bytes so replay capture pins the
/// exact bytes consumed by the loader without a second open (`#849`).
pub(crate) fn load_contracts_from_bytes(
    path: &Path,
    bytes: &[u8],
) -> anyhow::Result<Vec<Contract>> {
    let mut reader = BufReader::new(std::io::Cursor::new(bytes));
    let mut line_buf = String::new();
    let header_bytes = reader
        .read_line(&mut line_buf)
        .map_err(|e| anyhow::anyhow!("Error reading header: {}", e))?;
    if header_bytes == 0 {
        return Err(anyhow::anyhow!("Empty contracts file"));
    }
    let header = line_buf.trim_end_matches(['\r', '\n']);
    let cols = CsvColumns::from_header(path, header)?;

    let mut contracts = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(cols.num_columns);
    let mut line_num = 1usize;
    loop {
        line_buf.clear();
        let bytes_read = reader
            .read_line(&mut line_buf)
            .map_err(|e| anyhow::anyhow!("Line {}: {}", line_num + 1, e))?;
        if bytes_read == 0 {
            break;
        }
        line_num += 1;
        let line = line_buf.trim();
        if line.is_empty() {
            continue;
        }
        spans.clear();
        let mut offset = 0usize;
        for raw_field in line.split(',') {
            let lead = raw_field.len() - raw_field.trim_start().len();
            let trimmed = raw_field.trim();
            let start = offset + lead;
            let end = start + trimmed.len();
            spans.push((start, end));
            offset += raw_field.len() + 1;
        }
        if spans.len() != cols.num_columns {
            return Err(anyhow::anyhow!(
                "Line {} has {} fields, the header has {}",
                line_num,
                spans.len(),
                cols.num_columns
            ));
        }

        let field_at = |idx: usize| -> &str {
            let (s, e) = spans[idx];
            &line[s..e]
        };
        let opt_field = |idx: Option<usize>| -> &str { idx.map_or("", field_at) };
        let parse_opt_f64 = |idx: Option<usize>, name: &str, default: f64| -> anyhow::Result<f64> {
            match opt_field(idx) {
                "" => Ok(default),
                s => s
                    .parse()
                    .map_err(|e| anyhow::anyhow!("Line {} bad {}: {}", line_num, name, e)),
            }
        };
        let get_named = |name: &str| -> &str { cols.by_name(name).map_or("", field_at) };
        let parse_named_f64 = |name: &str, default: f64| -> anyhow::Result<f64> {
            match get_named(name) {
                "" => Ok(default),
                s => s
                    .parse()
                    .map_err(|e| anyhow::anyhow!("Line {} bad {}: {}", line_num, name, e)),
            }
        };

        contracts.push(Contract {
            policy_id: field_at(cols.policy_id)
                .parse()
                .map_err(|e| anyhow::anyhow!("Line {} bad policy_id: {}", line_num, e))?,
            product_id: field_at(cols.product_id).to_string(),
            issue_age: field_at(cols.issue_age)
                .parse()
                .map_err(|e| anyhow::anyhow!("Line {} bad issue_age: {}", line_num, e))?,
            gender: field_at(cols.gender).to_string(),
            risk_class: field_at(cols.risk_class).to_string(),
            face_amount: field_at(cols.face_amount)
                .parse()
                .map_err(|e| anyhow::anyhow!("Line {} bad face_amount: {}", line_num, e))?,
            annual_premium: parse_opt_f64(cols.annual_premium, "annual_premium", 0.0)?,
            premium_mode: parse_premium_mode(opt_field(cols.premium_mode))
                .map_err(|e| anyhow::anyhow!("Line {}: {}", line_num, e))?,
            issue_date: opt_field(cols.issue_date).to_string(),
            loan_balance: parse_opt_f64(cols.loan_balance, "loan_balance", 0.0)?,
            audit: parse_audit_flag(opt_field(cols.audit)),
            db_option: parse_db_option(opt_field(cols.db_option))
                .map_err(|e| anyhow::anyhow!("Line {}: {}", line_num, e))?,
            minimum_monthly_premium: match opt_field(cols.minimum_monthly_premium) {
                "" => None,
                s => Some(s.parse().map_err(|e| {
                    anyhow::anyhow!("Line {} bad minimum_monthly_premium: {}", line_num, e)
                })?),
            },
            fund_value: parse_opt_f64(cols.fund_value, "fund_value", 0.0)?,
            premium_offset: parse_flag("premium_offset", opt_field(cols.premium_offset))
                .map_err(|e| anyhow::anyhow!("Line {}: {}", line_num, e))?,
            par_wl: if cols.has_any_par_wl {
                parse_par_wl(&get_named, &parse_named_f64)
                    .map_err(|e| anyhow::anyhow!("Line {line_num}: {e}"))?
            } else {
                None
            },
            loan_accrued_interest: parse_opt_f64(
                cols.loan_accrued_interest,
                "loan_accrued_interest",
                0.0,
            )?,
            loan_rate: optional_f64(opt_field(cols.loan_rate))
                .map_err(|e| anyhow::anyhow!("Line {line_num} bad loan_rate: {e}"))?,
            loaned_fund_spread: optional_f64(opt_field(cols.loaned_fund_spread))
                .map_err(|e| anyhow::anyhow!("Line {line_num} bad loaned_fund_spread: {e}"))?,
            fixed_annuity: if cols.has_any_fa {
                parse_fixed_annuity(&get_named)
                    .map_err(|e| anyhow::anyhow!("Line {line_num}: {e}"))?
            } else {
                None
            },
            va_inforce: if cols.has_any_va {
                parse_va_inforce(&get_named).map_err(|e| anyhow::anyhow!("Line {line_num}: {e}"))?
            } else {
                None
            },
            rila_inforce: if cols.has_any_rila {
                parse_rila_inforce(&get_named)
                    .map_err(|e| anyhow::anyhow!("Line {line_num}: {e}"))?
            } else {
                None
            },
            inforce: match cols.inforce {
                Some(i) => {
                    let parsed = optional_f64(opt_field(Some(i)))
                        .map_err(|e| anyhow::anyhow!("Line {line_num} bad inforce: {e}"))?;
                    if let Some(v) = parsed
                        && (!v.is_finite() || !(0.0..=1.0).contains(&v))
                    {
                        anyhow::bail!(
                            "Line {line_num} bad inforce: {v} (must be finite and within [0.0, 1.0])"
                        );
                    }
                    parsed
                }
                None => None,
            },
        });
    }
    Ok(contracts)
}

/// A blank cell is `None`, as a NULL column is.
fn optional_f64(s: &str) -> Result<Option<f64>, std::num::ParseFloatError> {
    match s {
        "" => Ok(None),
        s => s.parse().map(Some),
    }
}

// ── Database loading ────────────────────────────────────────────

/// Database contract loading configuration.
///
/// The current schema (see `rips-server/internal/database/migrations/006_add_inforce_tables.sql`)
/// groups contracts by a named `inforce_loads` row; `snapshot_value` carries
/// either a numeric `load_id` or an `inforce_loads.name`, and `products`
/// optionally restricts the query to a subset of `product_id` values.
pub(crate) struct DbContractConfig<'a> {
    pub snapshot_value: Option<&'a str>,
    pub products: &'a [String],
}

/// Contracts and separate-account fund allocations loaded together from one
/// PostgreSQL `inforce_loads` snapshot, plus structured loader degradation
/// counts propagated to `RunManifest.degradation_counts` (A5).
pub(crate) struct DbInforceLoad {
    pub contracts: Vec<Contract>,
    pub vul_alloc_map: crate::alm_setup::VulAllocMap,
    pub load_degradations: std::collections::BTreeMap<String, usize>,
}

/// Incremental accumulator for `inforce_fund_buckets` (`bucket_type = 'SeparateAccount'`)
/// rows streamed from PostgreSQL portals, avoiding materializing every row into
/// an intermediate `Vec` before folding into [`crate::alm_setup::VulAllocMap`].
#[derive(Default)]
struct SeparateAccountBucketAccumulator {
    raw:
        std::collections::HashMap<u64, std::collections::HashMap<flexible_engine::AssetClass, f64>>,
}

impl SeparateAccountBucketAccumulator {
    fn add_row(&mut self, policy_id: u64, bucket_id: &str, balance: f64) -> anyhow::Result<()> {
        let class = actuarial_math::scenario::AssetClass::parse(bucket_id).ok_or_else(|| {
            anyhow::anyhow!(
                "policy {policy_id}: unrecognized SeparateAccount bucket_id '{bucket_id}'"
            )
        })?;
        if !balance.is_finite() || balance < 0.0 {
            anyhow::bail!(
                "policy {policy_id}: invalid SeparateAccount balance {balance} for '{bucket_id}'"
            );
        }
        *self
            .raw
            .entry(policy_id)
            .or_default()
            .entry(class)
            .or_insert(0.0) += balance;
        Ok(())
    }

    fn finish(self) -> crate::alm_setup::VulAllocMap {
        let mut out = std::collections::HashMap::with_capacity(self.raw.len());
        for (policy_id, balances) in self.raw {
            let total: f64 = balances.values().sum();
            if total > 0.0 {
                let weights = balances
                    .into_iter()
                    .map(|(class, bal)| (class, bal / total))
                    .collect();
                out.insert(policy_id, (total, weights));
            }
        }
        out
    }
}

/// Aggregate raw `(policy_id, bucket_id, balance)` rows from
/// `inforce_fund_buckets` (`bucket_type = 'SeparateAccount'`) into the
/// engine's `(total_value, normalized_weights)` [`crate::alm_setup::VulAllocMap`].
#[cfg(test)]
pub(crate) fn aggregate_db_separate_account_buckets<I, S>(
    rows: I,
) -> anyhow::Result<crate::alm_setup::VulAllocMap>
where
    I: IntoIterator<Item = (u64, S, f64)>,
    S: AsRef<str>,
{
    let mut acc = SeparateAccountBucketAccumulator::default();
    for (policy_id, bucket_id, balance) in rows {
        acc.add_row(policy_id, bucket_id.as_ref(), balance)?;
    }
    Ok(acc.finish())
}

fn require_non_empty_db_field(
    field: &str,
    policy_id: i64,
    value: Option<String>,
) -> anyhow::Result<String> {
    match value {
        Some(v) if !v.trim().is_empty() => Ok(v.trim().to_string()),
        _ => anyhow::bail!(
            "policy {policy_id}: missing required database column '{field}' in inforce_policies"
        ),
    }
}

fn decimal_to_f64(field: &str, policy_id: i64, d: rust_decimal::Decimal) -> anyhow::Result<f64> {
    rust_decimal::prelude::ToPrimitive::to_f64(&d).ok_or_else(|| {
        anyhow::anyhow!("policy {policy_id}: {field} decimal '{d}' cannot convert to f64")
    })
}

fn opt_decimal_to_f64(
    field: &str,
    policy_id: i64,
    d: Option<rust_decimal::Decimal>,
) -> anyhow::Result<Option<f64>> {
    d.map(|v| decimal_to_f64(field, policy_id, v)).transpose()
}

fn format_pg_query_error(e: &tokio_postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        format!(
            "Query failed ({}): {}{}",
            db.code().code(),
            db.message(),
            db.detail().map(|d| format!(" — {}", d)).unwrap_or_default()
        )
    } else {
        format!("Query failed: {}", e)
    }
}

/// Validate that contracts loaded from PostgreSQL (`contract_source == "database"`)
/// do not resolve to product families (`iswl`, `par_wl`, `fixed_annuity`) whose
/// per-policy columns do not exist in `inforce_policies`.
pub(crate) fn validate_database_contract_products(
    contract_source: &str,
    contracts: &[Contract],
    classify_unsupported: impl Fn(&str) -> Option<&'static str>,
) -> anyhow::Result<()> {
    if contract_source != "database" {
        return Ok(());
    }
    for c in contracts {
        if let Some(kind) = classify_unsupported(&c.product_id) {
            return Err(anyhow::anyhow!(
                "contract_source='database' does not support product '{}' (kind '{kind}'): \
                 table 'inforce_policies' lacks required {kind} detail columns \
                 (policy_id={}); load from CSV instead",
                c.product_id,
                c.policy_id
            ));
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn load_contracts_from_db(cfg: &DbContractConfig) -> anyhow::Result<Vec<Contract>> {
    Ok(load_inforce_from_db(cfg)?.contracts)
}

pub(crate) fn load_inforce_from_db(cfg: &DbContractConfig) -> anyhow::Result<DbInforceLoad> {
    let snapshot_raw = match cfg.snapshot_value {
        Some(s) if !s.is_empty() => s,
        _ => {
            anyhow::bail!(
                "contract_snapshot (inforce_loads.load_id or name) is required for database source"
            );
        }
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("Tokio runtime: {}", e))?;

    rt.block_on(async {
        let host = std::env::var("DB_HOST").unwrap_or_else(|_| "localhost".to_string());
        let port = std::env::var("DB_PORT").unwrap_or_else(|_| "5432".to_string());
        let dbname = std::env::var("DB_NAME").unwrap_or_else(|_| "rips".to_string());
        let user = std::env::var("DB_USERNAME").unwrap_or_else(|_| "rips".to_string());
        let password =
            insurance_core::database::env_password_or_dev_fallback("DB_PASSWORD", "rips_test");

        let conn_str = format!(
            "host={} port={} dbname={} user={} password={}",
            host, port, dbname, user, password
        );

        let (mut client, connection) = tokio_postgres::connect(&conn_str, tokio_postgres::NoTls)
            .await
            .map_err(|e| anyhow::anyhow!("Database connection failed: {}", e))?;

        tokio::spawn(async move {
            if let Err(e) = connection.await {
                tracing::error!(error = %e, "database connection error");
            }
        });

        let load_id: i64 = if let Ok(id) = snapshot_raw.parse::<i64>() {
            id
        } else {
            let row = client
                .query_opt(
                    "SELECT load_id FROM inforce_loads WHERE name = $1 ORDER BY load_id DESC LIMIT 1",
                    &[&snapshot_raw],
                )
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?;
            row.map(|r| r.get::<_, i64>(0)).ok_or_else(|| {
                anyhow::anyhow!(
                    "contract_snapshot '{}' not found in inforce_loads (pass numeric load_id or exact load name)",
                    snapshot_raw
                )
            })?
        };

        let product_filter: Option<Vec<String>> = if cfg.products.is_empty() {
            None
        } else {
            Some(cfg.products.to_vec())
        };

        // Count skipped External / incomplete / product-filtered rows in
        // PostgreSQL so they are never transferred over the wire, while
        // preserving full diagnostic totals.
        let skip_counts_row = match &product_filter {
            Some(products) => client
                .query_one(
                    "SELECT \
                        COUNT(*) FILTER (WHERE product_id = ANY($2) \
                            AND LOWER(BTRIM(COALESCE(product_type, ''))) = 'external'), \
                        COUNT(*) FILTER (WHERE product_id = ANY($2) \
                            AND (BTRIM(COALESCE(product_type, '')) = '' \
                                OR (LOWER(BTRIM(COALESCE(product_type, ''))) <> 'external' \
                                    AND (issue_age IS NULL OR face_amount IS NULL)))), \
                        COUNT(*) FILTER (WHERE product_id IS NULL OR NOT (product_id = ANY($2))) \
                     FROM inforce_policies \
                     WHERE load_id = $1",
                    &[&load_id, products],
                )
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?,
            None => client
                .query_one(
                    "SELECT \
                        COUNT(*) FILTER (WHERE LOWER(BTRIM(COALESCE(product_type, ''))) = 'external'), \
                        COUNT(*) FILTER (WHERE BTRIM(COALESCE(product_type, '')) = '' \
                            OR (LOWER(BTRIM(COALESCE(product_type, ''))) <> 'external' \
                                AND (issue_age IS NULL OR face_amount IS NULL))), \
                        0::bigint \
                     FROM inforce_policies \
                     WHERE load_id = $1",
                    &[&load_id],
                )
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?,
        };
        let skipped_external = skip_counts_row.get::<_, i64>(0) as usize;
        let skipped_missing = skip_counts_row.get::<_, i64>(1) as usize;
        let skipped_product_filter = skip_counts_row.get::<_, i64>(2) as usize;

        // Pull registry columns for projectable rows plus VA guarantee bases
        // from `inforce_va` when present.
        let base_query = "
            SELECT p.policy_id,
                   p.product_id,
                   p.product_type,
                   p.gender,
                   p.risk_class,
                   p.issue_age,
                   p.face_amount,
                   p.annual_premium,
                   p.premium_mode,
                   p.issue_date,
                   p.loan_balance,
                   p.audit,
                   p.db_option,
                   p.minimum_monthly_premium,
                   p.loan_accrued_interest,
                   p.loan_rate,
                   p.loaned_fund_spread,
                   v.contract_value,
                   v.gmdb_base,
                   v.gmwb_base,
                   v.gmab_base,
                   v.maturity_date,
                   v.gmmb_base,
                   v.gmib_base,
                   v.gmwb_balance,
                   v.gmwb_withdrawal_rate,
                   v.rollup_rate,
                   v.cumulative_withdrawals
            FROM inforce_policies p
            LEFT JOIN inforce_va v
              ON v.load_id = p.load_id AND v.policy_id = p.policy_id
            WHERE p.load_id = $1
              AND p.product_type IS NOT NULL
              AND BTRIM(p.product_type) <> ''
              AND LOWER(BTRIM(p.product_type)) <> 'external'
              AND p.issue_age IS NOT NULL
              AND p.face_amount IS NOT NULL
        ";
        let query = if product_filter.is_some() {
            format!("{base_query} AND p.product_id = ANY($2) ORDER BY p.policy_id")
        } else {
            format!("{base_query} ORDER BY p.policy_id")
        };

        // Stream rows incrementally via a bound PostgreSQL portal (`query_portal`
        // wraps `query_portal_raw` inside `tokio_postgres` without requiring
        // `futures-util` in root `Cargo.toml`) so large inforce loads do not
        // materialize 100K+ `Row` buffers simultaneously.
        const PORTAL_BATCH_ROWS: i32 = 2_000;
        let tx = client
            .transaction()
            .await
            .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?;
        let portal = match &product_filter {
            Some(products) => tx
                .bind(&query, &[&load_id, products])
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?,
            None => tx
                .bind(&query, &[&load_id])
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?,
        };

        let mut contracts = Vec::new();

        loop {
            let rows = tx
                .query_portal(&portal, PORTAL_BATCH_ROWS)
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?;
            if rows.is_empty() {
                break;
            }
            contracts.reserve(rows.len());

            for row in &rows {
                let policy_id: i64 = row.get(0);
                let product_id: Option<String> = row.get(1);
                let _product_type: Option<String> = row.get(2);

                let gender: Option<String> = row.get(3);
                let risk_class: Option<String> = row.get(4);
                let issue_age: i32 = row.get(5);
                let face_amount: rust_decimal::Decimal = row.get(6);
                let annual_premium: Option<rust_decimal::Decimal> = row.get(7);
                let premium_mode: Option<i32> = row.get(8);
                let issue_date: Option<chrono::NaiveDate> = row.get(9);
                let loan_balance: Option<rust_decimal::Decimal> = row.get(10);
                let audit: Option<bool> = row.get(11);
                let db_option: Option<String> = row.get(12);
                let db_option = parse_db_option(db_option.as_deref().unwrap_or(""))
                    .map_err(|e| anyhow::anyhow!("policy {policy_id}: {e}"))?;
                let minimum_monthly_premium: Option<rust_decimal::Decimal> = row.get(13);
                // spec/policy-loans DQ-6, migration 013: NULL reads as a blank.
                let loan_accrued_interest =
                    opt_decimal_to_f64("loan_accrued_interest", policy_id, row.get(14))?;
                let loan_rate = opt_decimal_to_f64("loan_rate", policy_id, row.get(15))?;
                let loaned_fund_spread =
                    opt_decimal_to_f64("loaned_fund_spread", policy_id, row.get(16))?;
                let va_cv = opt_decimal_to_f64("contract_value", policy_id, row.get(17))?;
                let va_gmdb = opt_decimal_to_f64("gmdb_base", policy_id, row.get(18))?;
                let va_gmwb = opt_decimal_to_f64("gmwb_base", policy_id, row.get(19))?;
                let va_gmab = opt_decimal_to_f64("gmab_base", policy_id, row.get(20))?;
                let va_maturity_date: Option<chrono::NaiveDate> = row.get(21);
                let va_gmmb = opt_decimal_to_f64("gmmb_base", policy_id, row.get(22))?;
                let va_gmib = opt_decimal_to_f64("gmib_base", policy_id, row.get(23))?;
                let va_gmwb_balance = opt_decimal_to_f64("gmwb_balance", policy_id, row.get(24))?;
                let va_gmwb_rate =
                    opt_decimal_to_f64("gmwb_withdrawal_rate", policy_id, row.get(25))?;
                let va_rollup_rate = opt_decimal_to_f64("rollup_rate", policy_id, row.get(26))?;
                let va_cum_wd =
                    opt_decimal_to_f64("cumulative_withdrawals", policy_id, row.get(27))?;
                let va_inforce = if va_cv.is_some()
                    || va_gmdb.is_some()
                    || va_gmwb.is_some()
                    || va_gmab.is_some()
                    || va_maturity_date.is_some()
                    || va_gmmb.is_some()
                    || va_gmib.is_some()
                    || va_gmwb_balance.is_some()
                {
                    Some(VaInforceDetail {
                        contract_value: va_cv.unwrap_or(0.0),
                        gmdb_base: va_gmdb.unwrap_or(0.0),
                        gmwb_base: va_gmwb.unwrap_or(0.0),
                        gmab_base: va_gmab.unwrap_or(0.0),
                        maturity_date: va_maturity_date,
                        gmmb_base: va_gmmb.unwrap_or(0.0),
                        gmib_base: va_gmib.unwrap_or(0.0),
                        gmwb_balance: va_gmwb_balance,
                        gmwb_withdrawal_rate: va_gmwb_rate,
                        rollup_rate: va_rollup_rate,
                        cumulative_withdrawals: va_cum_wd.unwrap_or(0.0),
                    })
                } else {
                    None
                };

                contracts.push(Contract {
                    policy_id: policy_id as u64,
                    product_id: require_non_empty_db_field("product_id", policy_id, product_id)?,
                    gender: require_non_empty_db_field("gender", policy_id, gender)?,
                    risk_class: require_non_empty_db_field("risk_class", policy_id, risk_class)?,
                    issue_age: issue_age as u32,
                    face_amount: decimal_to_f64("face_amount", policy_id, face_amount)?,
                    annual_premium: opt_decimal_to_f64(
                        "annual_premium",
                        policy_id,
                        annual_premium,
                    )?
                    .unwrap_or(0.0),
                    premium_mode: premium_mode.map(|m| m as u32),
                    issue_date: issue_date.map(|d| d.to_string()).unwrap_or_default(),
                    loan_balance: opt_decimal_to_f64("loan_balance", policy_id, loan_balance)?
                        .unwrap_or(0.0),
                    audit: audit.unwrap_or(false),
                    // NULL ⇒ the product default governs (migration 011).
                    db_option,
                    // NULL ⇒ the product's rate table (migration 012).
                    minimum_monthly_premium: opt_decimal_to_f64(
                        "minimum_monthly_premium",
                        policy_id,
                        minimum_monthly_premium,
                    )?,
                    // `inforce_policies` has no ISWL columns: the database source
                    // loads no ISWL fund or election (the CSV does, REQ-304).
                    fund_value: 0.0,
                    premium_offset: false,
                    par_wl: None,
                    loan_accrued_interest: loan_accrued_interest.unwrap_or(0.0),
                    loan_rate,
                    loaned_fund_spread,
                    // Nor fixed-annuity columns; the CSV carries them.
                    fixed_annuity: None,
                    va_inforce,
                    rila_inforce: None,
                    inforce: None,
                });
            }
        }

        // Stream SeparateAccount buckets for the same load (and product filter)
        // in the same snapshot transaction so VA/VUL subaccount splits stay
        // consistent with `inforce_policies`.
        let bucket_base = "
            SELECT b.policy_id, b.bucket_id, b.balance
            FROM inforce_fund_buckets b
            INNER JOIN inforce_policies p
              ON p.load_id = b.load_id AND p.policy_id = b.policy_id
            WHERE b.load_id = $1
              AND b.bucket_type = 'SeparateAccount'
        ";
        let bucket_query = if product_filter.is_some() {
            format!("{bucket_base} AND p.product_id = ANY($2) ORDER BY b.policy_id, b.bucket_id")
        } else {
            format!("{bucket_base} ORDER BY b.policy_id, b.bucket_id")
        };
        let bucket_portal = match &product_filter {
            Some(products) => tx
                .bind(&bucket_query, &[&load_id, products])
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?,
            None => tx
                .bind(&bucket_query, &[&load_id])
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?,
        };
        const BUCKET_BATCH_ROWS: i32 = 10_000;
        let mut bucket_acc = SeparateAccountBucketAccumulator::default();
        loop {
            let rows = tx
                .query_portal(&bucket_portal, BUCKET_BATCH_ROWS)
                .await
                .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?;
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                let policy_id: i64 = row.get(0);
                let bucket_id: &str = row.get(1);
                let balance: rust_decimal::Decimal = row.get(2);
                let bal = decimal_to_f64("balance", policy_id, balance)?;
                bucket_acc.add_row(policy_id as u64, bucket_id, bal)?;
            }
        }
        let vul_alloc_map = bucket_acc.finish();

        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("{}", format_pg_query_error(&e)))?;

        let mut load_degradations = std::collections::BTreeMap::new();
        if skipped_external > 0 {
            load_degradations.insert("db_skipped_external_contracts".to_string(), skipped_external);
            tracing::warn!(
                count = skipped_external,
                load_id = load_id,
                "skipped policies with product_type='External' (values supplied by another system)"
            );
        }
        if skipped_missing > 0 {
            load_degradations.insert(
                "db_skipped_missing_field_contracts".to_string(),
                skipped_missing,
            );
            tracing::warn!(
                count = skipped_missing,
                load_id = load_id,
                "skipped policies with missing product_type, issue_age, or face_amount"
            );
        }
        if skipped_product_filter > 0 {
            load_degradations.insert(
                "db_excluded_by_product_filter".to_string(),
                skipped_product_filter,
            );
            tracing::warn!(
                count = skipped_product_filter,
                load_id = load_id,
                products = ?product_filter.as_deref().unwrap_or(&[]),
                "excluded policies outside the configured RunConfig.products filter"
            );
        }

        tracing::info!(
            count = contracts.len(),
            va_buckets = vul_alloc_map.len(),
            load_id = load_id,
            "loaded contracts from database"
        );
        Ok(DbInforceLoad {
            contracts,
            vul_alloc_map,
            load_degradations,
        })
    })
}

// ── Audit policy selection ──────────────────────────────────────

/// Merge the three audit selection sources into a set of policy IDs.
pub(crate) fn resolve_audit_set(
    contracts: &[Contract],
    audit_config: Option<&rips::engine::AuditConfig>,
) -> HashSet<String> {
    let mut audit_set = HashSet::new();

    // 1. Contract CSV flag
    for c in contracts {
        if c.audit {
            audit_set.insert(c.policy_id.to_string());
        }
    }

    if let Some(cfg) = audit_config {
        // 2. Explicit list from config
        for id in &cfg.policy_ids {
            audit_set.insert(id.clone());
        }

        // 3. Deterministic random sample
        if cfg.sample_rate > 0.0 {
            use std::hash::{Hash, Hasher};
            for c in contracts {
                let policy_id = c.policy_id.to_string();
                if audit_set.contains(&policy_id) {
                    continue;
                }
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                policy_id.hash(&mut hasher);
                cfg.sample_seed.hash(&mut hasher);
                let hash_val = hasher.finish();
                let normalized = (hash_val as f64) / (u64::MAX as f64);
                if normalized < cfg.sample_rate {
                    audit_set.insert(policy_id);
                }
            }
        }
    }

    audit_set
}

// ── Lossless versioned contract snapshot (`#850` D2) ────────────

pub(crate) const CONTRACT_SNAPSHOT_FORMAT_VERSION: &str = "v1";

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ContractSnapshotFileV1 {
    format_version: String,
    contracts: Vec<ContractSnapshotRecordV1>,
    #[serde(default)]
    separate_account_allocations: std::collections::BTreeMap<u64, SeparateAccountSnapshotV1>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SeparateAccountSnapshotV1 {
    total_value: f64,
    weights: std::collections::BTreeMap<actuarial_math::scenario::AssetClass, f64>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ContractSnapshotRecordV1 {
    policy_id: u64,
    product_id: String,
    gender: String,
    risk_class: String,
    issue_age: u32,
    face_amount: f64,
    annual_premium: f64,
    premium_mode: Option<u32>,
    issue_date: String,
    loan_balance: f64,
    audit: bool,
    db_option: Option<DeathBenefitOption>,
    minimum_monthly_premium: Option<f64>,
    fund_value: f64,
    premium_offset: bool,
    par_wl: Option<ParWlInforce>,
    loan_accrued_interest: f64,
    loan_rate: Option<f64>,
    loaned_fund_spread: Option<f64>,
    fixed_annuity: Option<FixedAnnuityInforce>,
    va_inforce: Option<VaInforceDetail>,
    rila_inforce: Option<RilaInforceDetail>,
    inforce: Option<f64>,
}

// Exhaustive zero-wildcard destructuring guarantees adding any field to `Contract`
// fails to compile until wired into `ContractSnapshotRecordV1`.
impl From<&Contract> for ContractSnapshotRecordV1 {
    fn from(c: &Contract) -> Self {
        let Contract {
            policy_id,
            product_id,
            gender,
            risk_class,
            issue_age,
            face_amount,
            annual_premium,
            premium_mode,
            issue_date,
            loan_balance,
            audit,
            db_option,
            minimum_monthly_premium,
            fund_value,
            premium_offset,
            par_wl,
            loan_accrued_interest,
            loan_rate,
            loaned_fund_spread,
            fixed_annuity,
            va_inforce,
            rila_inforce,
            inforce,
        } = c;
        Self {
            policy_id: *policy_id,
            product_id: product_id.clone(),
            gender: gender.clone(),
            risk_class: risk_class.clone(),
            issue_age: *issue_age,
            face_amount: *face_amount,
            annual_premium: *annual_premium,
            premium_mode: *premium_mode,
            issue_date: issue_date.clone(),
            loan_balance: *loan_balance,
            audit: *audit,
            db_option: *db_option,
            minimum_monthly_premium: *minimum_monthly_premium,
            fund_value: *fund_value,
            premium_offset: *premium_offset,
            par_wl: *par_wl,
            loan_accrued_interest: *loan_accrued_interest,
            loan_rate: *loan_rate,
            loaned_fund_spread: *loaned_fund_spread,
            fixed_annuity: fixed_annuity.clone(),
            va_inforce: *va_inforce,
            rila_inforce: *rila_inforce,
            inforce: *inforce,
        }
    }
}

impl From<ContractSnapshotRecordV1> for Contract {
    fn from(s: ContractSnapshotRecordV1) -> Self {
        let ContractSnapshotRecordV1 {
            policy_id,
            product_id,
            gender,
            risk_class,
            issue_age,
            face_amount,
            annual_premium,
            premium_mode,
            issue_date,
            loan_balance,
            audit,
            db_option,
            minimum_monthly_premium,
            fund_value,
            premium_offset,
            par_wl,
            loan_accrued_interest,
            loan_rate,
            loaned_fund_spread,
            fixed_annuity,
            va_inforce,
            rila_inforce,
            inforce,
        } = s;
        Self {
            policy_id,
            product_id,
            gender,
            risk_class,
            issue_age,
            face_amount,
            annual_premium,
            premium_mode,
            issue_date,
            loan_balance,
            audit,
            db_option,
            minimum_monthly_premium,
            fund_value,
            premium_offset,
            par_wl,
            loan_accrued_interest,
            loan_rate,
            loaned_fund_spread,
            fixed_annuity,
            va_inforce,
            rila_inforce,
            inforce,
        }
    }
}

fn check_finite(pid: u64, fields: &[(&str, f64)]) -> Result<(), String> {
    for &(name, v) in fields {
        if !v.is_finite() {
            return Err(format!(
                "contract snapshot policy {pid}: non-finite float in '{name}' ({v})"
            ));
        }
    }
    Ok(())
}

fn check_opt_finite(pid: u64, fields: &[(&str, Option<f64>)]) -> Result<(), String> {
    for &(name, opt) in fields {
        if let Some(v) = opt {
            check_finite(pid, &[(name, v)])?;
        }
    }
    Ok(())
}

fn validate_contract_snapshot_record(c: &Contract) -> Result<(), String> {
    let pid = c.policy_id;
    let f = |xs: &[(&str, f64)]| check_finite(pid, xs);
    let o = |xs: &[(&str, Option<f64>)]| check_opt_finite(pid, xs);
    f(&[
        ("face_amount", c.face_amount),
        ("annual_premium", c.annual_premium),
        ("loan_balance", c.loan_balance),
        ("fund_value", c.fund_value),
        ("loan_accrued_interest", c.loan_accrued_interest),
    ])?;
    o(&[
        ("minimum_monthly_premium", c.minimum_monthly_premium),
        ("loan_rate", c.loan_rate),
        ("loaned_fund_spread", c.loaned_fund_spread),
    ])?;
    if let Some(v) = c.inforce
        && (!v.is_finite() || !(0.0..=1.0).contains(&v))
    {
        return Err(format!(
            "contract snapshot policy {pid}: bad inforce {v} (must be finite and within [0.0, 1.0])"
        ));
    }
    if let Some(ref p) = c.par_wl {
        p.election
            .check()
            .map_err(|e| format!("contract snapshot policy {pid}: {e}"))?;
        f(&[
            ("par_wl.pua_face", p.pua_face),
            ("par_wl.div_accumulation", p.div_accumulation),
            ("par_wl.div_pr_deposit", p.div_pr_deposit),
            ("par_wl.oyt_amount", p.oyt_amount),
        ])?;
        if let Some(ref d) = p.declared {
            f(&[
                ("par_wl.declared.base.interest", d.base.interest),
                ("par_wl.declared.base.mortality", d.base.mortality),
                ("par_wl.declared.base.expense", d.base.expense),
                ("par_wl.declared.pua.interest", d.pua.interest),
                ("par_wl.declared.pua.mortality", d.pua.mortality),
                ("par_wl.declared.pua.expense", d.pua.expense),
                ("par_wl.declared.pua_face", d.pua_face),
            ])?;
        }
    }
    if let Some(ref fa) = c.fixed_annuity {
        o(&[
            ("fixed_annuity.locked.rate", fa.locked.map(|(r, _)| r)),
            ("fixed_annuity.nonforfeiture_rate", fa.nonforfeiture_rate),
            ("fixed_annuity.admin_mgsv", fa.admin_mgsv),
            ("fixed_annuity.admin_csv", fa.admin_csv),
        ])?;
    }
    if let Some(ref va) = c.va_inforce {
        f(&[
            ("va_inforce.contract_value", va.contract_value),
            ("va_inforce.gmdb_base", va.gmdb_base),
            ("va_inforce.gmwb_base", va.gmwb_base),
            ("va_inforce.gmab_base", va.gmab_base),
            ("va_inforce.gmmb_base", va.gmmb_base),
            ("va_inforce.gmib_base", va.gmib_base),
            (
                "va_inforce.cumulative_withdrawals",
                va.cumulative_withdrawals,
            ),
        ])?;
        o(&[
            ("va_inforce.gmwb_balance", va.gmwb_balance),
            ("va_inforce.gmwb_withdrawal_rate", va.gmwb_withdrawal_rate),
            ("va_inforce.rollup_rate", va.rollup_rate),
        ])?;
    }
    if let Some(ref ri) = c.rila_inforce {
        o(&[
            ("rila_inforce.term_start_level", ri.term_start_level),
            ("rila_inforce.current_index_level", ri.current_index_level),
            ("rila_inforce.term_start_mvr", ri.term_start_mvr),
        ])?;
    }
    Ok(())
}

fn validate_separate_account_entry(
    policy_id: u64,
    total_value: f64,
    weights: &std::collections::BTreeMap<actuarial_math::scenario::AssetClass, f64>,
) -> Result<(), String> {
    if !total_value.is_finite() || total_value < 0.0 {
        return Err(format!(
            "contract snapshot policy {policy_id}: invalid separate account total_value ({total_value})"
        ));
    }
    for (class, &w) in weights {
        if !w.is_finite() || w < 0.0 {
            return Err(format!(
                "contract snapshot policy {policy_id}: invalid separate account weight for {class:?} ({w})"
            ));
        }
    }
    if total_value > 0.0 || !weights.is_empty() {
        let weight_sum: f64 = weights.values().sum();
        if weights.is_empty() || !weight_sum.is_finite() || (weight_sum - 1.0).abs() > 1e-6 {
            return Err(format!(
                "contract snapshot policy {policy_id}: separate account weights must be non-empty and sum to 1.0 (got {weight_sum})"
            ));
        }
    }
    Ok(())
}

/// Serialize `contracts` and optional separate-account allocations into the
/// lossless versioned JSON snapshot format (`contracts.v1.json`, `#850` D2).
pub(crate) fn serialize_contract_snapshot_v1(
    contracts: &[Contract],
    vul_alloc_map: Option<&crate::alm_setup::VulAllocMap>,
) -> Result<Vec<u8>, String> {
    let mut sorted: Vec<&Contract> = contracts.iter().collect();
    sorted.sort_by_key(|c| c.policy_id);
    let mut records = Vec::with_capacity(sorted.len());
    for c in sorted {
        validate_contract_snapshot_record(c)?;
        records.push(ContractSnapshotRecordV1::from(c));
    }
    let mut separate_account_allocations = std::collections::BTreeMap::new();
    if let Some(vul) = vul_alloc_map {
        for (&policy_id, (total_value, weights)) in vul {
            let sorted_weights: std::collections::BTreeMap<_, _> =
                weights.iter().map(|(&k, &v)| (k, v)).collect();
            validate_separate_account_entry(policy_id, *total_value, &sorted_weights)?;
            separate_account_allocations.insert(
                policy_id,
                SeparateAccountSnapshotV1 {
                    total_value: *total_value,
                    weights: sorted_weights,
                },
            );
        }
    }
    let file = ContractSnapshotFileV1 {
        format_version: CONTRACT_SNAPSHOT_FORMAT_VERSION.into(),
        contracts: records,
        separate_account_allocations,
    };
    serde_json::to_vec_pretty(&file)
        .map_err(|e| format!("failed to serialize contract snapshot v1: {e}"))
}

/// Parse and validate a versioned contract snapshot (`contracts.v1.json`, `#850` D2)
/// from open-time bytes.
pub(crate) fn load_contract_snapshot_from_bytes(
    path: &Path,
    bytes: &[u8],
) -> anyhow::Result<(Vec<Contract>, Option<crate::alm_setup::VulAllocMap>)> {
    let file: ContractSnapshotFileV1 = serde_json::from_slice(bytes).map_err(|e| {
        anyhow::anyhow!("failed to parse contract snapshot {}: {e}", path.display())
    })?;
    if file.format_version != CONTRACT_SNAPSHOT_FORMAT_VERSION {
        anyhow::bail!(
            "contract snapshot {}: unsupported contract snapshot format_version '{}' (expected '{}')",
            path.display(),
            file.format_version,
            CONTRACT_SNAPSHOT_FORMAT_VERSION
        );
    }
    let mut contracts = Vec::with_capacity(file.contracts.len());
    for rec in file.contracts {
        let c: Contract = rec.into();
        validate_contract_snapshot_record(&c)
            .map_err(|e| anyhow::anyhow!("contract snapshot {}: {e}", path.display()))?;
        contracts.push(c);
    }
    let vul_map = if file.separate_account_allocations.is_empty() {
        None
    } else {
        let mut out =
            crate::alm_setup::VulAllocMap::with_capacity(file.separate_account_allocations.len());
        for (pid, entry) in file.separate_account_allocations {
            validate_separate_account_entry(pid, entry.total_value, &entry.weights)
                .map_err(|e| anyhow::anyhow!("contract snapshot {}: {e}", path.display()))?;
            out.insert(
                pid,
                (entry.total_value, entry.weights.into_iter().collect()),
            );
        }
        Some(out)
    };
    Ok((contracts, vul_map))
}

#[cfg(test)]
pub(crate) fn test_contract(policy_id: u64, product_id: &str) -> Contract {
    Contract {
        policy_id,
        product_id: product_id.into(),
        gender: "M".into(),
        risk_class: "NS".into(),
        issue_age: 35,
        face_amount: 100_000.0,
        annual_premium: 1_200.0,
        premium_mode: None,
        issue_date: "2022-01-01".into(),
        loan_balance: 0.0,
        audit: false,
        db_option: None,
        minimum_monthly_premium: None,
        fund_value: 0.0,
        premium_offset: false,
        par_wl: None,
        loan_accrued_interest: 0.0,
        loan_rate: None,
        loaned_fund_spread: None,
        fixed_annuity: None,
        va_inforce: None,
        rila_inforce: None,
        inforce: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp(tag: &str, content: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "rips-contracts-{}-{}-{}.csv",
            tag,
            std::process::id(),
            content.len()
        ));
        std::fs::File::create(&p)
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
        p
    }

    #[test]
    fn parse_audit_flag_truthiness() {
        assert!(parse_audit_flag("true"));
        assert!(parse_audit_flag("TRUE"));
        assert!(parse_audit_flag(" 1 "));
        assert!(!parse_audit_flag("0"));
        assert!(!parse_audit_flag("yes")); // only true/1 are truthy
        assert!(!parse_audit_flag(""));
    }

    #[test]
    fn inforce_csv_parses_audit_column() {
        // PAF-001: the `audit` column is the audit flag.
        let path = write_temp(
            "inforce-audit",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date,loan_balance,audit\n\
             1,ul_standard,35,M,NS,250000,3000,Annual,2025-01-01,0,true\n\
             2,ul_standard,45,F,NS,500000,6000,Annual,2025-01-01,0,false\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(contracts.len(), 2);
        assert!(contracts[0].audit, "policy 1 flagged audit=true");
        assert!(!contracts[1].audit, "policy 2 audit=false");
    }

    /// `spec/policy-loans` T-204 (DQ-6): the database source reads the three
    /// loan columns of migration 013, NULL as a blank. Gated: it needs the
    /// remote Postgres with 013 applied, and seeds (then deletes) its own
    /// load, so it is a Postgres write. Run with
    /// `cargo test --bin rips-engine -- --ignored reads_the_loan_columns`.
    #[test]
    #[ignore = "requires live PostgreSQL with rips-server migration 013 applied; writes and deletes a seed load"]
    fn the_database_source_reads_the_loan_columns() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let conn = format!(
            "host={} port={} dbname={} user={} password={}",
            std::env::var("DB_HOST").unwrap(),
            std::env::var("DB_PORT").unwrap_or_else(|_| "5432".into()),
            std::env::var("DB_NAME").unwrap_or_else(|_| "rips".into()),
            std::env::var("DB_USERNAME").unwrap_or_else(|_| "rips".into()),
            insurance_core::database::env_password_or_dev_fallback("DB_PASSWORD", "rips_test"),
        );
        let name = format!("policy-loans-t204-{}", std::process::id());
        let load_id: i64 = rt.block_on(async {
            let (client, connection) = tokio_postgres::connect(&conn, tokio_postgres::NoTls)
                .await
                .unwrap();
            tokio::spawn(connection);
            let row = client
                .query_one(
                    "INSERT INTO inforce_loads (name, valuation_date) VALUES ($1, '2026-01-01') \
                     RETURNING load_id",
                    &[&name],
                )
                .await
                .unwrap();
            let load_id: i64 = row.get(0);
            client
                .batch_execute(&format!(
                    "INSERT INTO inforce_policies (load_id, policy_id, product_id, product_type, \
                       gender, risk_class, issue_age, face_amount, annual_premium, loan_balance, \
                       loan_accrued_interest, loan_rate, loaned_fund_spread) VALUES \
                     ({load_id}, 1, 'ISWL', 'ISWL', 'M', 'NS', 45, 100000, 2400, 3000, 45.50, 0.07, 0.01), \
                     ({load_id}, 2, 'WL', 'WL', 'M', 'NS', 45, 100000, 1800, NULL, NULL, NULL, NULL)"
                ))
                .await
                .unwrap();
            load_id
        });
        let id = load_id.to_string();
        let got = load_contracts_from_db(&DbContractConfig {
            snapshot_value: Some(&id),
            products: &[],
        });
        rt.block_on(async {
            let (client, connection) = tokio_postgres::connect(&conn, tokio_postgres::NoTls)
                .await
                .unwrap();
            tokio::spawn(connection);
            client
                .execute("DELETE FROM inforce_loads WHERE load_id = $1", &[&load_id])
                .await
                .unwrap();
        });
        let got = got.unwrap();
        let (a, b) = (&got[0], &got[1]);
        assert_eq!(
            (
                a.loan_balance,
                a.loan_accrued_interest,
                a.loan_rate,
                a.loaned_fund_spread
            ),
            (3_000.0, 45.5, Some(0.07), Some(0.01))
        );
        assert_eq!(
            (
                b.loan_balance,
                b.loan_accrued_interest,
                b.loan_rate,
                b.loaned_fund_spread
            ),
            (0.0, 0.0, None, None)
        );
    }

    /// `spec/policy-loans` T-203: the whole-life loan columns read by name,
    /// blank meaning zero accrued interest and the product's terms.
    #[test]
    fn inforce_csv_reads_the_whole_life_loan_columns() {
        let path = write_temp(
            "inforce-loans",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,loan_balance,loan_accrued_interest,loan_rate,loaned_fund_spread\n\
             1,ISWL,45,M,NS,100000,2400,3000,45.5,0.07,0.01\n\
             2,WL,45,M,NS,100000,1800,,,,\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let (a, b) = (&contracts[0], &contracts[1]);
        assert_eq!(
            (
                a.loan_balance,
                a.loan_accrued_interest,
                a.loan_rate,
                a.loaned_fund_spread
            ),
            (3_000.0, 45.5, Some(0.07), Some(0.01))
        );
        assert_eq!(
            (
                b.loan_balance,
                b.loan_accrued_interest,
                b.loan_rate,
                b.loaned_fund_spread
            ),
            (0.0, 0.0, None, None)
        );
    }

    #[test]
    fn inforce_csv_without_audit_column_defaults_false() {
        // COMPAT-001: no audit column ⇒ false (no behaviour change).
        let path = write_temp(
            "inforce-noaudit",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
             1,ul_standard,35,M,NS,250000,3000,Annual,2025-01-01\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(contracts.len(), 1);
        assert!(!contracts[0].audit);
    }

    #[test]
    fn inforce_csv_premium_mode_words_and_blank() {
        // premium-mode feature: mode words map to payments/year; a blank
        // field is None (product TOML default_premium_mode governs).
        let path = write_temp(
            "inforce-mode",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
             1,ul_standard,35,M,NS,250000,3000,Annual,2025-01-01\n\
             2,ul_standard,45,F,NS,500000,6000,4,2025-01-01\n\
             3,ul_standard,55,M,NS,750000,9000,,2025-01-01\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(contracts[0].premium_mode, Some(1));
        assert_eq!(contracts[1].premium_mode, Some(4));
        assert_eq!(contracts[2].premium_mode, None);
    }

    #[test]
    fn columns_are_read_by_name_in_any_order_with_optional_defaults() {
        // Only the required columns, shuffled: optional ones take defaults.
        let path = write_temp(
            "by-name",
            "face_amount,gender,policy_id,risk_class,product_id,issue_age
             250000,M,7,NS,ul_standard,35
",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let c = &contracts[0];
        assert_eq!(
            (c.policy_id, c.issue_age, c.face_amount),
            (7, 35, 250_000.0)
        );
        assert_eq!((c.gender.as_str(), c.risk_class.as_str()), ("M", "NS"));
        assert_eq!(c.product_id, "ul_standard");
        assert_eq!(c.annual_premium, 0.0);
        assert_eq!(c.premium_mode, None);
        assert_eq!(c.issue_date, "");
        assert_eq!(c.loan_balance, 0.0);
        assert!(!c.audit);
    }

    #[test]
    fn the_legacy_positional_format_is_rejected() {
        // The header-less legacy layout (Gender,Risk_Class,Issue_Age,
        // Face_Amount) was dropped 2026-09-28; it names no policy or product.
        let path = write_temp(
            "legacy",
            "Gender,Risk_Class,Issue_Age,Face_Amount
M,NS,35,250000
",
        );
        let err = load_contracts(&path).err().unwrap();
        std::fs::remove_file(&path).ok();
        assert!(err.to_string().contains("unknown column 'Gender'"), "{err}");
    }

    #[test]
    fn a_missing_required_column_is_an_error() {
        let path = write_temp(
            "missing",
            "policy_id,product_id,issue_age,gender,risk_class
1,ul_standard,35,M,NS
",
        );
        let err = load_contracts(&path).err().unwrap();
        std::fs::remove_file(&path).ok();
        assert!(
            err.to_string()
                .contains("missing required column 'face_amount'"),
            "{err}"
        );
    }

    #[test]
    fn a_misspelt_column_is_an_error_not_a_default() {
        let path = write_temp(
            "typo",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,premium_mod
             1,ul_standard,35,M,NS,250000,Annual
",
        );
        let err = load_contracts(&path).err().unwrap();
        std::fs::remove_file(&path).ok();
        assert!(
            err.to_string().contains("unknown column 'premium_mod'"),
            "{err}"
        );
    }

    #[test]
    fn a_row_must_match_the_header_width() {
        let path = write_temp(
            "width",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount
1,ul_standard,35,M,NS
",
        );
        let err = load_contracts(&path).err().unwrap();
        std::fs::remove_file(&path).ok();
        assert!(
            err.to_string().contains("has 5 fields, the header has 6"),
            "{err}"
        );
    }

    #[test]
    fn db_option_column_names_blank_and_invalid() {
        let path = write_temp(
            "db-option",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,db_option\n\
             1,ul_standard,35,M,NS,250000,LevelA\n\
             2,ul_standard,35,M,NS,250000,B\n\
             3,ul_standard,35,M,NS,250000,ReturnOfPremiumC\n\
             4,ul_standard,35,M,NS,250000,\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(contracts[0].db_option, Some(DeathBenefitOption::LevelA));
        assert_eq!(
            contracts[1].db_option,
            Some(DeathBenefitOption::IncreasingB)
        );
        assert_eq!(
            contracts[2].db_option,
            Some(DeathBenefitOption::ReturnOfPremiumC)
        );
        assert_eq!(contracts[3].db_option, None, "blank ⇒ product default");

        let path = write_temp(
            "db-option-bad",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,db_option\n\
             1,ul_standard,35,M,NS,250000,Level\n",
        );
        let err = load_contracts(&path).err().unwrap();
        std::fs::remove_file(&path).ok();
        assert!(err.to_string().contains("bad db_option 'Level'"), "{err}");
    }

    #[test]
    fn minimum_monthly_premium_column_reads_the_policy_amount() {
        let path = write_temp(
            "mmp",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,minimum_monthly_premium\n\
             1,ul_standard,35,M,NS,250000,67.33\n\
             2,ul_standard,35,M,NS,250000,\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(contracts[0].minimum_monthly_premium, Some(67.33));
        assert_eq!(
            contracts[1].minimum_monthly_premium, None,
            "blank ⇒ the product table"
        );

        let path = write_temp(
            "mmp-bad",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,minimum_monthly_premium\n\
             1,ul_standard,35,M,NS,250000,sixty\n",
        );
        let err = load_contracts(&path).err().unwrap();
        std::fs::remove_file(&path).ok();
        assert!(
            err.to_string().contains("bad minimum_monthly_premium"),
            "{err}"
        );
    }

    fn mk(policy_id: u64, audit: bool) -> Contract {
        Contract {
            policy_id,
            product_id: "ul_standard".into(),
            gender: "M".into(),
            risk_class: "NS".into(),
            issue_age: 40,
            face_amount: 100_000.0,
            annual_premium: 1000.0,
            premium_mode: Some(12),
            issue_date: "2025-01-01".into(),
            loan_balance: 0.0,
            audit,
            db_option: None,
            minimum_monthly_premium: None,
            fund_value: 0.0,
            premium_offset: false,
            par_wl: None,
            loan_accrued_interest: 0.0,
            loan_rate: None,
            loaned_fund_spread: None,
            fixed_annuity: None,
            va_inforce: None,
            rila_inforce: None,
            inforce: None,
        }
    }

    #[test]
    fn iswl_fund_value_and_premium_offset_columns() {
        let path = write_temp(
            "iswl",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,fund_value,premium_offset\n\
             1,ISWL,45,M,NS,50000,1234.5,true\n\
             2,ISWL,45,M,NS,50000,-80.25,0\n\
             3,ISWL,45,M,NS,50000,,\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(
            (contracts[0].fund_value, contracts[0].premium_offset),
            (1234.5, true)
        );
        assert_eq!(
            (contracts[1].fund_value, contracts[1].premium_offset),
            (-80.25, false),
            "a negative fund carries in"
        );
        assert_eq!(
            (contracts[2].fund_value, contracts[2].premium_offset),
            (0.0, false),
            "blank ⇒ new business, not elected"
        );

        let path = write_temp(
            "iswl-bad",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,premium_offset\n\
             1,ISWL,45,M,NS,50000,yes\n",
        );
        let err = load_contracts(&path).err().unwrap();
        std::fs::remove_file(&path).ok();
        assert!(
            err.to_string().contains("bad premium_offset 'yes'"),
            "{err}"
        );
    }

    /// `spec/par-wl` T-203: the election, the layers and the declared
    /// dividend; each group all or nothing.
    #[test]
    fn par_wl_columns() {
        let header = "policy_id,product_id,issue_age,gender,risk_class,face_amount,\
                      div_cash,div_premium_reduction,div_accumulate,div_pua,div_oyt,\
                      pua_face,div_accumulation,div_pr_deposit,oyt_amount,\
                      div_base_interest,div_base_mortality,div_base_expense,\
                      div_pua_interest,div_pua_mortality";
        let path = write_temp(
            "par-wl",
            &format!(
                "{header}\n\
                 1,PAR,45,M,NS,100000,0,0,0.5,0.5,0,1200,350,0,0,0.002,0.0004,-0.0001,0.003,0.0002\n\
                 2,PAR,45,M,NS,100000,1,0,0,0,0,,,,,,,,,\n\
                 3,WL,45,M,NS,100000,,,,,,,,,,,,,,\n"
            ),
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let p = contracts[0].par_wl.expect("an election states par WL");
        assert_eq!((p.election.accumulate, p.election.pua), (0.5, 0.5));
        assert_eq!((p.pua_face, p.div_accumulation), (1200.0, 350.0));
        let d = p.declared.expect("the declared dividend is stated");
        assert_eq!(
            d.base.expense, -0.0001,
            "unfloored, as the extract states it"
        );
        assert_eq!((d.pua.interest, d.pua_face), (0.003, 1200.0));
        let nb = contracts[1]
            .par_wl
            .expect("an election alone: new business");
        assert_eq!((nb.election.cash, nb.declared), (1.0, None));
        assert_eq!(contracts[2].par_wl, None, "no election: not par WL");

        for (row, named) in [
            (
                "4,PAR,45,M,NS,100000,1,0,0,,0,,,,,,,,,",
                "dividend election",
            ),
            (
                "5,PAR,45,M,NS,100000,1,0,0,0,0,,,,,0.002,,,,",
                "declared dividend",
            ),
            ("6,WL,45,M,NS,100000,,,,,,500,,,,,,,,", "pua_face is set"),
        ] {
            let path = write_temp("par-wl-bad", &format!("{header}\n{row}\n"));
            let err = load_contracts(&path).err().unwrap();
            std::fs::remove_file(&path).ok();
            assert!(err.to_string().contains(named), "{named}: {err}");
        }
    }

    /// `spec/fixed-annuity` D-7, REQ-303: the fixed annuity's columns, the
    /// locked rate and the guarantee's end stated together or not at all.
    #[test]
    fn fixed_annuity_columns() {
        let header = "policy_id,product_id,issue_age,gender,risk_class,face_amount,\
                      fa_locked_rate,fa_guarantee_end,nonforfeiture_rate,admin_mgsv,admin_csv";
        let path = write_temp(
            "fa",
            &format!(
                "{header}\n\
                 1,MYGA,60,M,NS,0,0.0445,2028-06-01,0.028,90000.5,101000\n\
                 2,MYGA,60,M,NS,0,,,,,\n\
                 3,MYGA,60,M,NS,0,,,,88000,\n"
            ),
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let f = contracts[0]
            .fixed_annuity
            .clone()
            .expect("FA columns stated");
        assert_eq!(
            f.locked,
            Some((0.0445, chrono::NaiveDate::from_ymd_opt(2028, 6, 1).unwrap()))
        );
        assert_eq!(f.nonforfeiture_rate, Some(0.028));
        assert_eq!((f.admin_mgsv, f.admin_csv), (Some(90000.5), Some(101000.0)));
        assert_eq!(contracts[1].fixed_annuity, None, "nothing stated");
        let check_only = contracts[2].fixed_annuity.clone().unwrap();
        assert_eq!(
            (check_only.locked, check_only.admin_mgsv),
            (None, Some(88000.0))
        );

        for (row, named) in [
            ("4,MYGA,60,M,NS,0,0.0445,,,,", "state both or neither"),
            ("5,MYGA,60,M,NS,0,,2028-06-01,,,", "state both or neither"),
            ("6,MYGA,60,M,NS,0,0.0445,06/01/2028,,,", "fa_guarantee_end"),
        ] {
            let path = write_temp("fa-bad", &format!("{header}\n{row}\n"));
            let err = load_contracts(&path).err().unwrap();
            std::fs::remove_file(&path).ok();
            assert!(err.to_string().contains(named), "{named}: {err}");
        }
    }

    #[test]
    fn resolve_audit_set_unions_contract_flag_with_config() {
        // PAF-003: contract flag ∪ policy_ids; flagged policy selected with no
        // AuditConfig at all.
        let contracts = vec![mk(1, true), mk(2, false), mk(3, false)];
        let set = resolve_audit_set(&contracts, None);
        assert_eq!(set.len(), 1);
        assert!(set.contains("1"));

        let cfg = rips::engine::AuditConfig {
            policy_ids: vec!["3".into()],
            sample_rate: 0.0,
            ..Default::default()
        };
        let set = resolve_audit_set(&contracts, Some(&cfg));
        assert!(set.contains("1"), "contract flag");
        assert!(set.contains("3"), "config policy_ids");
        assert!(!set.contains("2"));
    }

    #[test]
    fn decimal_to_f64_converts_without_string_roundtrip() {
        use std::str::FromStr;
        for s in ["0", "0.00", "45.50", "100000.00", "1234567.89", "-250.75"] {
            let dec = rust_decimal::Decimal::from_str(s).unwrap();
            let got = decimal_to_f64("test_field", 42, dec).unwrap();
            let expected: f64 = s.parse().unwrap();
            assert!((got - expected).abs() < 1e-12, "s={s}: got {got}");
        }
        assert_eq!(opt_decimal_to_f64("opt", 42, None).unwrap(), None);
    }

    #[test]
    fn database_source_rejects_iswl_par_wl_and_fixed_annuity_products() {
        let classify = |pid: &str| match pid {
            "ISWL_STD" => Some("iswl"),
            "PAR_WL_STD" => Some("par_wl"),
            "MYGA_5Y" => Some("fixed_annuity"),
            _ => None,
        };

        let make = |policy_id: u64, product_id: &str| {
            let mut c = mk(policy_id, false);
            c.product_id = product_id.to_string();
            c
        };

        // Supported product families pass on database source.
        assert!(
            validate_database_contract_products(
                "database",
                &[make(1, "UL_STD"), make(2, "VA_STD"), make(3, "TERM_20")],
                classify,
            )
            .is_ok()
        );

        // Unsupported DB families fail fast with kind, product_id, and policy_id.
        for (pid, kind) in [
            ("ISWL_STD", "iswl"),
            ("PAR_WL_STD", "par_wl"),
            ("MYGA_5Y", "fixed_annuity"),
        ] {
            let err = validate_database_contract_products("database", &[make(99, pid)], classify)
                .unwrap_err()
                .to_string();
            assert!(
                err.to_string().contains(pid),
                "missing product_id '{pid}' in: {err}"
            );
            assert!(
                err.to_string().contains(kind),
                "missing kind '{kind}' in: {err}"
            );
            assert!(
                err.to_string().contains("99"),
                "missing policy_id in: {err}"
            );
        }

        // CSV source allows all product families.
        assert!(
            validate_database_contract_products(
                "csv",
                &[
                    make(1, "ISWL_STD"),
                    make(2, "PAR_WL_STD"),
                    make(3, "MYGA_5Y")
                ],
                classify,
            )
            .is_ok()
        );
    }

    #[test]
    fn csv_loader_preserves_split_comma_crlf_and_reordered_columns() {
        let path = write_temp(
            "crlf-split",
            " face_amount , gender , policy_id , risk_class , issue_age , product_id , annual_premium \r\n\
             \r\n\
              250000.5 , F , 101 , NS , 42 , ul_standard , \r\n\
              500000 , M , 102 , S , 55 , ul_standard , 3600.25 \r\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(contracts.len(), 2);
        assert_eq!(contracts[0].policy_id, 101);
        assert_eq!(contracts[0].gender, "F");
        assert_eq!(contracts[0].face_amount, 250_000.5);
        assert_eq!(contracts[0].annual_premium, 0.0);
        assert_eq!(contracts[1].policy_id, 102);
        assert_eq!(contracts[1].annual_premium, 3_600.25);
    }

    #[test]
    fn aggregate_db_separate_account_buckets_normalizes_and_validates() {
        use flexible_engine::AssetClass;

        let map = aggregate_db_separate_account_buckets(vec![
            (10, "Equity", 40_000.0),
            (10, "Equity", 20_000.0),
            (10, "InternationalEquity", 20_000.0),
            (10, "FixedIncome", 15_000.0),
            (10, "MoneyMarket", 5_000.0),
            (20, "Equity", 0.0),
        ])
        .unwrap();

        assert_eq!(map.len(), 1, "zero-total policy is omitted");
        let (total, weights) = &map[&10];
        assert!((total - 100_000.0).abs() < 1e-9);
        assert!((weights[&AssetClass::Equity] - 0.60).abs() < 1e-9);
        assert!((weights[&AssetClass::InternationalEquity] - 0.20).abs() < 1e-9);
        assert!((weights[&AssetClass::FixedIncome] - 0.15).abs() < 1e-9);
        assert!((weights[&AssetClass::MoneyMarket] - 0.05).abs() < 1e-9);

        let err = aggregate_db_separate_account_buckets(vec![(1, "BogusFund", 100.0)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("BogusFund"), "unexpected error: {err}");

        let neg = aggregate_db_separate_account_buckets(vec![(1, "Equity", -50.0)])
            .unwrap_err()
            .to_string();
        assert!(
            neg.contains("invalid SeparateAccount balance"),
            "err: {neg}"
        );
    }

    #[test]
    fn csv_loader_parses_optional_va_rider_columns() {
        let path = write_temp(
            "va-riders",
            "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date,\
             va_maturity_date,va_gmdb_base,va_gmwb_base,va_gmwb_balance,va_rollup_rate,va_wb_rate\n\
             501,VAMC_WBRU,45,F,NS,0,100000,2008-06-01,2028-06-01,0,120000,85000,0.05,0.05\n\
             502,VAMC_DBRP,50,M,NS,0,90000,2010-01-01,,,,,,\n",
        );
        let contracts = load_contracts(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(contracts.len(), 2);
        let d = contracts[0].va_inforce.expect("VA detail parsed");
        assert_eq!(
            d.maturity_date,
            Some(chrono::NaiveDate::from_ymd_opt(2028, 6, 1).unwrap())
        );
        assert_eq!(d.gmwb_base, 120_000.0);
        assert_eq!(d.gmwb_balance, Some(85_000.0));
        assert_eq!(d.rollup_rate, Some(0.05));
        assert_eq!(d.gmwb_withdrawal_rate, Some(0.05));
        assert!(contracts[1].va_inforce.is_none(), "all-blank row is None");
    }

    #[test]
    fn require_non_empty_db_field_rejects_null_and_blank_values() {
        assert_eq!(
            require_non_empty_db_field("gender", 7, Some(" F ".to_string())).unwrap(),
            "F"
        );
        let null_err = require_non_empty_db_field("product_id", 7, None)
            .unwrap_err()
            .to_string();
        assert!(
            null_err.contains("policy 7") && null_err.contains("product_id"),
            "unexpected error: {null_err}"
        );
        let blank_err = require_non_empty_db_field("risk_class", 9, Some("   ".to_string()))
            .unwrap_err()
            .to_string();
        assert!(
            blank_err.contains("policy 9") && blank_err.contains("risk_class"),
            "unexpected error: {blank_err}"
        );
    }

    #[test]
    fn incremental_bucket_accumulator_matches_batch_aggregation() {
        let rows = vec![
            (10, "Equity", 40_000.0),
            (10, "Equity", 20_000.0),
            (10, "FixedIncome", 40_000.0),
            (11, "MoneyMarket", 15_000.0),
        ];
        let mut acc = SeparateAccountBucketAccumulator::default();
        for &(pid, bucket, bal) in &rows[..2] {
            acc.add_row(pid, bucket, bal).unwrap();
        }
        for &(pid, bucket, bal) in &rows[2..] {
            acc.add_row(pid, bucket, bal).unwrap();
        }
        assert_eq!(
            acc.finish(),
            aggregate_db_separate_account_buckets(rows).unwrap()
        );
    }

    #[test]
    fn contract_snapshot_v1_round_trips_all_fields_losslessly() {
        use actuarial_math::policy_month::dividend::DividendComponents;
        use actuarial_math::policy_month::par_wl::{DividendYear, Election};
        use actuarial_math::scenario::AssetClass;
        use chrono::NaiveDate;

        let mut p2 = test_contract(2, "iul_accumulation");
        p2.gender = "F".into();
        p2.risk_class = "PF".into();
        p2.issue_age = 40;
        p2.face_amount = 500_000.0;
        p2.annual_premium = 6_000.0;
        p2.premium_mode = Some(12);
        p2.issue_date = "2020-06-15".into();
        p2.loan_balance = 5_000.0;
        p2.audit = true;
        p2.db_option = Some(DeathBenefitOption::IncreasingB);
        p2.minimum_monthly_premium = Some(0.0);
        p2.fund_value = -125.25;
        p2.premium_offset = true;
        p2.par_wl = Some(ParWlInforce {
            election: Election {
                cash: 0.25,
                premium_reduction: 0.25,
                accumulate: 0.25,
                pua: 0.15,
                oyt: 0.10,
            },
            pua_face: 10_000.0,
            div_accumulation: 1_234.5,
            div_pr_deposit: 50.0,
            oyt_amount: 5_000.0,
            declared: Some(DividendYear {
                base: DividendComponents {
                    interest: 0.01,
                    mortality: 0.002,
                    expense: -0.001,
                },
                pua: DividendComponents {
                    interest: 0.008,
                    mortality: 0.001,
                    expense: 0.0,
                },
                pua_face: 10_000.0,
            }),
        });
        p2.loan_accrued_interest = 125.5;
        p2.loan_rate = Some(0.0);
        p2.loaned_fund_spread = Some(0.015);
        p2.fixed_annuity = Some(FixedAnnuityInforce {
            locked: Some((0.045, NaiveDate::from_ymd_opt(2028, 6, 15).unwrap())),
            nonforfeiture_rate: Some(0.01),
            admin_mgsv: Some(90_000.0),
            admin_csv: Some(0.0),
        });
        p2.va_inforce = Some(VaInforceDetail {
            contract_value: 100_000.0,
            gmdb_base: 105_000.0,
            gmwb_base: 102_000.0,
            gmab_base: 95_000.0,
            maturity_date: Some(NaiveDate::from_ymd_opt(2035, 1, 1).unwrap()),
            gmmb_base: 98_000.0,
            gmib_base: 110_000.0,
            gmwb_balance: Some(0.0),
            gmwb_withdrawal_rate: Some(0.05),
            rollup_rate: Some(0.04),
            cumulative_withdrawals: 2_500.0,
        });
        p2.rila_inforce = Some(RilaInforceDetail {
            term_start_level: Some(4_200.0),
            current_index_level: Some(4_550.0),
            term_start_mvr: Some(0.0),
        });
        p2.inforce = Some(0.0);

        let mut p1 = test_contract(1, "ul_standard");
        p1.face_amount = 250_000.0;
        p1.annual_premium = 2_400.0;
        p1.va_inforce = Some(VaInforceDetail::default());

        let contracts = vec![p2, p1];
        let mut vul_map = crate::alm_setup::VulAllocMap::new();
        vul_map.insert(
            2,
            (
                100_000.0,
                std::collections::HashMap::from([
                    (AssetClass::Equity, 0.6),
                    (AssetClass::FixedIncome, 0.4),
                ]),
            ),
        );

        let bytes = serialize_contract_snapshot_v1(&contracts, Some(&vul_map))
            .expect("serialize snapshot v1");
        let raw_json: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json");
        assert_eq!(raw_json["format_version"], CONTRACT_SNAPSHOT_FORMAT_VERSION);
        assert_eq!(raw_json["contracts"][0]["policy_id"], 1);
        assert!(raw_json["contracts"][0]["minimum_monthly_premium"].is_null());
        assert_eq!(raw_json["contracts"][1]["minimum_monthly_premium"], 0.0);
        assert!(raw_json["contracts"][0]["va_inforce"]["gmwb_balance"].is_null());
        assert_eq!(raw_json["contracts"][1]["va_inforce"]["gmwb_balance"], 0.0);

        let (loaded, loaded_vul) =
            load_contract_snapshot_from_bytes(Path::new("snapshots/contracts.v1.json"), &bytes)
                .expect("load snapshot v1");
        let mut expected = contracts;
        expected.sort_by_key(|c| c.policy_id);
        assert_eq!(loaded, expected);
        assert_eq!(loaded_vul, Some(vul_map));
    }

    #[test]
    fn contract_snapshot_v1_rejects_unknown_version_unknown_field_and_invalid_values() {
        let base = test_contract(1, "ul_standard");
        let valid_bytes = serialize_contract_snapshot_v1(std::slice::from_ref(&base), None)
            .expect("serialize valid");

        let mut bad_ver: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
        bad_ver["format_version"] = serde_json::json!("v99");
        let err = load_contract_snapshot_from_bytes(
            Path::new("snap.json"),
            &serde_json::to_vec(&bad_ver).unwrap(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unsupported contract snapshot format_version"));

        let mut bad_field: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
        bad_field["contracts"][0]["unexpected_col"] = serde_json::json!(123);
        assert!(
            load_contract_snapshot_from_bytes(
                Path::new("snap.json"),
                &serde_json::to_vec(&bad_field).unwrap(),
            )
            .is_err()
        );

        for inf in [None, Some(0.0), Some(0.5), Some(1.0)] {
            let mut c = base.clone();
            c.inforce = inf;
            let b = serialize_contract_snapshot_v1(&[c.clone()], None).unwrap();
            let (l, _) = load_contract_snapshot_from_bytes(Path::new("snap.json"), &b).unwrap();
            assert_eq!(l[0].inforce, inf);
        }
        for bad in [-1.0, -0.0001, 1.0001, 2.0] {
            let mut j: serde_json::Value = serde_json::from_slice(&valid_bytes).unwrap();
            j["contracts"][0]["inforce"] = serde_json::json!(bad);
            let e = load_contract_snapshot_from_bytes(
                Path::new("snap.json"),
                &serde_json::to_vec(&j).unwrap(),
            )
            .unwrap_err()
            .to_string();
            assert!(e.contains("bad inforce"), "expected bad inforce: {e}");
        }
        for bad in [f64::NAN, 2.0] {
            let mut c = base.clone();
            c.inforce = Some(bad);
            assert!(serialize_contract_snapshot_v1(&[c], None).is_err());
        }
        let mut nan_contract = base;
        nan_contract.loan_accrued_interest = f64::NAN;
        assert!(serialize_contract_snapshot_v1(&[nan_contract], None).is_err());

        use actuarial_math::scenario::AssetClass::Equity;
        for (tv, ws) in [
            (-1.0, vec![(Equity, 1.0)]),
            (100.0, vec![]),
            (100.0, vec![(Equity, 2.0)]),
        ] {
            let bad_vul =
                crate::alm_setup::VulAllocMap::from([(1, (tv, ws.into_iter().collect()))]);
            assert!(serialize_contract_snapshot_v1(&[], Some(&bad_vul)).is_err());
        }
    }
}
