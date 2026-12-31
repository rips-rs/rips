//! Asset holdings loader for initializing ALM portfolios from investment data.
//!
//! Parses CSV exports from investment accounting systems (Schedule D, N-PORT,
//! or custom formats) into `HoldingRecord`s, then converts them into
//! `AssetPortfolio` + `Vec<BondHolding>` for the ALM engine.
//!
//! # CSV format
//!
//! Required columns (case-insensitive, order-independent):
//!
//! ```csv
//! cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest
//! ```
//!
//! Optional columns for analytics:
//! `book_yield,effective_duration,spread_duration,oas,wal_months,call_date,call_price,ytw,ytm`
//!
//! Maturity and call dates accept `YYYY-MM-DD` or `DD-MMM-YYYY` (e.g., `01-AUG-2047`).
//!
//! # Asset class mapping
//!
//! The `asset_class` column should contain one of the standard categories used
//! by `CreditSpreadTable`. The loader normalizes common Schedule D line
//! descriptions and asset class names to a canonical set.

use std::collections::HashMap;
use std::path::Path;

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

use super::bond_portfolio::BondHolding;
use super::mbs::{DefaultModel, MbsHolding};
use super::swap::{FloatingRateIndex, IrsHolding, SwapDirection};
use super::types::AssetPortfolio;

// ── Helpers ─────────────────────────────────────────────────────

/// Pick a stable identifier for a holding. Prefers the CSV `cusip`
/// column; falls back to `{asset_class}-{description}` when missing
/// so that every loaded holding has a non-empty id that can match
/// against `AuditConfig.holding_ids`.
fn holding_id_for(h: &HoldingRecord) -> String {
    let raw = h.cusip.trim();
    if !raw.is_empty() {
        return raw.to_string();
    }
    let desc = h.description.trim();
    let class = h.asset_class.spread_key();
    if desc.is_empty() {
        class.to_string()
    } else {
        format!("{}-{}", class, desc)
    }
}

// ── Holding Record ──────────────────────────────────────────────

/// A single investment holding with full detail from the source system.
///
/// Carries both the fields needed for ALM projection (par, coupon, maturity,
/// rating) and analytics fields (duration, OAS, spread duration) for
/// downstream analysis. Optional fields are `None` when not provided.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldingRecord {
    // ── Identification ──
    /// CUSIP, CINS, PPN, or other security identifier.
    pub cusip: String,
    /// Human-readable description (issuer + issue).
    pub description: String,

    // ── Classification ──
    /// Asset class for spread lookup and Schedule D categorization.
    /// Normalized to canonical values by the loader.
    pub asset_class: AssetClass,
    /// NAIC designation (1-6). Stored as the numeric designation only.
    pub naic_designation: u8,
    /// NAIC designation modifier (A-G), if applicable.
    pub naic_modifier: Option<String>,

    // ── Cash flow projection fields ──
    /// Par/face value (adjusted for paydowns on ABS/MBS).
    pub par_value: f64,
    /// Annual stated coupon rate (e.g., 0.045 = 4.5%).
    pub coupon_rate: f64,
    /// Stated contractual maturity date.
    pub maturity_date: NaiveDate,

    // ── Valuation ──
    /// Statutory book/adjusted carrying value.
    pub book_value: f64,
    /// Fair (market) value.
    pub fair_value: f64,
    /// Accrued interest as of the holdings date.
    pub accrued_interest: f64,

    // ── Analytics (optional) ──
    /// Book yield (statutory, effective yield for BACV amortization).
    pub book_yield: Option<f64>,
    /// Yield to worst.
    pub ytw: Option<f64>,
    /// Yield to maturity.
    pub ytm: Option<f64>,
    /// Option-adjusted spread (bps stored as decimal, e.g., 0.0065 = 65bps).
    pub oas: Option<f64>,
    /// Effective (option-adjusted) duration.
    pub effective_duration: Option<f64>,
    /// Spread duration.
    pub spread_duration: Option<f64>,
    /// Effective convexity.
    pub effective_convexity: Option<f64>,
    /// Weighted average life in months (for ABS/MBS, replaces maturity for cash flow purposes).
    pub wal_months: Option<u32>,

    // ── Optionality (optional) ──
    /// First call date, if callable.
    pub call_date: Option<NaiveDate>,
    /// Call price (as % of par, e.g., 100.0 = at par).
    pub call_price: Option<f64>,

    // ── Swap-specific (optional) ──
    /// Swap direction: "PayFixed" or "ReceiveFixed".
    pub swap_direction: Option<String>,
    /// Floating leg spread over the index (annualized).
    pub swap_floating_spread: Option<f64>,
    /// Floating rate reset frequency in months (e.g., 3 = quarterly).
    pub swap_reset_months: Option<u32>,
}

/// Canonical asset class categories for spread lookup and reporting.
///
/// Maps to Schedule D reporting lines and `CreditSpreadTable` asset_class keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AssetClass {
    /// U.S. Government obligations (Treasuries, agencies).
    UsGovernment,
    /// Corporate bonds (investment grade and high yield).
    Corporate,
    /// Municipal bonds (general obligation and revenue).
    Municipal,
    /// Agency residential mortgage-backed securities.
    AgencyRmbs,
    /// Agency commercial mortgage-backed securities.
    AgencyCmbs,
    /// Non-agency RMBS.
    NonAgencyRmbs,
    /// Non-agency CMBS.
    NonAgencyCmbs,
    /// Collateralized loan obligations.
    Clo,
    /// Asset-backed securities (auto, credit card, student loan, etc.).
    Abs,
    /// Bank loans (leveraged loans, direct lending).
    BankLoan,
    /// Certificates of deposit.
    CertificateOfDeposit,
    /// Interest rate swap.
    InterestRateSwap,
    /// Other/unclassified.
    Other(String),
}

impl AssetClass {
    /// Whether this asset class should be modeled as an MBS with
    /// prepayment and (optionally) default mechanics.
    pub fn is_mbs(&self) -> bool {
        matches!(
            self,
            Self::AgencyRmbs | Self::AgencyCmbs | Self::NonAgencyRmbs | Self::NonAgencyCmbs
        )
    }

    /// Whether this is an interest rate swap.
    pub fn is_swap(&self) -> bool {
        matches!(self, Self::InterestRateSwap)
    }

    /// Whether this is an agency-guaranteed MBS (no credit risk).
    pub fn is_agency(&self) -> bool {
        matches!(self, Self::AgencyRmbs | Self::AgencyCmbs)
    }

