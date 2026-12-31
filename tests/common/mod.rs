//! Shared clean-room synthetic run-root fixtures for root integration tests (Plan 1).
//!
//! Builds a deterministic, self-contained `<tmp>/config/product_mappings.toml` +
//! `<tmp>/data/` directory using only `engine-keep` repository files, `starter/`,
//! and documented closed-form formulas (zero SOA/CSO/IAM/internal bytes).

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn write_file(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

pub fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let (sp, dp) = (entry.path(), dst.join(entry.file_name()));
        if sp.is_dir() {
            copy_dir_all(&sp, &dp);
        } else {
            fs::copy(&sp, &dp).unwrap();
        }
    }
}

fn makeham_qx(attained_age: u32) -> f64 {
    if attained_age >= 120 {
        1.0
    } else {
        (0.0003 + 0.00012 * (0.096 * (attained_age as f64 - 20.0)).exp()).min(1.0)
    }
}

fn write_airg_csv(path: &Path, rows: &[Vec<f64>]) {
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
    write_file(path, &out);
}

fn build_synthetic_run_root() -> tempfile::TempDir {
    let root = repo_root();
    let tmp = tempfile::tempdir().expect("create synthetic run root tempdir");
    let data = tmp.path().join("data");
    let cfg_dir = tmp.path().join("config");
    fs::create_dir_all(&cfg_dir).unwrap();
    for sub in [
        "assumptions-local",
        "projection-assumptions",
        "assumption-components/mortality",
        "products",
        "configs",
        "inforce",
        "scenarios/airg-sample",
        "scenarios/va-rw-sample",
        "contracts",
        "sample_runs",
        "assumption-components/lapse",
    ] {
        fs::create_dir_all(data.join(sub)).unwrap();
    }

    // 1. config/product_mappings.toml: starter mappings + WL/ISWL/PAR_WL/VA loan/rider products.
    let mut mappings =
        fs::read_to_string(root.join("starter/config/product_mappings.toml")).unwrap();
    mappings = mappings
        .replace(
            "assumption_set = \"starter_ul_best_estimate\"",
            "assumption_set = \"ul_standard_best_estimate_2025Q1\"",
        )
        .replace(
            "assumption_set = \"starter_fixed_statutory\"",
            "assumption_set = \"fixed_statutory_1980cso_4pct\"",
        );
    let cvf = |slope: f64, cap: f64| -> String {
        (0..70)
            .map(|y| format!("{:.3}", ((y as f64) * slope).min(cap)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    mappings.push_str(&format!(
        r#"
[products.WL_20PAY_LOAN]
kind = "whole_life"
inforce_types = []
[products.WL_20PAY_LOAN.params]
loan_rate = 0.06
premium_years = 20
cash_value_factors = [{cvf_wl}]
[products.WL_20PAY_LOAN.accounts]
policy_loan = "20112500"
loan_interest = "20412540"
loan_opening = "20412500"
memo_policy_loan_balance = "20612500"
first_year_premium = "20411001"
renewal_premium = "20411002"
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
MaturityBenefit = "00516532"
ReserveChange = "00214000"
reserve_expense = "00514050"
suspense = "00110190"
memo_face_amount = "20616025"
memo_surrender_value = "20616534"
memo_lives_in_force = "20619505"
[[products.WL_20PAY_LOAN.valuation_bases]]
name = "best_estimate"
assumption_set = "whole_life_loans_best_estimate_2025Q1"
[[products.WL_20PAY_LOAN.valuation_bases]]
name = "statutory"
assumption_set = "fixed_statutory_1980cso_4pct"

[products.ISWL_NP_LOAN]
kind = "iswl"
inforce_types = []
[products.ISWL_NP_LOAN.params]
loan_rate = 0.06
loaned_fund_spread = 0.02
premium_years = 100
cash_value_factors = [{cvf_iswl}]
guaranteed_rate = 0.03
coi_rates = "coi"
coi_rate_basis = "annual"
coi_mode = "monthly"
load_design = "net_premium"
net_premium_per_unit = "iswl_npu"
[products.ISWL_NP_LOAN.accounts]
policy_loan = "20112500"
loan_interest = "20412540"
loan_opening = "20412500"
memo_policy_loan_balance = "20612500"
first_year_premium = "20411001"
renewal_premium = "20411002"
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
MaturityBenefit = "00516532"
suspense = "00110190"
ReserveChange = "20214000"
reserve_expense = "00514050"
policy_liability = "20214010"
coi_charge = "20417541"
expense_charges = "20417542"
interest_credited = "20517540"
av_released_at_death = "20514010"
av_released_at_lapse = "20514010"
av_released_at_maturity = "20514010"
premium_from_fund = "00110100"
premium_to_fund = "20514011"
fund_opening = "20514011"
uncollected_fund_charges = "20214090"
uncollectable_charges_collected = "20417545"
memo_account_value = "20614000"
memo_guaranteed_cash_value = "20616530"
memo_face_amount = "20616020"
memo_surrender_value = "20616531"
memo_lives_in_force = "20619500"
[[products.ISWL_NP_LOAN.valuation_bases]]
name = "best_estimate"
assumption_set = "whole_life_loans_best_estimate_2025Q1"
[[products.ISWL_NP_LOAN.valuation_bases]]
name = "statutory"
assumption_set = "fixed_statutory_1980cso_4pct"

[products.ISWL_UL]
kind = "iswl"
inforce_types = []
[products.ISWL_UL.params]
premium_years = 100
cash_value_factors = [{cvf_iswl}]
guaranteed_rate = 0.03
coi_rates = "coi"
coi_rate_basis = "annual"
coi_mode = "modal"
load_design = "ul_like"
percent_of_premium = 0.06
per_unit = 1.20
flat_fee = 60.0
[products.ISWL_UL.accounts]
first_year_premium = "20411001"
renewal_premium = "20411002"
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
MaturityBenefit = "00516532"
suspense = "00110190"
ReserveChange = "20214000"
reserve_expense = "00514050"
policy_liability = "20214010"
coi_charge = "20417541"
expense_charges = "20417542"
interest_credited = "20517540"
av_released_at_death = "20514010"
av_released_at_lapse = "20514010"
av_released_at_maturity = "20514010"
premium_from_fund = "00110100"
premium_to_fund = "20514011"
fund_opening = "20514011"
uncollected_fund_charges = "20214090"
uncollectable_charges_collected = "20417545"
memo_account_value = "20614000"
memo_guaranteed_cash_value = "20616530"
memo_face_amount = "20616020"
memo_surrender_value = "20616531"
memo_lives_in_force = "20619500"
[[products.ISWL_UL.valuation_bases]]
name = "best_estimate"
assumption_set = "ul_standard_best_estimate_2025Q1"
[[products.ISWL_UL.valuation_bases]]
name = "statutory"
assumption_set = "fixed_statutory_1980cso_4pct"

[products.PAR_WL_DEMO_LOAN]
kind = "par_wl"
inforce_types = []
[products.PAR_WL_DEMO_LOAN.params]
loan_rate = 0.06
premium_years = 100
cash_value_factors = [{cvf_par}]
minimum_accumulation_rate = 0.03
[products.PAR_WL_DEMO_LOAN.accounts]
policy_loan = "20112500"
loan_interest = "20412540"
loan_opening = "20412500"
memo_policy_loan_balance = "20612500"
first_year_premium = "20411001"
renewal_premium = "20411002"
cash = "00110100"
PremiumReceived = "00411000"
DeathClaim = "00516020"
SurrenderBenefit = "00516530"
MaturityBenefit = "00516532"
suspense = "00110190"
ReserveChange = "00214000"
acquisition_expense = "00518500"
reserve_expense = "00514050"
policy_liability = "20218010"
interest_credited = "20518040"
deposit_paid = "20218010"
premium_from_fund = "00110100"
deposit_opening = "20514013"
dividend_paid_cash = "20518000"
dividend_to_deposit = "20518000"
dividend_to_pua = "20518000"
dividend_to_oyt = "20518000"
dividends_applied = "20411003"
dividend_liability = "20218000"
dividend_accrual = "20518000"
memo_account_value = "20614010"
memo_pua_face_in_force = "20616023"
memo_face_amount = "20616024"
memo_surrender_value = "20616533"
memo_lives_in_force = "20619504"
memo_pua_face_bought = "20616021"
memo_oyt_bought = "20616022"
memo_dividend_interest_component = "20618040"
memo_dividend_mortality_component = "20618041"
memo_dividend_expense_component = "20618042"
memo_expected_expense = "20618500"
[[products.PAR_WL_DEMO_LOAN.valuation_bases]]
name = "best_estimate"
assumption_set = "ul_standard_best_estimate_2025Q1"
[[products.PAR_WL_DEMO_LOAN.valuation_bases]]
name = "statutory"
assumption_set = "fixed_statutory_1980cso_4pct"
[[products.PAR_WL_DEMO_LOAN.valuation_bases]]
name = "guaranteed"
assumption_set = "fixed_statutory_1980cso_4pct"
[[products.PAR_WL_DEMO_LOAN.valuation_bases]]
name = "valuation"
assumption_set = "fixed_statutory_1980cso_4pct"
[[products.PAR_WL_DEMO_LOAN.valuation_bases]]
name = "dividend"
assumption_set = "par_wl_dividend_2025Q1"

[products.VA_GLWB]
kind = "variable_annuity"
inforce_types = []
[products.VA_GLWB.params]
me_rate = 0.0100
admin_rate = 0.0030
surrender_charge = [0.085, 0.075, 0.065, 0.055, 0.050, 0.040, 0.020]
free_withdrawal_pct = 0.10
[products.VA_GLWB.params.gmdb]
elected = true
fee_rate = 0.0
[products.VA_GLWB.params.glwb]
elected = true
fee_rate = 0.0125
fee_frequency = "quarterly"
withdrawal_start_age = 70
for_life_min_age = 60
[[products.VA_GLWB.params.glwb.gawa]]
age_from = 35
pct = 0.0400
[[products.VA_GLWB.params.glwb.gawa]]
age_from = 65
pct = 0.0555
[[products.VA_GLWB.params.glwb.gawa]]
age_from = 70
pct = 0.0575
[[products.VA_GLWB.params.glwb.gawa]]
age_from = 75
pct = 0.0595
[[products.VA_GLWB.params.glwb.gawa]]
age_from = 81
pct = 0.0620
[[products.VA_GLWB.params.investment_option]]
class = "Equity"
expense = 0.0095
return = 0.06167781186449828
[[products.VA_GLWB.params.investment_option]]
class = "FixedIncome"
expense = 0.0065
return = 0.02426576794540325
[products.VA_GLWB.params.allocation]
Equity = 0.60
FixedIncome = 0.40
[products.VA_GLWB.accounts]
cash = "00110100"
suspense = "00110190"
policy_liability = "40214010"
PremiumReceived = "40411001"
first_year_premium = "40411001"
renewal_premium = "40411001"
DeathClaim = "40516020"
SurrenderBenefit = "40516530"
death_claims = "40516020"
surrender_benefits = "40516530"
maturity_benefit = "40516532"
withdrawal_amount = "40516530"
withdrawal_surrender_charge = "40417543"
interest_credited = "40517540"
expense_charges = "40417542"
gmdb_fee = "40417544"
glwb_fee = "40417544"
glwb_payment = "40517000"
av_released_at_death = "40514050"
av_released_at_lapse = "40514050"
av_released_at_maturity = "40514050"
memo_account_value = "40614000"
memo_face_amount = "40616020"
memo_surrender_value = "40616530"
memo_lives_in_force = "40619500"
[[products.VA_GLWB.valuation_bases]]
name = "best_estimate"
assumption_set = "ul_standard_best_estimate_2025Q1"

[products.VA_GROWTH]
kind = "variable_annuity"
inforce_types = ["VariableAnnuity"]
[products.VA_GROWTH.params]
me_rate = 0.0120
admin_rate = 0.0015
surrender_charge = [0.07, 0.06, 0.05, 0.04, 0.03]
free_withdrawal_pct = 0.10
[products.VA_GROWTH.params.gmdb]
elected = false
fee_rate = 0.0040
[[products.VA_GROWTH.params.investment_option]]
class = "Equity"
expense = 0.0065
return = 0.08
[[products.VA_GROWTH.params.investment_option]]
class = "FixedIncome"
expense = 0.0035
return = 0.045
[products.VA_GROWTH.params.allocation]
Equity = 0.60
FixedIncome = 0.40
[products.VA_GROWTH.accounts]
cash = "00110100"
suspense = "00110190"
policy_liability = "40214010"
PremiumReceived = "40411001"
first_year_premium = "40411001"
renewal_premium = "40411001"
death_claims = "40516020"
surrender_benefits = "40516530"
maturity_benefit = "40516532"
withdrawal_amount = "40516530"
withdrawal_surrender_charge = "40417543"
interest_credited = "40517540"
expense_charges = "40417542"
gmdb_fee = "40417544"
glwb_fee = "40417544"
glwb_payment = "40517000"
av_released_at_death = "40514050"
av_released_at_lapse = "40514050"
av_released_at_maturity = "40514050"
memo_account_value = "40614000"
memo_face_amount = "40616020"
memo_surrender_value = "40616530"
memo_lives_in_force = "40619500"
[[products.VA_GROWTH.valuation_bases]]
name = "best_estimate"
assumption_set = "va_growth_best_estimate_2025Q1"

[products.VA_GLWB_STRESS]
kind = "variable_annuity"
inforce_types = []
[products.VA_GLWB_STRESS.params]
me_rate = 0.0100
admin_rate = 0.0030
surrender_charge = [0.085, 0.075, 0.065, 0.055, 0.050, 0.040, 0.020]
free_withdrawal_pct = 0.10
[products.VA_GLWB_STRESS.params.gmdb]
elected = true
fee_rate = 0.0
[products.VA_GLWB_STRESS.params.glwb]
elected = true
fee_rate = 0.0125
fee_frequency = "quarterly"
withdrawal_start_age = 65
for_life_min_age = 60
[[products.VA_GLWB_STRESS.params.glwb.gawa]]
age_from = 35
pct = 0.0400
[[products.VA_GLWB_STRESS.params.glwb.gawa]]
age_from = 65
pct = 0.0555
[[products.VA_GLWB_STRESS.params.glwb.gawa]]
age_from = 70
pct = 0.0575
[[products.VA_GLWB_STRESS.params.glwb.gawa]]
age_from = 75
pct = 0.0595
[[products.VA_GLWB_STRESS.params.glwb.gawa]]
age_from = 81
pct = 0.0620
[[products.VA_GLWB_STRESS.params.investment_option]]
class = "Equity"
expense = 0.0095
return = -0.25
[[products.VA_GLWB_STRESS.params.investment_option]]
class = "FixedIncome"
expense = 0.0065
return = -0.15
[products.VA_GLWB_STRESS.params.allocation]
Equity = 0.60
FixedIncome = 0.40
[products.VA_GLWB_STRESS.accounts]
cash = "00110100"
suspense = "00110190"
policy_liability = "40214010"
PremiumReceived = "40411001"
first_year_premium = "40411001"
renewal_premium = "40411001"
DeathClaim = "40516020"
SurrenderBenefit = "40516530"
death_claims = "40516020"
surrender_benefits = "40516530"
maturity_benefit = "40516532"
withdrawal_amount = "40516530"
withdrawal_surrender_charge = "40417543"
interest_credited = "40517540"
expense_charges = "40417542"
gmdb_fee = "40417544"
glwb_fee = "40417544"
glwb_payment = "40517000"
av_released_at_death = "40514050"
av_released_at_lapse = "40514050"
av_released_at_maturity = "40514050"
memo_account_value = "40614000"
memo_face_amount = "40616020"
memo_surrender_value = "40616530"
memo_lives_in_force = "40619500"
[[products.VA_GLWB_STRESS.valuation_bases]]
name = "best_estimate"
assumption_set = "va_us_s_best_estimate"

[product_templates.VAMC_BASE]
kind = "variable_annuity"
[product_templates.VAMC_BASE.params]
me_rate = 0.0200
admin_rate = 0.0
surrender_charge = []
free_withdrawal_pct = 0.0
rebalancing = "never"
[[product_templates.VAMC_BASE.params.investment_option]]
class = "Equity"
expense = 0.0040
return = 0.084405
[[product_templates.VAMC_BASE.params.investment_option]]
class = "InternationalEquity"
expense = 0.0060
return = 0.051021
[[product_templates.VAMC_BASE.params.investment_option]]
class = "FixedIncome"
expense = 0.0080
return = 0.045663
[[product_templates.VAMC_BASE.params.investment_option]]
class = "MoneyMarket"
expense = 0.0010
return = 0.0264
[product_templates.VAMC_BASE.params.allocation]
Equity = 0.40
InternationalEquity = 0.20
FixedIncome = 0.20
MoneyMarket = 0.20
[product_templates.VAMC_BASE.accounts]
cash = "00110100"
suspense = "00110190"
policy_liability = "40214010"
PremiumReceived = "40411001"
first_year_premium = "40411001"
renewal_premium = "40411001"
death_claims = "40516020"
surrender_benefits = "40516530"
maturity_benefit = "40516532"
withdrawal_amount = "40516530"
withdrawal_surrender_charge = "40417543"
interest_credited = "40517540"
expense_charges = "40417542"
gmdb_fee = "40417544"
glwb_fee = "40417544"
gmab_fee = "40417544"
gmmb_fee = "40417544"
gmib_fee = "40417544"
glwb_payment = "40517000"
gmab_topup = "40517000"
gmib_payment = "40517000"
av_released_at_death = "40514050"
av_released_at_lapse = "40514050"
av_released_at_maturity = "40514050"
memo_account_value = "40614000"
memo_face_amount = "40616020"
memo_surrender_value = "40616530"
memo_lives_in_force = "40619500"
[[product_templates.VAMC_BASE.valuation_bases]]
name = "best_estimate"
assumption_set = "vamc_va_best_estimate_2014"

[products.VAMC_DBRP]
extends = "VAMC_BASE"
inforce_types = []
[products.VAMC_DBRP.params.gmdb]
elected = true
fee_rate = 0.0025
fee_frequency = "annual"
fee_basis = "account_value"
growth = "return_of_premium"

[products.VAMC_WBRP]
extends = "VAMC_BASE"
inforce_types = []
[products.VAMC_WBRP.params.gmdb]
elected = false
fee_rate = 0.0
[products.VAMC_WBRP.params.glwb]
elected = true
finite_balance = true
fee_rate = 0.0065
fee_frequency = "annual"
fee_basis = "account_value"
growth = "return_of_premium"
withdrawal_start_age = 20
[[products.VAMC_WBRP.params.glwb.gawa]]
age_from = 0
pct = 0.05

[products.VAMC_DBWB]
extends = "VAMC_BASE"
inforce_types = []
[products.VAMC_DBWB.params.gmdb]
elected = true
fee_rate = 0.0025
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
[products.VAMC_DBWB.params.glwb]
elected = true
finite_balance = true
fee_rate = 0.0065
fee_frequency = "annual"
fee_basis = "account_value"
growth = "step_up"
withdrawal_start_age = 20
[[products.VAMC_DBWB.params.glwb.gawa]]
age_from = 0
pct = 0.05

[products.RILA_BUFFER]
kind = "rila"
inforce_types = []
[products.RILA_BUFFER.params]
strategy = "buffer_cap"
cap = 0.12
buffer = 0.10
term_years = 1
rop_death = true
rop_max_age = 80
ag54_interim = false
gmsv_rate = 0.01
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05, 0.04]
free_withdrawal_pct = 0.10
index_returns = [0.15, -0.15, -0.05, 0.20]
[products.RILA_BUFFER.accounts]
cash = "00110100"
suspense = "00110190"
policy_liability = "40214010"
PremiumReceived = "40411001"
first_year_premium = "40411001"
renewal_premium = "40411001"
DeathClaim = "40516020"
SurrenderBenefit = "40516530"
death_claims = "40516020"
surrender_benefits = "40516530"
maturity_benefit = "40516532"
withdrawal_amount = "40516530"
withdrawal_surrender_charge = "40417543"
interest_credited = "40517540"
av_released_at_death = "40514050"
av_released_at_lapse = "40514050"
av_released_at_maturity = "40514050"
memo_account_value = "40614000"
memo_face_amount = "40616020"
memo_surrender_value = "40616530"
memo_lives_in_force = "40619500"
[[products.RILA_BUFFER.valuation_bases]]
name = "best_estimate"
assumption_set = "va_growth_best_estimate_2025Q1"
"#,
        cvf_wl = cvf(0.03, 0.95),
        cvf_iswl = cvf(0.02, 0.90),
        cvf_par = cvf(0.025, 0.95),
    ));
    write_file(&cfg_dir.join("product_mappings.toml"), &mappings);

    // 2. Engine-keep copies.
    for rel in [
        "valuation-methods/library.toml",
        "tables/corridor/corridor_factors.csv",
        "tables/lapse/lapse_simple.csv",
        "tables/lapse/lapse_zero.csv",
    ] {
        let dst = data.join(rel);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(root.join("data").join(rel), dst).unwrap();
    }

    // 3. Closed-form synthetic tables (ages 18..=85 through attained age 120).
    let mut mort_csv = String::from("Issue_Age,Duration,Rate\n");
    let mut coi_csv = String::from("Issue_Age,Policy_Year,Rate\n");
    let mut unit_csv = String::from("Issue_Age,Policy_Year,Rate\n");
    let mut lapse_csv = String::from("Issue_Age,Policy_Year,Rate\n");
    let mut mmp_csv = String::from("Issue_Age,Rate\n");
    let mut npu_csv = String::from("Issue_Age,Rate\n");
    for age in 18..=85u32 {
        mmp_csv.push_str(&format!("{age},{:.4}\n", 0.50 + 0.015 * (age - 18) as f64));
        npu_csv.push_str(&format!("{age},{:.4}\n", 6.00 + 0.35 * (age - 18) as f64));
        for yr in 1..=(121 - age) {
            let q = makeham_qx(age + yr - 1);
            mort_csv.push_str(&format!("{age},{yr},{q:.8}\n"));
            coi_csv.push_str(&format!(
                "{age},{yr},{:.6}\n",
                (1000.0 * 1.15 * q).min(500.0)
            ));
            unit_csv.push_str(&format!("{age},{yr},1.8\n"));
            lapse_csv.push_str(&format!(
                "{age},{yr},{:.2}\n",
                (100.0 - 5.0 * yr as f64).max(20.0)
            ));
        }
    }
    let mut cvat_csv = String::from("Attained_Age,Rate\n");
    for age in 0..=120u32 {
        let nsp = (1000.0 * 1.04_f64.powi(-(120 - age as i32))).max(0.05);
        cvat_csv.push_str(&format!("{age},{nsp:.4}\n"));
    }
    let full_set = |name: &str| {
        format!(
            "name = \"{name}\"\ncategorical = [\"Gender\", \"Risk_Class\"]\n\
             [[table]]\nfile = \"table.csv\"\nGender = [\"M\", \"F\"]\n\
             Risk_Class = [\"SPF\", \"PF\", \"NS\", \"PSM\", \"SM\"]\n"
        )
    };
    write_file(
        &data.join("tables/mortality/2024_cso/set.toml"),
        &full_set("2024_cso"),
    );
    write_file(&data.join("tables/mortality/2024_cso/table.csv"), &mort_csv);
    write_file(
        &data.join("tables/mortality/1980_cso_male_alb/set.toml"),
        "name = \"1980_cso_male_alb\"\ncategorical = [\"Gender\"]\n[[table]]\nfile = \"table.csv\"\nGender = [\"M\", \"F\"]\n",
    );
    write_file(
        &data.join("tables/mortality/1980_cso_male_alb/table.csv"),
        &mort_csv,
    );
    write_file(&data.join("tables/coi/set.toml"), &full_set("coi"));
    write_file(&data.join("tables/coi/table.csv"), &coi_csv);
    write_file(&data.join("tables/expense/unit_load.csv"), &unit_csv);
    write_file(
        &data.join("tables/ul_standard_mmp/set.toml"),
        &full_set("ul_standard_mmp"),
    );
    write_file(&data.join("tables/ul_standard_mmp/table.csv"), &mmp_csv);
    write_file(
        &data.join("tables/iswl_npu/set.toml"),
        &full_set("iswl_npu"),
    );
    write_file(&data.join("tables/iswl_npu/table.csv"), &npu_csv);
    write_file(&data.join("tables/7702/cvat_nsp_2001cso.csv"), &cvat_csv);
    write_file(&data.join("tables/lapse/lapse_base.csv"), &lapse_csv);
    write_file(
        &data.join("tables/lapse/lapse_short.csv"),
        "Issue_Age,Policy_Year,Rate\n99,1,5.0\n",
    );
    // Clean-room annuitant mortality (2012 IAM, 1996 IAM) & improvement scale (G2).
    let (mut m2012, mut f2012, mut m1996, mut f1996) = (
        String::from("Issue_Age,Duration,Rate\n"),
        String::from("Issue_Age,Duration,Rate\n"),
        String::from("Issue_Age,Duration,Rate\n"),
        String::from("Issue_Age,Duration,Rate\n"),
    );
    for age in 0..=90u32 {
        for yr in 1..=(121 - age).max(50) {
            let q = makeham_qx(age + yr - 1);
            m2012.push_str(&format!("{age},{yr},{:.8}\n", (0.75 * q).min(1.0)));
            f2012.push_str(&format!("{age},{yr},{:.8}\n", (0.65 * q).min(1.0)));
            m1996.push_str(&format!("{age},{yr},{:.8}\n", (0.85 * q).min(1.0)));
            f1996.push_str(&format!("{age},{yr},{:.8}\n", (0.75 * q).min(1.0)));
        }
    }
    let mut g2_csv = String::from("Age,Rate\n");
    for age in 0..=105u32 {
        g2_csv.push_str(&format!(
            "{age},{:.6}\n",
            if age <= 103 { 0.01 } else { 0.0 }
        ));
    }
    let sex_set = |name: &str| {
        format!(
            "name = \"{name}\"\ncategorical = [\"Gender\", \"Risk_Class\"]\n\
             [[table]]\nfile = \"m.csv\"\nGender = \"M\"\nRisk_Class = [\"SPF\", \"PF\", \"NS\", \"PSM\", \"SM\"]\n\
             [[table]]\nfile = \"f.csv\"\nGender = \"F\"\nRisk_Class = [\"SPF\", \"PF\", \"NS\", \"PSM\", \"SM\"]\n"
        )
    };
    for (dir, name, mc, fc) in [
        (
            "tables/mortality/2012_iam_basic_anb",
            "2012_iam_basic_anb",
            &m2012,
            &f2012,
        ),
        ("tables/mortality/1996_iam", "1996_iam", &m1996, &f1996),
        ("tables/improvement/scale_g2", "scale_g2", &g2_csv, &g2_csv),
    ] {
        write_file(&data.join(dir).join("set.toml"), &sex_set(name));
        write_file(&data.join(dir).join("m.csv"), mc);
        write_file(&data.join(dir).join("f.csv"), fc);
    }

    // 4. Clean-room assumption bundles + component.
    let exp_comm = r#"
[[expenses.categories]]
name = "acquisition"
deferrable = true
account = "unassigned"
[expenses.categories.columns.at_issue]
inflate = true
anchor = "calendar"
stated = "CY(2025)"
[[expenses.categories.durations]]
from = 1
at_issue = 325.0
pct_first_year_premium = 0.015
[[expenses.categories]]
name = "maintenance"
deferrable = false
account = "unassigned"
[expenses.categories.columns.per_policy]
inflate = true
anchor = "calendar"
stated = "CY(2025)"
[expenses.categories.columns.per_death]
inflate = true
anchor = "calendar"
stated = "CY(2025)"
[expenses.categories.columns.per_surrender]
inflate = true
anchor = "calendar"
stated = "CY(2025)"
[[expenses.categories.durations]]
from = 1
per_policy = 90.0
pct_paid_premium = 0.02
pct_account_value = 0.0008
pct_nar = 0.0002
per_death = 450.0
per_surrender = 75.0
[[commissions.categories]]
name = "first_year"
deferrable = true
account = "unassigned"
[[commissions.categories.durations]]
from = 1
pct_premium_up_to_target = 0.55
pct_premium_over_target = 0.03
[[commissions.categories.durations]]
from = 2
[[commissions.categories]]
name = "renewal"
deferrable = false
account = "unassigned"
[[commissions.categories.durations]]
from = 1
[[commissions.categories.durations]]
from = 2
pct_premium_up_to_target = 0.05
pct_premium_over_target = 0.02
[[commissions.categories.durations]]
from = 11
pct_paid_premium = 0.005
"#;
    let be = format!(
        "bundle_id = \"ul_standard_best_estimate_2025Q1\"\neffective_start = \"2025-01-01\"\n\
         [discount]\nrate = 0.045\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
         [mortality]\ntable = \"2024_cso\"\n[[mortality.adjustments]]\nname = \"BE\"\ntype = \"overall_factor\"\nvalue = 0.85\n\
         [behavior.lapse.base]\ntable = \"lapse_simple\"\n{exp_comm}"
    );
    let wl_be = format!(
        "bundle_id = \"whole_life_loans_best_estimate_2025Q1\"\neffective_start = \"2025-01-01\"\n\
         [discount]\nrate = 0.045\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
         [mortality]\ntable = \"2024_cso\"\n[[mortality.adjustments]]\nname = \"BE\"\ntype = \"overall_factor\"\nvalue = 0.85\n\
         [behavior.lapse.base]\ntable = \"lapse_simple\"\n[behavior.loans]\nutilization = 0.25\n{exp_comm}"
    );
    let bundles = [
        ("ul_standard_best_estimate_2025Q1.toml", be.as_str()),
        ("whole_life_loans_best_estimate_2025Q1.toml", wl_be.as_str()),
        (
            "ul_standard_statutory_2025Q1.toml",
            "bundle_id = \"ul_standard_statutory_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.0425\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [[mortality.adjustments]]\nname = \"Exp\"\ntype = \"overall_factor\"\nvalue = 0.92\n\
             [[mortality.adjustments]]\nname = \"Margin\"\ntype = \"overall_factor\"\nvalue = 1.05\n\
             [[mortality.adjustments]]\nname = \"Sel\"\ntype = \"policy_year_offsets\"\noffsets = [[1, 0.002], [2, 0.001], [3, 0.0005]]\n",
        ),
        (
            "ul_standard_guaranteed_gpv_2025Q1.toml",
            "bundle_id = \"ul_standard_guaranteed_gpv_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.03\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n",
        ),
        (
            "ul_standard_altmin_2025Q1.toml",
            "bundle_id = \"ul_standard_altmin_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.035\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [[mortality.adjustments]]\nname = \"AltMin\"\ntype = \"overall_factor\"\nvalue = 1.50\n",
        ),
        (
            "fixed_statutory_1980cso_4pct.toml",
            "bundle_id = \"fixed_statutory_1980cso_4pct\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.04\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"1980_cso_male_alb\"\n",
        ),
        (
            "par_wl_dividend_2025Q1.toml",
            "bundle_id = \"par_wl_dividend_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.045\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [dividend]\ninterest_spread = 0.0050\naccumulation_spread = 0.0100\n\
             [[expenses.categories]]\nname = \"acquisition\"\ndeferrable = true\naccount = \"unassigned\"\n\
             [expenses.categories.columns.at_issue]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
             [[expenses.categories.durations]]\nfrom = 1\nat_issue = 300.0\npct_first_year_premium = 0.015\n\
             [[expenses.categories]]\nname = \"maintenance\"\ndeferrable = false\naccount = \"unassigned\"\n\
             [expenses.categories.columns.per_policy]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
             [[expenses.categories.durations]]\nfrom = 1\nper_policy = 80.0\npct_paid_premium = 0.02\n",
        ),
        (
            "pricing_2025Q1.toml",
            "bundle_id = \"pricing_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.045\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [behavior.lapse.base]\ntable = \"lapse_short\"\n\
             [behavior.lapse.shock]\npolicy_year = 11\nmultiplier = 2.50\n\
             [behavior.lapse.dynamic]\ntype = \"itm_sensitive\"\nformula = \"max(0.0, (credited_rate - competitor_rate) * sensitivity)\"\n\
             [behavior.premium_funding]\npattern = \"PayToTarget\"\npersistency = { table = \"premium_persistency_2025\" }\nlapse_prevention_top_up = true\n\
             [credited_rate]\nstrategy = \"SpreadOffEarned\"\nspread = 0.015\ncap = 0.080\nsmoothing_lag_months = 3\n",
        ),
        (
            "ul_naer_demo_be_2025Q1.toml",
            "bundle_id = \"ul_naer_demo_be_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.045\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [earned_rate]\nmode = \"naer\"\ngross_yield = \"from_portfolio\"\n\
             default_charge = 0.0010\nexpense_charge = 0.0010\n\
             [earned_rate.new_money]\nrating = \"A\"\ntenor_months = 120\nspread_bps = 90.0\n\
             [earned_rate.runoff]\nhorizon_months = 84\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [[mortality.adjustments]]\nname = \"BE\"\ntype = \"overall_factor\"\nvalue = 0.85\n\
             [behavior.lapse.base]\ntable = \"lapse_simple\"\n",
        ),
        (
            "vm20_statutory_2025Q1.toml",
            "bundle_id = \"vm20_statutory_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.0425\n\
             [inflation]\nmode = \"Scenario\"\nbase_date = \"2025-01-01\"\nreal_rate = 0.02\nmargin = 0.0025\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [[mortality.adjustments]]\nname = \"Exp\"\ntype = \"overall_factor\"\nvalue = 0.92\n\
             [[mortality.adjustments]]\nname = \"Margin\"\ntype = \"overall_factor\"\nvalue = 1.05\n\
             [behavior.lapse.base]\ntable = \"lapse_base\"\n\
             [[behavior.lapse.base.adjustments]]\nname = \"Margin\"\ntype = \"overall_factor\"\nvalue = 0.85\n\
             [[expenses.categories]]\nname = \"acquisition\"\ndeferrable = true\n\
             [expenses.categories.columns.at_issue]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
             [[expenses.categories.durations]]\nfrom = 1\nat_issue = 325.0\n\
             [[expenses.categories.adjustments]]\nname = \"Margin\"\ntype = \"overall_factor\"\nvalue = 1.05\n\
             [[expenses.categories]]\nname = \"maintenance\"\ndeferrable = false\n\
             [expenses.categories.columns.per_policy]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
             [expenses.categories.columns.per_death]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
             [expenses.categories.columns.per_surrender]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
             [[expenses.categories.durations]]\nfrom = 1\nper_policy = 90.0\npct_paid_premium = 0.02\nper_death = 450.0\nper_surrender = 75.0\n\
             [[expenses.categories.adjustments]]\nname = \"Margin\"\ntype = \"overall_factor\"\nvalue = 1.05\n\
             [[commissions.categories]]\nname = \"first_year\"\ndeferrable = true\naccount = \"unassigned\"\n\
             [[commissions.categories.durations]]\nfrom = 1\npct_premium_up_to_target = 0.55\npct_premium_over_target = 0.03\n\
             [[commissions.categories.durations]]\nfrom = 2\n\
             [[commissions.categories]]\nname = \"renewal\"\ndeferrable = false\naccount = \"unassigned\"\n\
             [[commissions.categories.durations]]\nfrom = 1\n\
             [[commissions.categories.durations]]\nfrom = 2\npct_premium_up_to_target = 0.05\npct_premium_over_target = 0.02\n\
             [[commissions.categories.durations]]\nfrom = 11\npct_paid_premium = 0.005\n",
        ),
        (
            "va_growth_best_estimate_2025Q1.toml",
            "bundle_id = \"va_growth_best_estimate_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.045\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2012_iam_basic_anb\"\nimprovement = { scale = \"scale_g2\", base_year = 2012 }\n\
             [behavior.lapse.base]\ntable = \"lapse_simple\"\n[behavior.withdrawals]\nutilization = 0.50\n",
        ),
        (
            "va_us_s_best_estimate.toml",
            "bundle_id = \"va_us_s_best_estimate\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.045\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2012_iam_basic_anb\"\nimprovement = { scale = \"scale_g2\", base_year = 2012 }\n\
             [behavior.lapse.base]\ntable = \"lapse_simple\"\n[behavior.withdrawals]\nutilization = 0.0\n",
        ),
        (
            "vamc_va_best_estimate_2014.toml",
            "bundle_id = \"vamc_va_best_estimate_2014\"\neffective_start = \"2014-06-01\"\n\
             [discount]\nrate = 0.035\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"1996_iam\"\n[behavior.lapse.base]\ntable = \"lapse_zero\"\n\
             [behavior.withdrawals]\nutilization = 0.0\n",
        ),
        (
            "gul_lifetime_statutory_2025Q1.toml",
            "bundle_id = \"gul_lifetime_statutory_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.04\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [[mortality.adjustments]]\nname = \"Exp\"\ntype = \"overall_factor\"\nvalue = 0.95\n\
             [[mortality.adjustments]]\nname = \"Margin\"\ntype = \"overall_factor\"\nvalue = 1.05\n",
        ),
        (
            "gul_lifetime_best_estimate_2025Q1.toml",
            "bundle_id = \"gul_lifetime_best_estimate_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.0425\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [[mortality.adjustments]]\nname = \"BE\"\ntype = \"overall_factor\"\nvalue = 0.80\n\
             [behavior.lapse.base]\ntable = \"lapse_base\"\n",
        ),
        (
            "gul_lifetime_guaranteed_gpv_2025Q1.toml",
            "bundle_id = \"gul_lifetime_guaranteed_gpv_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.035\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n",
        ),
        (
            "gul_lifetime_altmin_2025Q1.toml",
            "bundle_id = \"gul_lifetime_altmin_2025Q1\"\neffective_start = \"2025-01-01\"\n\
             [discount]\nrate = 0.035\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
             [mortality]\ntable = \"2024_cso\"\n\
             [[mortality.adjustments]]\nname = \"AltMin\"\ntype = \"overall_factor\"\nvalue = 1.50\n",
        ),
    ];
    for (file, body) in bundles {
        write_file(&data.join("assumptions/use-cases").join(file), body);
    }
    write_file(
        &data.join("assumption-components/mortality/standard_2024.toml"),
        "name = \"standard_mortality_2024\"\ntable = \"2024_cso\"\n",
    );
    write_file(
        &data.join("assumption-components/lapse/ul_family_base.toml"),
        "name = \"ul_lapse_base\"\ntable = \"lapse_base\"\n",
    );
    write_file(
        &data.join("projection-assumptions/ul_loans_utilization.toml"),
        "loan_utilization_rate = 0.25\n",
    );
    write_file(
        &data.join("projection-assumptions/solve_endowment.toml"),
        "premium_strategy = { kind = \"solve_to_maturity\" }\n",
    );

    // 5. Clean-room products.
    let ul_standard_toml = r#"
corridor_factors_table = "corridor_factors"
[product]
product_id = "UL_Synthetic_Standard"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04
[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12
[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"
[[charges]]
name = "premium_load"
amount = 0.05
guaranteed_amount = 0.06
frequency = "PerPremium"
basis = "PercentOfPremium"
[[charges]]
name = "unit_load"
amount = 0.25
guaranteed_amount = 0.40
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.35, 0.30, 0.25]
guaranteed_schedule = [0.60, 0.55, 0.50, 0.45, 0.40]
[basic_no_lapse_guarantee]
period_months = 60
minimum_monthly_premium_table = "ul_standard_mmp"
[surrender_schedule]
is_percentage = true
charges = [0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]
[[rate_table_mappings]]
role = "coi"
table = "coi"
[[rate_table_mappings]]
role = "unit_load"
table = "unit_load"
[[valuation_bases]]
name = "statutory"
method = "ul_crvm_model_reg"
assumption_set = "ul_standard_statutory_2025Q1"
[[valuation_bases]]
name = "tax"
tax_multiplier = 0.925
derived_from = "statutory"
[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "ul_standard_best_estimate_2025Q1"
[[valuation_bases]]
name = "guaranteed_gpv"
method = "gpv_guaranteed_continue_premiums_floored"
assumption_set = "ul_standard_guaranteed_gpv_2025Q1"
[[valuation_bases]]
name = "alt_min_1980_cso"
assumption_set = "ul_standard_altmin_2025Q1"
[tax_qualification]
enabled = true
test = "CVAT"
cvat_nsp_table = "cvat_nsp_2001cso"
statutory_interest_rate = 0.04
mortality_basis = "2001_CSO"
"#;
    write_file(&data.join("products/ul_standard.toml"), ul_standard_toml);
    let loan_header = |pid: &str, conv: &str| {
        ul_standard_toml
            .replace(
                "product_id = \"UL_Synthetic_Standard\"",
                &format!(
                    "product_id = \"{pid}\"\ncycle_steps = [\"ApplyLapse\", \"EnforceTaxLimits\", \"ApplyPremium\", \"DeductExpenseCharges\", \"CalculateDeathBenefit\", \"CalculateNAAR\", \"DeductCOI\", \"CreditInterest\", \"MaintainPolicyLoan\", \"ApplyMortality\", \"CalculateSurrenderValue\", \"Evaluate7702\", \"RecordEndOfPeriod\"]"
                ),
            )
            + &format!(
                "\n[policy_loan]\nloan_interest_rate = 0.06\nloan_credited_rate = 0.04\ninterest_convention = \"{conv}\"\n"
            )
    };
    write_file(
        &data.join("products/ul_standard_loan.toml"),
        &loan_header("UL_2025_Standard_Loan", "Arrears"),
    );
    write_file(
        &data.join("products/ul_standard_loan_advance.toml"),
        &loan_header("UL_2025_Standard_Loan_Advance", "Advance"),
    );
    write_file(
        &data.join("products/ul_naer_demo.toml"),
        r#"
corridor_factors_table = "corridor_factors"
[product]
product_id = "ul_naer_demo"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04
[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12
[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"
[[charges]]
name = "premium_load"
amount = 0.05
guaranteed_amount = 0.06
frequency = "PerPremium"
basis = "PercentOfPremium"
[[charges]]
name = "unit_load"
amount = 0.25
guaranteed_amount = 0.40
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.35, 0.30, 0.25]
guaranteed_schedule = [0.60, 0.55, 0.50, 0.45, 0.40]
[surrender_schedule]
is_percentage = true
charges = [0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]
[[rate_table_mappings]]
role = "coi"
table = "coi"
[[rate_table_mappings]]
role = "unit_load"
table = "unit_load"
[[valuation_bases]]
name = "best_estimate"
method = "naer_demo_be_current"
assumption_set = "ul_naer_demo_be_2025Q1"
[tax_qualification]
enabled = true
test = "CVAT"
cvat_nsp_table = "cvat_nsp_2001cso"
statutory_interest_rate = 0.04
mortality_basis = "2001_CSO"
"#,
    );
    let mat_toml = ul_standard_toml
        .replace(
            "corridor_factors_table = \"corridor_factors\"",
            "corridor_factors_table = \"corridor_factors\"\nmaturity_age = 95",
        )
        .replace(
            "product_id = \"UL_Synthetic_Standard\"",
            "product_id = \"UL_2025_MaturityDemo\"",
        )
        .replace("name = \"statutory\"", "name = \"statutory_model_reg\"")
        .replace(
            "derived_from = \"statutory\"",
            "derived_from = \"statutory_model_reg\"",
        )
        + r#"
[[valuation_bases]]
name = "statutory_no_deficiency"
method = "ul_crvm_no_deficiency"
assumption_set = "ul_standard_statutory_2025Q1"
[[valuation_bases]]
name = "vm20_dr"
method = "vm20_deterministic_reserve"
assumption_set = "vm20_statutory_2025Q1"
[[valuation_bases]]
name = "vm20_sr"
method = "vm20_stochastic_reserve"
assumption_set = "vm20_statutory_2025Q1"
[[valuation_bases]]
name = "vm20_reported"
method = "vm20_reported_max_npr_dr_sr"
assumption_set = "vm20_statutory_2025Q1"
[[valuation_bases]]
name = "vm20_npr_2017_cso"
assumption_set = "vm20_statutory_2025Q1"
"#;
    write_file(&data.join("products/ul_maturity_demo.toml"), &mat_toml);
    write_file(
        &data.join("products/gul_lifetime.toml"),
        r#"
corridor_factors_table = "corridor_factors"
[product]
product_id = "GUL_2025_Lifetime"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.03
[constraints]
issue_age = [25, 85]
face_amount = [50_000.0, 5_000_000.0]
db_options = ["LevelA"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12
[[charges]]
name = "policy_fee"
amount = 60.0
frequency = "Annual"
basis = "Flat"
[[charges]]
name = "premium_load"
amount = 0.03
guaranteed_amount = 0.04
frequency = "PerPremium"
basis = "PercentOfPremium"
[[charges]]
name = "unit_load"
amount = 0.15
guaranteed_amount = 0.25
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.20, 0.18, 0.15]
guaranteed_schedule = [0.30, 0.28, 0.25]
[surrender_schedule]
is_percentage = true
charges = [0.08, 0.06, 0.04, 0.02, 0.01]
[[rate_table_mappings]]
role = "coi"
table = "coi"
[[valuation_bases]]
name = "statutory"
method = "ag38_section_8d_model_reg"
assumption_set = "gul_lifetime_statutory_2025Q1"
[[valuation_bases]]
name = "tax"
tax_multiplier = 0.925
derived_from = "statutory"
[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "gul_lifetime_best_estimate_2025Q1"
[[valuation_bases]]
name = "guaranteed_gpv"
method = "gpv_guaranteed_continue_premiums_floored"
assumption_set = "gul_lifetime_guaranteed_gpv_2025Q1"
[[valuation_bases]]
name = "alt_min_1980_cso"
assumption_set = "gul_lifetime_altmin_2025Q1"
[enhanced_no_lapse_guarantee]
enabled = true
guarantee_period = "to_maturity"
catch_up_allowed = false
test_frequency = "PremiumDate"
accumulate_with_interest = true
accumulation_rate = 0.03
schedule_table = "nlg_required_premium_gul_2025"
"#,
    );
    write_file(
        &data.join("products/iul_accumulation.toml"),
        r#"
cycle_steps = [
    "EnforceTaxLimits", "ApplyPremium", "DeductExpenseCharges", "CreditInterest",
    "CalculateDeathBenefit", "CalculateNAAR", "DeductCOI", "ApplyMortality",
    "ApplyLapse", "CalculateSurrenderValue", "RecordEndOfPeriod",
]
corridor_factors_table = "corridor_factors"
[product]
product_id = "IUL_Synthetic_Accumulation"
product_code = "UL_BASIC"
coi_rate_convention = "UnearnedCompound"
guaranteed_interest_rate = 0.0
[constraints]
issue_age = [20, 70]
face_amount = [100_000.0, 20_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 1
[indexed_crediting]
holding_rate = 0.025
buy_in_delay_months = 1
charge_deduction = "pro_rata"
index_map = { SP500 = "equity" }
[[indexed_crediting.strategies]]
name = "sp500_cap"
index = "SP500"
term_months = 12
cap = 0.085
participation = 1.0
floor = 0.0
allocation = 1.0
[[charges]]
name = "policy_fee"
amount = 150.0
frequency = "Annual"
basis = "Flat"
[[rate_table_mappings]]
role = "coi"
table = "coi"
[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "ul_standard_best_estimate_2025Q1"
"#,
    );

    // 6. Clean-room scenarios, config, and inforce fixtures.
    let (n_scen, n_per) = (11usize, 360usize);
    for (name, base) in [
        ("UST_3m.csv", 0.025),
        ("UST_1y.csv", 0.030),
        ("UST_2y.csv", 0.035),
        ("UST_5y.csv", 0.042),
        ("UST_10y.csv", 0.050),
        ("UST_30y.csv", 0.060),
    ] {
        let rows: Vec<Vec<f64>> = (0..n_scen)
            .map(|s| {
                (0..n_per)
                    .map(|p| {
                        (base + s as f64 * 0.001 + 0.005 * (p as f64 * 0.05 + s as f64 * 0.3).sin())
                            .max(0.001)
                    })
                    .collect()
            })
            .collect();
        write_airg_csv(&data.join("scenarios/airg-sample").join(name), &rows);
    }
    let eq_rows: Vec<Vec<f64>> = (0..n_scen)
        .map(|s| {
            let mut idx = 1.0;
            (0..n_per)
                .map(|p| {
                    idx *= 1.0 + 0.005 + 0.01 * (p as f64 * 0.1 + s as f64 * 0.4).sin();
                    idx
                })
                .collect()
        })
        .collect();
    write_airg_csv(&data.join("scenarios/airg-sample/AGGR.csv"), &eq_rows);
    // Clean-room CIR/GBM presets and 20x360 real-world VA scenarios spanning bull/bear regimes.
    write_file(
        &data.join("scenarios/cir_test_set.toml"),
        "correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]\n\
         initial_factors = [0.03, 0.01, 0.005]\ncredit_spread = 0.01\n\
         projection_months = 360\nnum_scenarios = 16\nseed = 20260530\n\
         tenors = [3, 12, 24, 60, 120, 360]\n\
         factors = [\n  { kappa = 0.1, theta = 0.03, sigma = 0.02 },\n\
           { kappa = 0.5, theta = 0.01, sigma = 0.01 },\n\
           { kappa = 1.0, theta = 0.005, sigma = 0.005 },\n]\n",
    );
    write_file(
        &data.join("scenarios/va_rn_benchmark.toml"),
        "correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]\n\
         initial_factors = [0.020, 0.008, 0.004]\ncredit_spread = 0.01\n\
         projection_months = 720\nnum_scenarios = 1000\nseed = 20250101\n\
         tenors = [3, 12, 24, 60, 120, 360]\nmeasure = \"risk_neutral\"\n\
         [[factors]]\nkappa = 0.15\ntheta = 0.025\nsigma = 0.015\n\
         [[factors]]\nkappa = 0.5\ntheta = 0.012\nsigma = 0.010\n\
         [[factors]]\nkappa = 1.0\ntheta = 0.008\nsigma = 0.005\n\
         [equity]\nmu = 0.03\nsigma = 0.16\ninitial_value = 1.0\ncorrelation_with_factors = [-0.15, 0.0, 0.0]\n\
         [floor]\nmode = \"full_truncation\"\n[curve_construction]\nmode = \"independent\"\n",
    );
    let rw_scen = 20usize;
    for (name, base) in [
        ("UST_3m.csv", 0.020),
        ("UST_1y.csv", 0.025),
        ("UST_2y.csv", 0.030),
        ("UST_5y.csv", 0.036),
        ("UST_10y.csv", 0.042),
        ("UST_30y.csv", 0.048),
    ] {
        let rows: Vec<Vec<f64>> = (0..rw_scen)
            .map(|s| {
                let tilt = -0.012 + 0.0014 * s as f64;
                (0..n_per)
                    .map(|p| {
                        (base
                            + tilt
                            + 0.009 * (p as f64 * 0.08 + s as f64 * 0.7).sin()
                            + 0.004 * (p as f64 * 0.23 - s as f64 * 0.4).cos())
                        .clamp(0.005, 0.085)
                    })
                    .collect()
            })
            .collect();
        write_airg_csv(&data.join("scenarios/va-rw-sample").join(name), &rows);
    }
    for (name, vol, phase) in [("AGGR.csv", 0.032, 0.0), ("US.csv", 0.026, 0.6)] {
        let rows: Vec<Vec<f64>> = (0..rw_scen)
            .map(|s| {
                let drift = (-0.20 + 0.02 * s as f64) / 12.0;
                let mut idx = 1.0;
                (0..n_per)
                    .map(|p| {
                        let r = drift + vol * (p as f64 * 0.37 + s as f64 * 1.1 + phase).sin();
                        idx *= r.exp();
                        idx
                    })
                    .collect()
            })
            .collect();
        write_airg_csv(&data.join("scenarios/va-rw-sample").join(name), &rows);
    }

    write_file(
        &data.join("configs/policy_loans_block.json"),
        r#"{
  "run_name": "policy_loans_block",
  "projection_date": "2026-01-01",
  "contract_file": "inforce/policy_loans_policies.csv",
  "projection_months": 24,
  "asset_model": "bond_portfolio",
  "parallel": true,
  "premium_factor": 0.01,
  "product_mappings": "../config/product_mappings.toml",
  "holdings_file": "inforce/nport_sample_holdings.csv",
  "par_wl_opening": {
    "PAR_WL_DEMO_LOAN": {
      "interest_rate": 0.05, "expense_per_unit": 0.0002, "deposit_rate": 0.04,
      "ytd_income": 0.0, "ytd_base": 0.0, "ytd_expected_expense": 0.0, "ytd_actual_expense": 0.0
    }
  }
}"#,
    );
    write_file(
        &data.join("inforce/policy_loans_policies.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date,loan_balance,loan_accrued_interest,loan_rate,loaned_fund_spread,fund_value,premium_offset,div_cash,div_premium_reduction,div_accumulate,div_pua,div_oyt,pua_face,div_accumulation,div_pr_deposit,oyt_amount,div_base_interest,div_base_mortality,div_base_expense,div_pua_interest,div_pua_mortality\n\
         9401,WL_20PAY_LOAN,35,M,NS,250000,4200,Annual,2026-01-01,,,,,,,,,,,,,,,,,,,,\n\
         9402,WL_20PAY_LOAN,50,F,PF,100000,3100,Monthly,2016-05-01,12000,300,,,,,,,,,,,,,,,,,,\n\
         9403,WL_20PAY_LOAN,45,M,NS,200000,4800,Annual,2019-05-01,3000,0,0.05,,,,,,,,,,,,,,,,,\n\
         9501,ISWL_NP_LOAN,35,M,NS,250000,4200,Annual,2026-01-01,,,,,0,false,,,,,,,,,,,,,,\n\
         9502,ISWL_NP_LOAN,50,F,PF,100000,3100,Monthly,2016-05-01,2000,50,0.07,0.01,18000,false,,,,,,,,,,,,,,\n\
         9601,PAR_WL_DEMO_LOAN,55,M,NS,100000,4100,Annual,2014-07-01,10000,200,,,,,0,0,1,0,0,0,9000,0,0,0.0018,0.0016,0.0001,0.0045,0.0012\n\
         9602,PAR_WL_DEMO_LOAN,45,M,NS,150000,3300,Annual,2018-09-01,25500,0,0.09,,,,0,1,0,0,0,0,0,400,0,0.0012,0.0015,0.0002,0.0038,0.0010\n",
    );
    write_file(
        &data.join("configs/iswl_block.json"),
        r#"{
  "run_name": "iswl_block",
  "projection_date": "2026-01-01",
  "contract_file": "inforce/iswl_policies.csv",
  "projection_months": 24,
  "asset_model": "bond_portfolio",
  "parallel": true,
  "premium_factor": 0.01,
  "product_mappings": "../config/product_mappings.toml",
  "holdings_file": "inforce/nport_sample_holdings.csv"
}"#,
    );
    write_file(
        &data.join("inforce/iswl_policies.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date,fund_value,premium_offset\n\
         9206,ISWL_UL,70,M,SM,100000,2000,Annual,2016-02-01,1000,false\n",
    );
    let mut yrt = Vec::new();
    for age in 20..=70u32 {
        yrt.push(format!(
            "{:.5}",
            (0.0005 * 1.11_f64.powi((age - 20) as i32)).min(0.2)
        ));
    }
    write_file(
        &data.join("reinsurance/example.toml"),
        &format!(
            "[[treaties]]\ntreaty_type = \"coinsurance\"\ntreaty_id = \"COINS_001\"\n\
             ceded_percentage = 0.30\ncommission_rate = 0.10\neffective_date = \"2024-01-01\"\n\
             [[treaties]]\ntreaty_type = \"yrt\"\ntreaty_id = \"YRT_001\"\n\
             retention = 100000.0\nmin_age = 20\neffective_date = \"2024-01-01\"\n\
             yrt_rates = [{}]\n\
             [[assignments]]\ntreaty_id = \"COINS_001\"\nproduct_codes = [\"ul_standard\"]\n\
             [[assignments]]\ntreaty_id = \"YRT_001\"\nproduct_codes = [\"TERM_20\"]\n",
            yrt.join(", ")
        ),
    );

    write_file(
        &data.join("inforce/nport_sample_holdings.csv"),
        "cusip,description,asset_class,naic_designation,par_value,coupon_rate,maturity_date,book_value,fair_value,accrued_interest\n\
         SYNTH0001,\"US TREASURY SYNTH 2034\",USGovt,1,1500000000,4.00,15-FEB-2034,1495000000,1495000000,0\n\
         SYNTH0002,\"US TREASURY SYNTH 2036\",USGovt,1,1400000000,4.25,15-NOV-2036,1410000000,1410000000,0\n\
         SYNTH0003,\"US TREASURY SYNTH 2031\",USGovt,1,1200000000,3.75,15-AUG-2031,1190000000,1190000000,0\n\
         SYNTH0004,\"US TREASURY SYNTH 2040\",USGovt,1,1000000000,4.50,15-MAY-2040,1005000000,1005000000,0\n\
         SYNTH0005,\"IG CORP SYNTH A 2033\",USCorp,1,800000000,5.00,01-MAR-2033,795000000,795000000,0\n\
         SYNTH0006,\"IG CORP SYNTH B 2035\",USCorp,1,750000000,5.25,01-SEP-2035,748000000,748000000,0\n\
         SYNTH0007,\"IG CORP SYNTH C 2029\",USCorp,2,600000000,4.85,15-JUN-2029,598000000,598000000,0\n\
         SYNTH0008,\"IG CORP SYNTH D 2038\",USCorp,2,500000000,5.40,15-DEC-2038,497000000,497000000,0\n",
    );

    // 7. Clean-room contracts, blocks, VA benchmark subset, and sample_runs for engine_integration.rs.
    let mut contracts_csv =
        String::from("policy_id,product_id,issue_age,gender,risk_class,face_amount\n");
    for i in 1..=40u32 {
        let age = 20 + (i * 7) % 58;
        let gender = if i % 2 == 0 { "F" } else { "M" };
        let rc = if i % 3 == 0 { "SM" } else { "NS" };
        let face = 60_000 + ((i * 37) % 440) * 1_000;
        contracts_csv.push_str(&format!("{i},ul_standard,{age},{gender},{rc},{face}\n"));
    }
    write_file(&data.join("contracts/contracts.csv"), &contracts_csv);
    write_file(
        &data.join("contracts/naer_demo.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
         1,ul_naer_demo,45,M,NS,250000,3000,Annual,2025-01-01\n\
         2,ul_naer_demo,55,F,NS,500000,6000,Annual,2025-01-01\n\
         3,ul_naer_demo,60,M,NS,300000,4500,Annual,2025-01-01\n",
    );
    let mut stress_c =
        String::from("policy_id,product_id,issue_age,gender,risk_class,face_amount\n");
    let mut stress_b = String::from(
        "policy_id,bucket_seq,bucket_kind,value,credited_rate_annual,segment_id,deposit_value,deposit_month,term_months,cap,par_rate,floor,index_id,settled\n",
    );
    for i in 1..=100u32 {
        let age = 31 + (i - 1) % 30;
        let g = if i % 2 == 0 { "F" } else { "M" };
        let face = 100_000 + ((i - 1) % 5) * 50_000;
        stress_c.push_str(&format!("{i},ul_standard,{age},{g},NS,{face}\n"));
        stress_b.push_str(&format!("{i},1,FixedAccount,15000,0.045,,,,,,,,,\n"));
    }
    write_file(&data.join("contracts/stress_liquidation.csv"), &stress_c);
    write_file(
        &data.join("inforce/stress_liquidation_buckets.csv"),
        &stress_b,
    );
    write_file(
        &data.join("inforce/ul_loans_policies.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date,loan_balance,loan_accrued_interest\n\
         9701,ul_standard_loan,40,M,NS,250000,3000,Monthly,2026-01-01,,\n\
         9702,ul_standard_loan,50,F,PF,500000,6000,Monthly,2018-05-01,4000,150\n\
         9703,ul_standard_loan,55,M,NS,200000,1500,Monthly,2019-03-01,9650,0\n\
         9704,ul_standard_loan_advance,40,F,NS,250000,3000,Monthly,2026-01-01,,\n\
         9705,ul_standard_loan_advance,48,M,PF,400000,5000,Monthly,2017-09-01,3000,\n",
    );
    write_file(
        &data.join("inforce/ul_loans_buckets.csv"),
        "policy_id,bucket_seq,bucket_kind,value,credited_rate_annual,segment_id,deposit_value,deposit_month,term_months,cap,par_rate,floor,index_id,settled,asset_class\n\
         9702,1,FixedAccount,30000.00,0.04,,,,,,,,,\n\
         9703,1,FixedAccount,10000.00,0.04,,,,,,,,,\n\
         9705,1,FixedAccount,20000.00,0.04,,,,,,,,,\n",
    );
    write_file(
        &data.join("configs/ul_loans_block.json"),
        "{\"run_name\":\"ul_loans_block\",\"projection_date\":\"2026-01-01\",\"contract_file\":\"inforce/ul_loans_policies.csv\",\"buckets_file\":\"inforce/ul_loans_buckets.csv\",\"projection_months\":24,\"asset_model\":\"bond_portfolio\",\"parallel\":true,\"premium_factor\":0.01,\"holdings_file\":\"inforce/nport_sample_holdings.csv\",\"projection_assumptions\":\"projection-assumptions/ul_loans_utilization.toml\",\"product_mappings\":\"../config/product_mappings.toml\"}\n",
    );
    write_file(
        &data.join("inforce/term_policies.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n\
         9001,TERM_20,35,M,NS,500000,650,Annual,2026-01-01\n\
         9002,TERM_20,45,F,PF,250000,520,Monthly,2024-03-01\n\
         9003,TERM_20,55,M,NS,1000000,3900,Quarterly,2021-07-01\n\
         9004,TERM_20,30,F,NS,300000,240,Semi-Annual,2026-01-01\n\
         9005,TERM_20,40,M,PF,750000,900,Annual,2018-01-01\n",
    );
    write_file(
        &data.join("configs/term_block.json"),
        "{\"run_name\":\"term_block\",\"projection_date\":\"2026-01-01\",\"contract_file\":\"inforce/term_policies.csv\",\"projection_months\":24,\"asset_model\":\"bond_portfolio\",\"parallel\":true,\"premium_factor\":0.01,\"product_mappings\":\"../config/product_mappings.toml\",\"holdings_file\":\"inforce/nport_sample_holdings.csv\"}\n",
    );
    write_file(
        &data.join("inforce/va_benchmark_all19_policies.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date,va_maturity_date,va_gmdb_base,va_gmwb_base,va_gmwb_balance,va_gmab_base,va_gmmb_base,va_gmib_base,va_rollup_rate,va_wb_rate\n\
         10001,VAMC_DBRP,44,F,NS,0,200000.00,Annual,2010-01-01,2030-01-01,200000.00,0.00,0.00,0.00,0.00,0.00,,\n\
         10002,VAMC_DBRP,52,M,NS,0,150000.00,Annual,2012-04-01,2032-04-01,150000.00,0.00,0.00,0.00,0.00,0.00,,\n\
         10003,VAMC_WBRP,48,F,NS,0,180000.00,Annual,2011-01-01,2031-01-01,0.00,180000.00,180000.00,0.00,0.00,0.00,,0.05\n\
         10004,VAMC_WBRP,56,M,NS,0,220000.00,Annual,2013-07-01,2033-07-01,0.00,220000.00,220000.00,0.00,0.00,0.00,,0.05\n\
         10005,VAMC_DBWB,50,F,NS,0,250000.00,Annual,2012-01-01,2032-01-01,250000.00,250000.00,250000.00,0.00,0.00,0.00,,0.05\n\
         10006,VAMC_DBWB,60,M,NS,0,160000.00,Annual,2014-01-01,2034-01-01,160000.00,160000.00,160000.00,0.00,0.00,0.00,,0.05\n",
    );
    write_file(
        &data.join("inforce/va_benchmark_all19_buckets.csv"),
        "policy_id,bucket_seq,bucket_kind,value,credited_rate_annual,segment_id,deposit_value,deposit_month,term_months,cap,par_rate,floor,index_id,settled,asset_class\n\
         10001,1,SeparateAccount,80000.00,,,,,,,,,,,Equity\n\
         10001,2,SeparateAccount,40000.00,,,,,,,,,,,InternationalEquity\n\
         10001,3,SeparateAccount,40000.00,,,,,,,,,,,FixedIncome\n\
         10001,4,SeparateAccount,40000.00,,,,,,,,,,,MoneyMarket\n\
         10002,1,SeparateAccount,60000.00,,,,,,,,,,,Equity\n\
         10002,2,SeparateAccount,30000.00,,,,,,,,,,,InternationalEquity\n\
         10002,3,SeparateAccount,30000.00,,,,,,,,,,,FixedIncome\n\
         10002,4,SeparateAccount,30000.00,,,,,,,,,,,MoneyMarket\n\
         10003,1,SeparateAccount,72000.00,,,,,,,,,,,Equity\n\
         10003,2,SeparateAccount,36000.00,,,,,,,,,,,InternationalEquity\n\
         10003,3,SeparateAccount,36000.00,,,,,,,,,,,FixedIncome\n\
         10003,4,SeparateAccount,36000.00,,,,,,,,,,,MoneyMarket\n\
         10004,1,SeparateAccount,88000.00,,,,,,,,,,,Equity\n\
         10004,2,SeparateAccount,44000.00,,,,,,,,,,,InternationalEquity\n\
         10004,3,SeparateAccount,44000.00,,,,,,,,,,,FixedIncome\n\
         10004,4,SeparateAccount,44000.00,,,,,,,,,,,MoneyMarket\n\
         10005,1,SeparateAccount,100000.00,,,,,,,,,,,Equity\n\
         10005,2,SeparateAccount,50000.00,,,,,,,,,,,InternationalEquity\n\
         10005,3,SeparateAccount,50000.00,,,,,,,,,,,FixedIncome\n\
         10005,4,SeparateAccount,50000.00,,,,,,,,,,,MoneyMarket\n\
         10006,1,SeparateAccount,64000.00,,,,,,,,,,,Equity\n\
         10006,2,SeparateAccount,32000.00,,,,,,,,,,,InternationalEquity\n\
         10006,3,SeparateAccount,32000.00,,,,,,,,,,,FixedIncome\n\
         10006,4,SeparateAccount,32000.00,,,,,,,,,,,MoneyMarket\n",
    );
    write_file(
        &data.join("contracts/golden_audit_nb.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount\n1,ul_standard,45,M,NS,250000\n",
    );
    write_file(
        &data.join("contracts/golden_gmf_demo_nb.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n1,ul_maturity_demo,65,M,NS,100000,6000,,2025-01-01\n",
    );
    write_file(
        &data.join("contracts/golden_maturity_nb.csv"),
        "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n1,ul_maturity_demo,65,M,NS,250000,12000,,2025-01-01\n",
    );
    write_file(
        &data.join("sample_runs/golden_solve_run.json"),
        "{\"run_name\":\"golden_solve\",\"projection_date\":\"2025-01-01\",\"products\":[\"ul_standard\"],\"contract_file\":\"contracts/golden_audit_nb.csv\",\"projection_months\":240,\"asset_model\":\"simple\",\"parallel\":false,\"premium_factor\":0.0,\"credited_rate_override\":4.5,\"mortality_multiplier\":0.0,\"lapse_scale\":0.0,\"projection_assumptions\":\"projection-assumptions/solve_endowment.toml\",\"audit\":{\"sample_rate\":1.0,\"capture_calculation_trace\":true},\"tracestore\":{\"write_monthly_periods\":true,\"write_calculation_trace\":true,\"audit_source\":\"clickhouse\"}}\n",
    );
    write_file(
        &data.join("sample_runs/golden_audit_run.json"),
        "{\"run_name\":\"golden_audit\",\"projection_date\":\"2025-01-01\",\"products\":[\"ul_standard\"],\"contract_file\":\"contracts/golden_audit_nb.csv\",\"projection_months\":240,\"asset_model\":\"simple\",\"parallel\":false,\"premium_factor\":0.0144,\"credited_rate_override\":4.5,\"mortality_multiplier\":0.0,\"lapse_scale\":0.0,\"audit\":{\"sample_rate\":1.0,\"capture_calculation_trace\":true},\"tracestore\":{\"write_monthly_periods\":true,\"write_calculation_trace\":true,\"audit_source\":\"clickhouse\"}}\n",
    );
    let mat_cfg = |name: &str, cf: &str| {
        format!(
            "{{\"run_name\":\"{name}\",\"projection_date\":\"2025-01-01\",\"products\":[\"ul_maturity_demo\"],\"contract_file\":\"{cf}\",\"projection_months\":360,\"asset_model\":\"simple\",\"parallel\":false,\"premium_factor\":0.0,\"credited_rate_override\":4.5,\"mortality_multiplier\":0.0,\"lapse_scale\":0.0,\"inner_loop\":{{\"frequency\":\"monthly\",\"bases\":[\"statutory_model_reg\",\"statutory_no_deficiency\",\"vm20_dr\",\"vm20_sr\",\"vm20_reported\"],\"inner_loop_scenarios\":{{\"sets\":[{{\"name\":\"airg_2017_baseline\",\"source\":{{\"kind\":\"cir\",\"config\":\"scenarios/cir_test_set.toml\"}}}}]}}}},\"audit\":{{\"sample_rate\":1.0,\"capture_calculation_trace\":true}}}}\n"
        )
    };
    write_file(
        &data.join("sample_runs/golden_gmf_demo_run.json"),
        &mat_cfg("golden_gmf_demo", "contracts/golden_gmf_demo_nb.csv"),
    );
    write_file(
        &data.join("sample_runs/golden_maturity_run.json"),
        &mat_cfg("golden_maturity", "contracts/golden_maturity_nb.csv"),
    );
    let bench_cfg = "{\"run_name\":\"bench_742\",\"projection_date\":\"2025-01-01\",\"products\":[\"ul_standard\"],\"contract_file\":\"contracts/contracts_10k.csv\",\"projection_months\":360,\"asset_model\":\"bond_portfolio\",\"parallel\":true,\"use_gpu\":true,\"inner_loop\":{\"frequency\":\"annual\",\"bases\":[\"statutory\",\"best_estimate\",\"guaranteed_gpv\"],\"stochastic\":{\"num_scenarios\":1000,\"cte_level\":0.7,\"seed\":42,\"scenario_template_file\":\"scenarios/cir_test_set.toml\"}}}\n";
    write_file(
        &data.join("sample_runs/bench_742_nested_gpu_10k.json"),
        bench_cfg,
    );
    write_file(
        &data.join("sample_runs/bench_742_nested_gpu_100k.json"),
        bench_cfg,
    );

    tmp
}

pub fn synthetic_run_root() -> &'static Path {
    static ROOT: OnceLock<tempfile::TempDir> = OnceLock::new();
    ROOT.get_or_init(build_synthetic_run_root).path()
}

pub fn synthetic_data_dir() -> PathBuf {
    synthetic_run_root().join("data")
}