    /// String key for `CreditSpreadTable` lookup.
    pub fn spread_key(&self) -> &str {
        match self {
            Self::UsGovernment => "USGovt",
            Self::Corporate => "Corporate",
            Self::Municipal => "Muni",
            Self::AgencyRmbs => "AgencyRMBS",
            Self::AgencyCmbs => "AgencyCMBS",
            Self::NonAgencyRmbs => "NonAgencyRMBS",
            Self::NonAgencyCmbs => "NonAgencyCMBS",
            Self::Clo => "CLO",
            Self::Abs => "ABS",
            Self::BankLoan => "BankLoan",
            Self::CertificateOfDeposit => "CD",
            Self::InterestRateSwap => "IRS",
            Self::Other(s) => s.as_str(),
        }
    }

    /// Parse from a string, normalizing common naming conventions.
    pub fn parse(s: &str) -> Self {
        let normalized = s.trim().to_uppercase();
        let n = normalized.as_str();

        // Exact or close matches
        if n.contains("U.S. GOVERNMENT")
            || n.contains("US GOVERNMENT")
            || n.contains("TREASURY")
            || n == "USGOVT"
        {
            return Self::UsGovernment;
        }
        if n == "CORPORATE" || n.contains("CORP BOND") || n.contains("CORPORATE BOND") {
            return Self::Corporate;
        }
        if n == "MUNICIPAL" || n == "MUNI" || n.contains("MUNICIPAL BOND") || n == "MUN" {
            return Self::Municipal;
        }
        // Non-agency must be checked BEFORE agency (both contain "AGENCY")
        if n.contains("NON-AGENCY") && n.contains("RMBS")
            || n.contains("NONAGENCYRMBS")
            || n.contains("NON-AGENCY RESIDENTIAL")
        {
            return Self::NonAgencyRmbs;
        }
        if n.contains("NON-AGENCY") && n.contains("CMBS")
            || n.contains("NONAGENCYCMBS")
            || n.contains("NON-AGENCY COMMERCIAL")
        {
            return Self::NonAgencyCmbs;
        }
        if (n.contains("AGENCY") && n.contains("RMBS"))
            || n.contains("AGENCYRMBS")
            || n.contains("AGENCY RESIDENTIAL MORTGAGE")
        {
            return Self::AgencyRmbs;
        }
        if (n.contains("AGENCY") && n.contains("CMBS"))
            || n.contains("AGENCYCMBS")
            || n.contains("AGENCY COMMERCIAL MORTGAGE")
        {
            return Self::AgencyCmbs;
        }
        if n == "CLO" || n.contains("COLLATERALIZED LOAN") {
            return Self::Clo;
        }
        if n == "ABS" || n.contains("ASSET-BACKED") || n.contains("ASSET BACKED") {
            return Self::Abs;
        }
        if n.contains("BANK LOAN") || n.contains("LEVERAGED LOAN") {
            return Self::BankLoan;
        }
        if n.contains("CERTIFICATE") && n.contains("DEPOSIT") || n == "CD" {
            return Self::CertificateOfDeposit;
        }
        if n == "IRS" || n == "SWAP" || n.contains("INTEREST RATE SWAP") || n.contains("IR SWAP") {
            return Self::InterestRateSwap;
        }
        // MBS without agency qualifier — check for general MBS/RMBS/CMBS
        if n == "RMBS" {
            return Self::NonAgencyRmbs;
        }
        if n == "CMBS" {
            return Self::NonAgencyCmbs;
        }
        if n == "MBS" {
            return Self::AgencyRmbs; // default MBS to agency
        }

        Self::Other(s.trim().to_string())
    }
}

impl std::fmt::Display for AssetClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.spread_key())
    }
}

// ── Holdings File ───────────────────────────────────────────────

/// Parsed holdings file with metadata.
#[derive(Debug, Clone)]
pub struct HoldingsFile {
    /// All holdings records.
    pub holdings: Vec<HoldingRecord>,
    /// As-of date for the holdings (from file or caller).
    pub as_of_date: NaiveDate,
    /// Non-fatal load warnings (e.g., holdings already matured on or before `as_of_date`).
    pub warnings: Vec<String>,
}

/// Summary statistics for a loaded holdings file.
#[derive(Debug, Clone, Serialize)]
pub struct HoldingsSummary {
    pub total_holdings: usize,
    pub total_par: f64,
    pub total_book_value: f64,
    pub total_fair_value: f64,
    pub total_accrued_interest: f64,
    pub by_asset_class: Vec<(String, usize, f64)>,
    pub by_naic: Vec<(u8, usize, f64)>,
}

impl HoldingsFile {
    /// Load holdings from a CSV file.
    ///
    /// Column names are matched case-insensitively. Common aliases are supported
    /// (e.g., "CUSIP Identification" → cusip, "Par Value" → par_value).
    pub fn from_csv(path: &Path, as_of_date: NaiveDate) -> Result<Self, String> {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("Cannot open holdings CSV {:?}: {}", path, e))?;
        Self::from_csv_bytes(&bytes, as_of_date)
    }

    /// Parse holdings directly from raw CSV bytes so replay capture can pin
    /// the exact bytes consumed (`#849`).
    pub fn from_csv_bytes(bytes: &[u8], as_of_date: NaiveDate) -> Result<Self, String> {
        let mut reader = csv::ReaderBuilder::new()
            .flexible(true)
            .trim(csv::Trim::All)
            .from_reader(bytes);

        let headers: Vec<String> = reader
            .headers()
            .map_err(|e| format!("Cannot read CSV headers: {}", e))?
            .iter()
            .map(|h| h.to_string())
            .collect();

        let col_map = ColumnMap::build(&headers)?;
        let mut holdings = Vec::new();
        let mut warnings = Vec::new();

        for (i, result) in reader.records().enumerate() {
            let row_num = i + 2;
            let record = result.map_err(|e| format!("CSV row {row_num}: {e}"))?;
            match col_map.parse_record(&record, as_of_date, row_num, &mut warnings) {
                Ok(holding) => holdings.push(holding),
                Err(e) => {
                    return Err(format!("Row {row_num}: {e}"));
                }
            }
        }

        if holdings.is_empty() {
            return Err("No holdings found in CSV".to_string());
        }

        Ok(Self {
            holdings,
            as_of_date,
            warnings,
        })
    }

    /// Summary statistics.
    pub fn summary(&self) -> HoldingsSummary {
        let mut by_class: HashMap<String, (usize, f64)> = HashMap::new();
        let mut by_naic: HashMap<u8, (usize, f64)> = HashMap::new();

        for h in &self.holdings {
            let key = h.asset_class.spread_key().to_string();
            let entry = by_class.entry(key).or_default();
            entry.0 += 1;
            entry.1 += h.par_value;

            let entry = by_naic.entry(h.naic_designation).or_default();
            entry.0 += 1;
            entry.1 += h.par_value;
        }

        let mut by_asset_class: Vec<_> = by_class
            .into_iter()
            .map(|(k, (count, par))| (k, count, par))
            .collect();
        by_asset_class.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap());

        let mut by_naic_vec: Vec<_> = by_naic
            .into_iter()
            .map(|(k, (count, par))| (k, count, par))
            .collect();
        by_naic_vec.sort_by_key(|(k, _, _)| *k);

        HoldingsSummary {
            total_holdings: self.holdings.len(),
            total_par: self.holdings.iter().map(|h| h.par_value).sum(),
            total_book_value: self.holdings.iter().map(|h| h.book_value).sum(),
            total_fair_value: self.holdings.iter().map(|h| h.fair_value).sum(),
            total_accrued_interest: self.holdings.iter().map(|h| h.accrued_interest).sum(),
            by_asset_class,
            by_naic: by_naic_vec,
        }
    }

    /// Convert holdings into an ALM `AssetPortfolio`.
    ///
    /// Holdings are classified by asset class:
    /// - **MBS-type** (agency/non-agency RMBS, CMBS) → `MbsHolding` with
    ///   PSA prepayment and (for non-agency) default/loss models
    /// - **All others** (corporates, governments, munis, CLO tranches, ABS) → `BondHolding`
    /// - **Matured** → cash
    ///
    /// Accrued interest is added to the cash position.
    pub fn to_portfolio(&self) -> AssetPortfolio {
        let mut bonds = Vec::new();
        let mut mbs = Vec::new();
        let mut swaps = Vec::new();
        let mut cash = 0.0;
        let mut total_book = 0.0;
        let mut total_fair = 0.0;

        for h in &self.holdings {
            let remaining_months = months_between(self.as_of_date, h.maturity_date);

            if h.asset_class.is_swap() {
                if let Some(swap) = self.build_swap_holding(h, remaining_months) {
                    // Swaps: MTM goes to fair value but no book value impact at inception
                    total_fair += h.fair_value;
                    swaps.push(swap);
                }
                continue;
            }

            if remaining_months == 0 {
                cash += h.par_value;
                total_book += h.par_value;
                total_fair += h.par_value;
                continue;
            }

            if h.asset_class.is_mbs() {
                mbs.push(self.build_mbs_holding(h, remaining_months));
            } else {
                let effective_months = h.wal_months.unwrap_or(remaining_months);
                bonds.push(BondHolding {
                    holding_id: holding_id_for(h),
                    par_value: h.par_value,
                    coupon_rate: h.coupon_rate,
                    remaining_months: effective_months,
                    purchase_yield: h.book_yield.unwrap_or(h.coupon_rate),
                    rating: h.naic_designation.to_string(),
                    asset_class: h.asset_class.spread_key().to_string(),
                    // Loaded holdings predate the R2 purchase bookkeeping;
                    // zeros keep legacy valuation/earned-rate arithmetic.
                    purchase_spread: 0.0,
                    purchase_month: 0,
                    default_charge: 0.0,
                    expense_charge: 0.0,
                    reset_interval_months: None,
                    pik_fraction: 0.0,
                    pik_rate_trigger: None,
                });
            }

            total_book += h.book_value;
            total_fair += h.fair_value;
        }

        let total_accrued: f64 = self.holdings.iter().map(|h| h.accrued_interest).sum();
        cash += total_accrued;
        total_book += total_accrued;
        total_fair += total_accrued;

        AssetPortfolio {
            cash,
            book_value: total_book,
            market_value: total_fair,
            bonds,
            mbs,
            swaps,
            policy_loans: 0.0,
            spread_baseline: None,
            phny_events: Vec::new(),
            sale_events: Vec::new(),
            liquidation_shortfalls: Vec::new(),
            liability_duration: None,
            liability_key_rate: None,
            krd_opt_events: Vec::new(),
            allocation_source: None,
            dynamic_events: Vec::new(),
            liability_account_value: 0.0,
            summary: None,
            hedge_book: None,
        }
    }

    /// Build an `MbsHolding` from a holding record with appropriate
    /// prepayment and default models based on asset class and rating.
    fn build_mbs_holding(&self, h: &HoldingRecord, remaining_months: u32) -> MbsHolding {
        // Estimate original WAM: remaining + age based on how much has paid down
        // If we don't know, assume 30-year original for RMBS, 10-year for CMBS
        let original_wam = match h.asset_class {
            AssetClass::AgencyCmbs | AssetClass::NonAgencyCmbs => 120, // 10-year
            _ => 360,                                                  // 30-year
        };

        let mut holding = MbsHolding::new(
            h.par_value, // approximate original as current (conservative)
            h.par_value,
            h.coupon_rate,
            original_wam,
            remaining_months,
            &h.naic_designation.to_string(),
            h.asset_class.spread_key(),
        )
        .with_holding_id(holding_id_for(h));

        if let Some(by) = h.book_yield {
            holding = holding.with_book_yield(by);
        }

        // WAL override for prepayment speed calibration
        if let Some(wal) = h.wal_months {
            // Calibrate PSA speed: if WAL is shorter than expected for
            // the remaining term, prepayments are faster
            let base_wal_months = remaining_months as f64 * 0.6; // rough no-prepay WAL
            if base_wal_months > 0.0 {
                let speed_ratio = base_wal_months / wal as f64;
                holding.prepayment_model.psa_speed = (speed_ratio * 100.0).clamp(50.0, 500.0);
            }
        }

        // Default model: agency = none, non-agency = based on NAIC rating
        if !h.asset_class.is_agency() {
            let default_model = match h.naic_designation {
                1 => DefaultModel {
                    base_cdr: 0.005,
                    loss_severity: 0.25,
                    ..Default::default()
                },
                2 => DefaultModel {
                    base_cdr: 0.015,
                    loss_severity: 0.35,
                    ..Default::default()
                },
                3 => DefaultModel::non_agency(0.03, 0.40),
                4 => DefaultModel::non_agency(0.06, 0.50),
                5 => DefaultModel {
                    base_cdr: 0.10,
                    loss_severity: 0.55,
                    recovery_lag_months: 18,
                    ..Default::default()
                },
                _ => DefaultModel::subprime(),
            };
            holding = holding.with_default_model(default_model);
        }

        holding
    }

    /// Build an `IrsHolding` from a holding record.
    /// Returns `None` if the swap direction is missing or unrecognized.
    fn build_swap_holding(&self, h: &HoldingRecord, remaining_months: u32) -> Option<IrsHolding> {
        let direction = match h.swap_direction.as_deref() {
            Some("PayFixed") | Some("pay_fixed") | Some("PAY_FIXED") | Some("Pay") => {
                SwapDirection::PayFixed
            }
            Some("ReceiveFixed")
            | Some("receive_fixed")
            | Some("RECEIVE_FIXED")
            | Some("Receive") => SwapDirection::ReceiveFixed,
            _ => return None, // can't build a swap without direction
        };

        let floating_spread = h.swap_floating_spread.unwrap_or(0.0);
        let reset_months = h.swap_reset_months.unwrap_or(3);

        let mut swap = IrsHolding::new(
            h.par_value,   // notional
            h.coupon_rate, // fixed rate
            direction,
            remaining_months,
            &h.description,
        )
        .with_holding_id(holding_id_for(h))
        .with_floating_index(FloatingRateIndex {
            tenor_months: reset_months,
            spread: floating_spread,
            reset_frequency_months: reset_months,
        });

        // If fair_value is non-zero, use it to infer the current floating rate
        // (positive MTM for pay-fixed means floating > fixed)
        if h.fair_value.abs() > 1.0 && h.par_value > 0.0 {
            // Approximate current floating rate from MTM:
            // MTM ≈ (floating - fixed) × notional × remaining_years / 2
            // This is rough — the real floating rate will be reset from the curve
            let remaining_years = remaining_months as f64 / 12.0;
            if remaining_years > 0.0 {
                let implied_diff = h.fair_value * 2.0 / (h.par_value * remaining_years);
                let floating = match direction {
                    SwapDirection::PayFixed => h.coupon_rate + implied_diff,
                    SwapDirection::ReceiveFixed => h.coupon_rate - implied_diff,
                };
                swap = swap.with_initial_floating_rate(floating.max(0.0));
            }
        }

        Some(swap)
    }
}

/// Compute months between two dates (0 if to_date <= from_date).
fn months_between(from: NaiveDate, to: NaiveDate) -> u32 {
    if to <= from {
        return 0;
    }
    let years = to.year() - from.year();
    let months = to.month() as i32 - from.month() as i32;
    let total = years * 12 + months;
    total.max(0) as u32
}

// ── Column Mapping ──────────────────────────────────────────────

/// Maps CSV column positions to HoldingRecord fields.
/// Supports common aliases for each field.
struct ColumnMap {
    cusip: usize,
    description: usize,
    asset_class: usize,
    naic_designation: usize,
    naic_modifier: Option<usize>,
    par_value: usize,
    coupon_rate: usize,
    maturity_date: usize,
    book_value: usize,
    fair_value: usize,
    accrued_interest: usize,
    // Optional analytics
    book_yield: Option<usize>,
    ytw: Option<usize>,
    ytm: Option<usize>,
    oas: Option<usize>,
    effective_duration: Option<usize>,
    spread_duration: Option<usize>,
    effective_convexity: Option<usize>,
    wal_months: Option<usize>,
    call_date: Option<usize>,
    call_price: Option<usize>,
    // Swap-specific
    swap_direction: Option<usize>,
    swap_floating_spread: Option<usize>,
    swap_reset_months: Option<usize>,
}

impl ColumnMap {
    fn build(headers: &[String]) -> Result<Self, String> {
        let idx = |aliases: &[&str]| -> Option<usize> {
            headers.iter().position(|h| {
                let normalized = h.trim().to_uppercase().replace([' ', '_', '-'], "");
                aliases
                    .iter()
                    .any(|a| a.to_uppercase().replace([' ', '_', '-'], "") == normalized)
            })
        };

        let require = |aliases: &[&str], name: &str| -> Result<usize, String> {
            idx(aliases)
                .ok_or_else(|| format!("Required column '{}' not found in CSV headers", name))
        };

        Ok(Self {
            cusip: require(&["cusip", "cusip_identification", "cusip_id"], "cusip")?,
            description: require(
                &["description", "issuer_title", "sec_description"],
                "description",
            )?,
            asset_class: require(
                &[
                    "asset_class",
                    "asset_cat",
                    "asset_category",
                    "schedule_d_line",
                ],
                "asset_class",
            )?,
            naic_designation: require(
                &["naic_designation", "naic_rating", "naic_desig"],
                "naic_designation",
            )?,
            naic_modifier: idx(&["naic_modifier", "naic_designation_modifier"]),
            par_value: require(
                &["par_value", "par", "quantity", "face_value", "notional"],
                "par_value",
            )?,
            coupon_rate: require(
                &[
                    "coupon_rate",
                    "stated_rate_of_interest",
                    "coupon",
                    "annualized_rate",
                    "stated_rate",
                ],
                "coupon_rate",
            )?,
            maturity_date: require(
                &[
                    "maturity_date",
                    "stated_contractual_maturity_date",
                    "maturity",
                ],
                "maturity_date",
            )?,
            book_value: require(
                &[
                    "book_value",
                    "book_adjusted_carrying_value",
                    "bacv",
                    "actual_cost",
                ],
                "book_value",
            )?,
            fair_value: require(
                &[
                    "fair_value",
                    "market_value",
                    "fair_market_value",
                    "currency_value",
                ],
                "fair_value",
            )?,
            accrued_interest: require(
                &["accrued_interest", "interest_due_accrued"],
                "accrued_interest",
            )?,
            book_yield: idx(&["book_yield", "effective_rate_of_interest"]),
            ytw: idx(&["ytw", "yield_to_worst"]),
            ytm: idx(&["ytm", "yield_to_maturity"]),
            oas: idx(&["oas", "option_adjusted_spread"]),
            effective_duration: idx(&["effective_duration", "opt_adj_duration"]),
            spread_duration: idx(&["spread_duration"]),
            effective_convexity: idx(&["effective_convexity", "convexity"]),
            wal_months: idx(&["wal_months", "wal", "weighted_average_life"]),
            call_date: idx(&["call_date", "first_call_date"]),
            call_price: idx(&["call_price"]),
            swap_direction: idx(&["swap_direction", "direction"]),
            swap_floating_spread: idx(&["swap_floating_spread", "floating_spread"]),
            swap_reset_months: idx(&["swap_reset_months", "reset_frequency", "reset_months"]),
        })
    }

    fn parse_record(
        &self,
        record: &csv::StringRecord,
        as_of_date: NaiveDate,
        row_num: usize,
        warnings: &mut Vec<String>,
    ) -> Result<HoldingRecord, String> {
        let get = |idx: usize| -> &str { record.get(idx).unwrap_or("") };
        let get_opt = |idx: Option<usize>| -> Option<&str> {
            idx.and_then(|i| record.get(i))
                .filter(|s| !s.trim().is_empty())
        };

        let cusip = get(self.cusip).trim().to_string();
        let description = get(self.description).trim().to_string();
        let asset_class = AssetClass::parse(get(self.asset_class));

        let naic_raw = get(self.naic_designation).trim();
        let naic_designation = parse_naic_designation(naic_raw)?;
        let naic_modifier = get_opt(self.naic_modifier).map(|s| s.trim().to_string());

        let par_value = parse_f64(get(self.par_value), "par_value")?;
        let coupon_rate_raw = parse_f64(get(self.coupon_rate), "coupon_rate")?;
        // Normalize: if > 1.0, assume percentage (4.5 → 0.045)
        let coupon_rate = if coupon_rate_raw > 1.0 {
            coupon_rate_raw / 100.0
        } else {
            coupon_rate_raw
        };
        let maturity_date = parse_date(get(self.maturity_date), "maturity_date")?;

        let book_value = parse_f64(get(self.book_value), "book_value")?;
        let fair_value = parse_f64(get(self.fair_value), "fair_value")?;
        let accrued_raw = get(self.accrued_interest).trim();
        let accrued_interest = if accrued_raw.is_empty() {
            0.0
        } else {
            parse_f64(accrued_raw, "accrued_interest")?
        };

        let book_yield = parse_opt_f64(get_opt(self.book_yield), "book_yield")?.map(normalize_rate);
        let ytw = parse_opt_f64(get_opt(self.ytw), "ytw")?.map(normalize_rate);
        let ytm = parse_opt_f64(get_opt(self.ytm), "ytm")?.map(normalize_rate);
        let oas = parse_opt_f64(get_opt(self.oas), "oas")?;
        let effective_duration =
            parse_opt_f64(get_opt(self.effective_duration), "effective_duration")?;
        let spread_duration = parse_opt_f64(get_opt(self.spread_duration), "spread_duration")?;
        let effective_convexity =
            parse_opt_f64(get_opt(self.effective_convexity), "effective_convexity")?;

        let wal_months = match get_opt(self.wal_months) {
            None => None,
            Some(s) => {
                let trimmed = s.trim();
                // WAL might be in months (int) or years (non-negative finite float)
                if let Ok(months) = trimmed.parse::<u32>() {
                    Some(months)
                } else if let Ok(years) = trimmed.parse::<f64>()
                    && years.is_finite()
                    && years >= 0.0
                {
                    Some((years * 12.0).round() as u32)
                } else {
                    return Err(format!(
                        "Cannot parse '{}' as non-negative number for 'wal_months'",
                        trimmed
                    ));
                }
            }
        };

        let call_date = match get_opt(self.call_date) {
            None => None,
            Some(s) => Some(parse_date(s, "call_date")?),
        };
        let call_price = parse_opt_f64(get_opt(self.call_price), "call_price")?;

        // Swap-specific fields
        let swap_direction = get_opt(self.swap_direction).map(|s| s.trim().to_string());
        let swap_floating_spread =
            parse_opt_f64(get_opt(self.swap_floating_spread), "swap_floating_spread")?;
        let swap_reset_months = match get_opt(self.swap_reset_months) {
            None => None,
            Some(s) => {
                let trimmed = s.trim();
                Some(trimmed.parse::<u32>().map_err(|e| {
                    format!(
                        "Cannot parse '{}' as integer for 'swap_reset_months': {}",
                        trimmed, e
                    )
                })?)
            }
        };

        // Warn when a holding has already matured on or before `as_of_date`
        // (converted to cash at par in `to_portfolio`).
        if months_between(as_of_date, maturity_date) == 0 {
            let msg = format!(
                "Row {row_num}: holding '{cusip}' matured on {maturity_date} (on or before as_of_date {as_of_date}); will be treated as cash at par"
            );
            tracing::warn!(
                row = row_num,
                cusip = %cusip,
                maturity_date = %maturity_date,
                as_of_date = %as_of_date,
                "{msg}"
            );
            warnings.push(msg);
        }

        Ok(HoldingRecord {
            cusip,
            description,
            asset_class,
            naic_designation,
            naic_modifier,
            par_value,
            coupon_rate,
            maturity_date,
            book_value,
            fair_value,
            accrued_interest,
            book_yield,
            ytw,
            ytm,
            oas,
            effective_duration,
            spread_duration,
            effective_convexity,
            wal_months,
            call_date,
            call_price,
            swap_direction,
            swap_floating_spread,
            swap_reset_months,
        })
    }
}

// ── Parsing helpers ─────────────────────────────────────────────

fn parse_f64(s: &str, field: &str) -> Result<f64, String> {
    let cleaned = s.trim().replace(',', "");
    if cleaned.is_empty() {
        return Err(format!("Empty value for '{}'", field));
    }
    let v = cleaned.parse::<f64>().map_err(|e| {
        format!(
            "Cannot parse '{}' as number for '{}': {}",
            s.trim(),
            field,
            e
        )
    })?;
    if !v.is_finite() {
        return Err(format!("Non-finite value '{}' for '{}'", s.trim(), field));
    }
    Ok(v)
}

fn parse_opt_f64(s: Option<&str>, field: &str) -> Result<Option<f64>, String> {
    match s {
        None => Ok(None),
        Some(raw) => parse_f64(raw, field).map(Some),
    }
}

/// Normalize a rate value: if > 1.0, treat as percentage (divide by 100).
/// Handles data from systems that store 4.5% as 4.5 vs 0.045.
fn normalize_rate(r: f64) -> f64 {
    if r > 1.0 { r / 100.0 } else { r }
}

fn parse_naic_designation(s: &str) -> Result<u8, String> {
    let trimmed = s.trim();
    // Handle "1A", "2B", "3C" etc. — take the leading digit
    if let Some(ch) = trimmed.chars().next()
        && ch.is_ascii_digit()
    {
        let digit = ch.to_digit(10).unwrap() as u8;
        if (1..=6).contains(&digit) {
            return Ok(digit);
        }
    }
    // Try full parse for plain "1" through "6"
    if let Ok(n) = trimmed.parse::<u8>()
        && (1..=6).contains(&n)
    {
        return Ok(n);
    }
    Err(format!(
        "Invalid NAIC designation '{}': expected 1-6",
        trimmed
    ))
}

/// Parse dates in multiple formats: YYYY-MM-DD, DD-MMM-YYYY, MM/DD/YYYY.
fn parse_date(s: &str, field: &str) -> Result<NaiveDate, String> {
    let trimmed = s.trim();

    // ISO: 2047-08-01
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(d);
    }
    // N-PORT style: 01-AUG-2047
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%d-%b-%Y") {
        return Ok(d);
    }
    // US: 08/01/2047
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%m/%d/%Y") {
        return Ok(d);
    }
    // US short: 8/1/2047
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%-m/%-d/%Y") {
        return Ok(d);
    }

    Err(format!(
        "Cannot parse '{}' as date for '{}' (expected YYYY-MM-DD, DD-MMM-YYYY, or MM/DD/YYYY)",
        trimmed, field
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actuarial_math::assert_matches;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_csv(content: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f
    }

    fn sample_csv() -> &'static str {
        "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest,book_yield\n\
         912828ZT0,US Treasury 2.5% 2030,USGovt,1,1000000,0.025,2030-06-30,995000,1010000,5000,0.026\n\
         037833AK6,Apple Inc 3.0% 2035,Corporate,1,500000,0.030,2035-01-15,490000,505000,3000,0.031\n\
         3130A7CV5,FHLMC Gold 3.5% Pool,AgencyRMBS,1,750000,0.035,2045-09-01,760000,745000,2200,0.034\n\
         13063DAC4,State of CA GO 4.0%,Municipal,2,250000,0.040,2040-03-01,255000,260000,1500,0.039\n\
         459200HU5,IBM Corp 2.85% 2028,Corporate,2,300000,0.0285,2028-05-15,298000,295000,800,0.029"
    }

    #[test]
    fn test_load_csv() {
        let csv = write_csv(sample_csv());
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();

        assert_eq!(file.holdings.len(), 5);
        assert_eq!(file.holdings[0].cusip, "912828ZT0");
        assert_eq!(file.holdings[0].asset_class, AssetClass::UsGovernment);
        assert_eq!(file.holdings[0].naic_designation, 1);
        assert!((file.holdings[0].par_value - 1_000_000.0).abs() < 1e-6);
        assert!((file.holdings[0].coupon_rate - 0.025).abs() < 1e-10);
    }

    #[test]
    fn test_summary() {
        let csv = write_csv(sample_csv());
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let summary = file.summary();

        assert_eq!(summary.total_holdings, 5);
        assert!((summary.total_par - 2_800_000.0).abs() < 1e-6);
        assert!(summary.by_asset_class.len() >= 3);
    }

    #[test]
    fn test_to_portfolio() {
        let csv = write_csv(sample_csv());
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let portfolio = file.to_portfolio();

        // Sample has 5 holdings: 2 USGovt, 2 Corporate, 1 AgencyRMBS
        // AgencyRMBS should go to mbs, rest to bonds
        assert_eq!(
            portfolio.bonds.len(),
            4,
            "4 non-MBS holdings should be bonds"
        );
        assert_eq!(portfolio.mbs.len(), 1, "1 RMBS holding should be MBS");
        assert!(portfolio.cash > 0.0, "Accrued interest should be in cash");

        // Check a bond's remaining months
        let treasury = &portfolio.bonds[0];
        // 2026-01-01 to 2030-06-30 ≈ 54 months
        assert!(
            treasury.remaining_months >= 53 && treasury.remaining_months <= 55,
            "Treasury remaining months: {}",
            treasury.remaining_months
        );
        assert_eq!(treasury.rating, "1");
        assert_eq!(treasury.asset_class, "USGovt");

        // Check the MBS holding
        let rmbs = &portfolio.mbs[0];
        assert_eq!(rmbs.asset_class, "AgencyRMBS");
        assert!(
            rmbs.default_model.is_none(),
            "Agency MBS should have no default model"
        );
        assert!(rmbs.coupon_rate > 0.0);
    }

    #[test]
    fn test_matured_holding_becomes_cash() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest\n\
             123456789,Matured Bond,Corporate,1,500000,0.04,2025-06-15,500000,500000,0",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let portfolio = file.to_portfolio();

        assert_eq!(
            portfolio.bonds.len(),
            0,
            "Matured bond should not be a bond"
        );
        assert!(
            (portfolio.cash - 500_000.0).abs() < 1e-6,
            "Matured par should be cash: {}",
            portfolio.cash
        );
    }

    #[test]
    fn test_nport_date_format() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest\n\
             927676NA0,Virgin Islands PFA,Municipal,2,30000,0.04,01-AUG-2047,30000,30086,0",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();

        assert_eq!(
            file.holdings[0].maturity_date,
            NaiveDate::from_ymd_opt(2047, 8, 1).unwrap()
        );
    }

    #[test]
    fn test_naic_designation_with_modifier() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest\n\
             TEST12345,Test Bond,Corporate,2A,100000,0.05,2030-01-01,100000,100000,0",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();

        assert_eq!(file.holdings[0].naic_designation, 2);
    }

    #[test]
    fn test_asset_class_parsing() {
        assert_eq!(AssetClass::parse("Corporate"), AssetClass::Corporate);
        assert_eq!(AssetClass::parse("CORPORATE"), AssetClass::Corporate);
        assert_eq!(AssetClass::parse("Muni"), AssetClass::Municipal);
        assert_eq!(AssetClass::parse("Municipal Bond"), AssetClass::Municipal);
        assert_eq!(AssetClass::parse("CLO"), AssetClass::Clo);
        assert_eq!(
            AssetClass::parse("U.S. Government"),
            AssetClass::UsGovernment
        );
        assert_eq!(AssetClass::parse("Treasury"), AssetClass::UsGovernment);
        assert_eq!(
            AssetClass::parse("Agency Residential Mortgage"),
            AssetClass::AgencyRmbs
        );
        assert_matches!(AssetClass::parse("Something Unusual"), AssetClass::Other(_));
    }

    #[test]
    fn test_book_yield_used_as_purchase_yield() {
        let csv = write_csv(sample_csv());
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let portfolio = file.to_portfolio();

        // Apple bond: book_yield = 0.031, coupon = 0.030
        let apple = &portfolio.bonds[1];
        assert!(
            (apple.purchase_yield - 0.031).abs() < 1e-10,
            "purchase_yield should use book_yield when available: {}",
            apple.purchase_yield
        );
    }

    #[test]
    fn test_wal_calibrates_psa_for_mbs() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest,wal_months\n\
             3130A7CV5,FHLMC Pool,AgencyRMBS,1,750000,0.035,2055-09-01,760000,745000,0,84",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let portfolio = file.to_portfolio();

        // Should be classified as MBS, not a bond
        assert_eq!(portfolio.bonds.len(), 0);
        assert_eq!(portfolio.mbs.len(), 1);

        // WAL of 84 months vs ~354 remaining → PSA should be calibrated above 100
        let mbs = &portfolio.mbs[0];
        assert!(
            mbs.prepayment_model.psa_speed > 100.0,
            "Short WAL should calibrate faster PSA: {:.0}",
            mbs.prepayment_model.psa_speed
        );
        assert!(
            mbs.default_model.is_none(),
            "Agency should have no default model"
        );
    }

    #[test]
    fn test_non_agency_mbs_gets_default_model() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest\n\
             TEST001,Non-Agency RMBS Pool,NonAgencyRMBS,3,2000000,0.055,2050-01-01,1900000,1850000,5000",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let portfolio = file.to_portfolio();

        assert_eq!(portfolio.bonds.len(), 0);
        assert_eq!(portfolio.mbs.len(), 1);

        let mbs = &portfolio.mbs[0];
        assert!(
            mbs.default_model.is_some(),
            "Non-agency MBS should have a default model"
        );

        let dm = mbs.default_model.as_ref().unwrap();
        // NAIC 3 → 3% CDR, 40% severity
        assert!(
            (dm.base_cdr - 0.03).abs() < 1e-6,
            "NAIC 3 CDR: {}",
            dm.base_cdr
        );
        assert!(
            (dm.loss_severity - 0.40).abs() < 1e-6,
            "NAIC 3 severity: {}",
            dm.loss_severity
        );
    }

    #[test]
    fn test_asset_class_is_mbs() {
        assert!(AssetClass::AgencyRmbs.is_mbs());
        assert!(AssetClass::AgencyCmbs.is_mbs());
        assert!(AssetClass::NonAgencyRmbs.is_mbs());
        assert!(AssetClass::NonAgencyCmbs.is_mbs());
        assert!(!AssetClass::Corporate.is_mbs());
        assert!(!AssetClass::Clo.is_mbs());
        assert!(!AssetClass::UsGovernment.is_mbs());

        assert!(AssetClass::AgencyRmbs.is_agency());
        assert!(!AssetClass::NonAgencyRmbs.is_agency());

        assert!(AssetClass::InterestRateSwap.is_swap());
        assert!(!AssetClass::Corporate.is_swap());
    }

    #[test]
    fn test_swap_loading() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest,swap_direction,swap_floating_spread,swap_reset_months\n\
             SWAP-001,5yr Pay-Fixed IR Swap,IRS,1,100000000,0.035,2031-01-15,0,1250000,0,PayFixed,0.0,3\n\
             SWAP-002,10yr Receive-Fixed,IRS,1,50000000,0.042,2036-06-30,0,-500000,0,ReceiveFixed,0.001,6\n\
             912828ZT0,US Treasury 2.5%,USGovt,1,5000000,0.025,2030-06-30,4975000,5050000,25000,,,",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();

        assert_eq!(file.holdings.len(), 3);

        let portfolio = file.to_portfolio();
        assert_eq!(portfolio.swaps.len(), 2, "Should have 2 swaps");
        assert_eq!(portfolio.bonds.len(), 1, "Should have 1 bond");

        // Check pay-fixed swap
        let pf = &portfolio.swaps[0];
        assert_eq!(pf.direction, SwapDirection::PayFixed);
        assert!((pf.notional - 100_000_000.0).abs() < 1.0);
        assert!((pf.fixed_rate - 0.035).abs() < 1e-10);
        assert_eq!(pf.floating_index.reset_frequency_months, 3);

        // Check receive-fixed swap
        let rf = &portfolio.swaps[1];
        assert_eq!(rf.direction, SwapDirection::ReceiveFixed);
        assert!((rf.notional - 50_000_000.0).abs() < 1.0);
        assert!((rf.floating_index.spread - 0.001).abs() < 1e-10);
        assert_eq!(rf.floating_index.reset_frequency_months, 6);
    }

    #[test]
    fn test_swap_missing_direction_skipped() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest\n\
             SWAP-BAD,No direction swap,IRS,1,100000000,0.035,2031-01-15,0,0,0",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let portfolio = file.to_portfolio();

        assert_eq!(
            portfolio.swaps.len(),
            0,
            "Swap without direction should be skipped"
        );
    }

    #[test]
    fn test_mixed_portfolio_all_types() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest,swap_direction,swap_floating_spread,swap_reset_months\n\
             BOND-001,Corporate Bond,Corporate,2,1000000,0.045,2035-01-15,990000,1010000,5000,,,\n\
             MBS-001,Agency RMBS Pool,AgencyRMBS,1,2000000,0.04,2050-06-01,2050000,1980000,8000,,,\n\
             SWAP-001,Pay-Fixed 5yr,IRS,1,50000000,0.035,2031-06-15,0,500000,0,PayFixed,0.0,3",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let portfolio = file.to_portfolio();

        assert_eq!(portfolio.bonds.len(), 1, "1 corporate bond");
        assert_eq!(portfolio.mbs.len(), 1, "1 agency MBS");
        assert_eq!(portfolio.swaps.len(), 1, "1 IRS");
        assert!(portfolio.cash > 0.0, "Accrued interest should be in cash");
    }

    #[test]
    fn test_asset_class_parse_swap() {
        assert_eq!(AssetClass::parse("IRS"), AssetClass::InterestRateSwap);
        assert_eq!(AssetClass::parse("Swap"), AssetClass::InterestRateSwap);
        assert_eq!(
            AssetClass::parse("Interest Rate Swap"),
            AssetClass::InterestRateSwap
        );
    }

    #[test]
    fn test_missing_required_column() {
        let csv = write_csv(
            "cusip,description,par_value\n\
             TEST,Test,100000",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let result = HoldingsFile::from_csv(csv.path(), as_of);
        assert!(result.is_err());
    }

    #[test]
    fn test_load_nport_sample() {
        use std::io::Write;

        let mut csv = NamedTempFile::new().unwrap();
        writeln!(
            csv,
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest"
        )
        .unwrap();
        let classes = ["USGovt", "Corporate", "AgencyRMBS", "Municipal"];
        for i in 0..42u32 {
            let class = classes[(i as usize) % classes.len()];
            let par = 30_000_000.0 + (i as f64) * 500_000.0;
            let coupon = 0.03 + ((i % 6) as f64) * 0.005;
            let year = 2028 + (i % 15);
            writeln!(
                csv,
                "SYNTH{i:04},\"SYNTHETIC BOND {i}\",{class},{},{par:.2},{coupon:.4},15-FEB-{year},{:.2},{:.2},0",
                1 + (i % 2),
                par * 0.99,
                par * 1.01
            )
            .unwrap();
        }
        csv.flush().unwrap();

        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let summary = file.summary();

        assert!(
            summary.total_holdings >= 40,
            "Expected 40+ holdings, got {}",
            summary.total_holdings
        );
        assert!(
            summary.total_par > 1_000_000_000.0,
            "Vanguard Total Bond should have >$1B par: {}",
            summary.total_par
        );

        // Should have multiple asset classes
        assert!(
            summary.by_asset_class.len() >= 3,
            "Expected 3+ asset classes: {:?}",
            summary.by_asset_class
        );

        // Convert to portfolio — some holdings may be classified as MBS
        let portfolio = file.to_portfolio();
        let total_holdings = portfolio.bonds.len() + portfolio.mbs.len();
        assert!(
            total_holdings >= 40,
            "Expected 40+ holdings in portfolio: {} bonds + {} mbs",
            portfolio.bonds.len(),
            portfolio.mbs.len()
        );
        assert!(
            portfolio.market_value > 1_000_000_000.0,
            "Portfolio MV should be >$1B"
        );
    }

    #[test]
    fn test_load_manual_sample() {
        use std::io::Write;

        let mut csv = NamedTempFile::new().unwrap();
        write!(
            csv,
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest,book_yield,oas,effective_duration,spread_duration,swap_direction,swap_floating_spread,swap_reset_months\n\
             S0000001,Treasury Note A,USGovt,1,5000000,0.025,2030-06-30,4975000,5050000,25000,0.026,,4.2,,,,\n\
             S0000002,Treasury Bond B,USGovt,1,3000000,0.030,2049-02-15,2850000,2920000,18000,0.032,,17.5,,,,\n\
             S0000003,Corp Bond A,Corporate,1,2000000,0.030,2035-01-15,1960000,2010000,12000,0.031,0.0045,7.8,7.6,,,\n\
             S0000004,Corp Bond B,Corporate,2,1500000,0.0285,2028-05-15,1490000,1475000,4000,0.029,0.0065,2.1,2.0,,,\n\
             S0000005,Corp Bond C,Corporate,1,1000000,0.0425,2026-10-22,1005000,1008000,3500,0.042,0.0040,0.7,0.7,,,\n\
             S0000006,Corp Bond D,Corporate,2,1200000,0.035,2029-04-01,1180000,1195000,3500,0.036,0.0075,2.8,2.7,,,\n\
             S0000007,RMBS Pool A,AgencyRMBS,1,4000000,0.035,2045-09-01,4080000,3960000,11700,0.034,0.0025,4.5,4.3,,,\n\
             S0000008,RMBS Pool B,AgencyRMBS,1,3500000,0.040,2048-07-01,3570000,3480000,11700,0.039,0.0030,5.2,5.0,,,\n\
             S0000009,Muni Bond A,Municipal,2,1500000,0.040,2040-03-01,1530000,1560000,10000,0.039,0.0020,10.1,9.8,,,\n\
             S0000010,Muni Bond B,Municipal,1,1000000,0.0375,2038-07-01,990000,1010000,6250,0.038,0.0018,8.5,8.3,,,\n\
             S0000011,CLO Note A,CLO,2,800000,0.0525,2034-04-20,795000,802000,3500,0.053,0.0150,3.2,3.1,,,\n\
             S0000012,ABS Note A,ABS,1,600000,0.0315,2028-06-15,598000,601000,1600,0.032,0.0035,1.8,1.7,,,\n\
             SWAP-001,5yr Pay-Fixed Hedge,IRS,1,25000000,0.035,2031-01-15,0,850000,0,,,,,PayFixed,0.0,3\n\
             SWAP-002,10yr Receive-Fixed Hedge,IRS,1,15000000,0.042,2036-06-30,0,-320000,0,,,,,ReceiveFixed,0.001,6\n"
        )
        .unwrap();
        csv.flush().unwrap();

        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();
        let summary = file.summary();

        assert_eq!(summary.total_holdings, 14);
        assert!(summary.by_asset_class.len() >= 4);

        let portfolio = file.to_portfolio();
        // 14 holdings: 2 AgencyRMBS → mbs, 2 IRS → swaps, 10 others → bonds
        assert_eq!(
            portfolio.bonds.len(),
            10,
            "Non-MBS/non-swap should be bonds"
        );
        assert_eq!(portfolio.mbs.len(), 2, "AgencyRMBS should be MBS");
        assert_eq!(portfolio.swaps.len(), 2, "IRS should be swaps");
        assert!(file.warnings.is_empty());
    }

    #[test]
    fn test_malformed_optional_and_accrued_fields_fail_loudly() {
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let header = "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest,book_yield,oas,wal_months,call_date,swap_reset_months";
        let cases = [
            (
                "accrued_interest",
                "C1,Bond,Corporate,1,100000,0.04,2030-01-01,100000,100000,BAD_ACC,,,,,",
            ),
            (
                "book_yield",
                "C2,Bond,Corporate,1,100000,0.04,2030-01-01,100000,100000,0,N/A,,,,",
            ),
            (
                "oas",
                "C3,Bond,Corporate,1,100000,0.04,2030-01-01,100000,100000,0,,bad_oas,,,",
            ),
            (
                "wal_months",
                "C4,Bond,Corporate,1,100000,0.04,2030-01-01,100000,100000,0,,,-3.5,,",
            ),
            (
                "call_date",
                "C5,Bond,Corporate,1,100000,0.04,2030-01-01,100000,100000,0,,,,not-a-date,",
            ),
            (
                "swap_reset_months",
                "C6,Swap,IRS,1,100000,0.04,2030-01-01,0,0,0,,,,,quarterly",
            ),
            (
                "par_value",
                "C7,Bond,Corporate,1,NaN,0.04,2030-01-01,100000,100000,0,,,,,",
            ),
        ];

        for (field, row) in cases {
            let csv = write_csv(&format!("{header}\n{row}"));
            let err = HoldingsFile::from_csv(csv.path(), as_of)
                .expect_err(&format!("malformed {field} must fail loudly"));
            assert!(
                err.contains(field) && err.contains("Row 2"),
                "error for malformed {field} should identify row and field, got: {err}"
            );
        }
    }

    #[test]
    fn test_matured_holding_records_warning_and_converts_to_cash() {
        let csv = write_csv(
            "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest\n\
             MAT-001,Matured Note,Corporate,1,250000,0.04,2025-12-31,250000,250000,0\n\
             ACT-001,Active Note,Corporate,1,500000,0.04,2030-06-30,500000,500000,0",
        );
        let as_of = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let file = HoldingsFile::from_csv(csv.path(), as_of).unwrap();

        assert_eq!(file.warnings.len(), 1);
        assert!(file.warnings[0].contains("MAT-001"));
        assert!(file.warnings[0].contains("2025-12-31"));

        let portfolio = file.to_portfolio();
        assert_eq!(portfolio.bonds.len(), 1);
        assert!((portfolio.cash - 250_000.0).abs() < 1e-6);
    }
}
