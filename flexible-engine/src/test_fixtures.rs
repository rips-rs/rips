//! Clean-room synthetic test fixtures for `flexible-engine` (MIT OR Apache-2.0).
//!
//! Materializes a deterministic, closed-form data tree once per test binary
//! inside a `tempfile::TempDir` so unit tests do not depend on internal/SOA
//! datasets under `../data/`. Only `engine-keep` files are reused from the
//! repository: `../data/valuation-methods/library.toml`,
//! `../data/tables/corridor/corridor_factors.csv`,
//! `../data/tables/lapse/lapse_simple.csv`, and `../starter/data/`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tempfile::TempDir;

use crate::valuation_assumptions::ValuationAssumptionRegistry;
use crate::valuation_method::ValuationMethodLibrary;
use actuarial_math::common::RateTableRegistry;

struct FixtureRoot {
    _dir: TempDir,
    path: PathBuf,
}

static FIXTURES: OnceLock<FixtureRoot> = OnceLock::new();

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent dir");
    }
    fs::write(path, content).expect("write fixture file");
}

fn repo_data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../data")
}

/// Canonical starter-kit data directory (`../starter/data`).
pub(crate) fn starter_data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../starter/data")
}

fn categorical_set_toml(name: &str, header: &str) -> String {
    format!(
        "{header}\nname = \"{name}\"\ncategorical = [\"Gender\", \"Risk_Class\"]\n\
         [[table]]\nfile = \"table.csv\"\nGender = [\"M\", \"F\"]\n\
         Risk_Class = [\"SPF\", \"PF\", \"NS\", \"PSM\", \"SM\"]\n"
    )
}

fn build_mortality_csv() -> String {
    let mut csv = String::with_capacity(140_000);
    csv.push_str("Issue_Age,Policy_Year,Rate\n");
    for age in 20u32..=85 {
        for dur in 1u32..=105 {
            let x = (age + dur - 1) as f64;
            let q = (0.0003 + 0.00012 * (0.096 * (x - 20.0)).exp()).min(1.0);
            writeln!(csv, "{age},{dur},{q:.8}").unwrap();
        }
    }
    csv
}

fn build_coi_csv(scale: f64) -> String {
    let mut csv = String::with_capacity(140_000);
    csv.push_str("Issue_Age,Policy_Year,Rate\n");
    for age in 20u32..=85 {
        for dur in 1u32..=105 {
            let x = (age + dur - 1) as f64;
            let base = 1000.0 * 1.15 * (0.0003 + 0.00012 * (0.096 * (x - 20.0)).exp());
            let rate = (base * scale).min(500.0);
            writeln!(csv, "{age},{dur},{rate:.6}").unwrap();
        }
    }
    csv
}

fn build_unit_load_csv() -> String {
    let mut csv = String::with_capacity(32_000);
    csv.push_str("Issue_Age,Policy_Year,Rate\n");
    for age in 20u32..=85 {
        for dur in 1u32..=30 {
            writeln!(csv, "{age},{dur},0.25").unwrap();
        }
    }
    csv
}

const EXPENSE_TWO_CATEGORIES: &str = "\
[[expenses.categories]]\nname = \"acquisition\"\ndeferrable = true\n\
[expenses.categories.columns.at_issue]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
[[expenses.categories.durations]]\nfrom = 1\nat_issue = 250.0\n\
[[expenses.categories]]\nname = \"maintenance\"\ndeferrable = false\n\
[expenses.categories.columns.per_policy]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
[[expenses.categories.durations]]\nfrom = 1\nper_policy = 90.0\npct_paid_premium = 0.02\n";

fn simple_bundle(id: &str, discount: f64, inflation_rate: f64, extra: &str) -> String {
    let base_date = if inflation_rate > 0.0 {
        "base_date = \"2025-01-01\"\n"
    } else {
        ""
    };
    format!(
        "bundle_id = \"{id}\"\neffective_start = \"2025-01-01\"\n\
         [discount]\nrate = {discount}\n\
         [inflation]\nmode = \"Flat\"\nrate = {inflation_rate}\n{base_date}\
         [mortality]\ntable = \"synth_mort\"\n{extra}"
    )
}

fn adj_block(name: &str, factor: f64) -> String {
    format!(
        "[[mortality.adjustments]]\nname = \"{name}\"\ntype = \"overall_factor\"\nvalue = {factor}\n"
    )
}

fn init_fixtures() -> FixtureRoot {
    let dir = tempfile::tempdir().expect("create synthetic fixture tempdir");
    let root = dir.path().to_path_buf();
    let repo_data = repo_data_dir();

    // 1. Closed-form mortality, COI, and unit-load tables.
    write_file(
        &root.join("tables/mortality/synth_mort/set.toml"),
        &categorical_set_toml(
            "synth_mort",
            "# Closed-form Gompertz-Makeham synthetic mortality.",
        ),
    );
    write_file(
        &root.join("tables/mortality/synth_mort/table.csv"),
        &build_mortality_csv(),
    );
    write_file(
        &root.join("tables/coi/set.toml"),
        &categorical_set_toml("coi", "# Closed-form synthetic annual COI per $1,000 NAAR."),
    );
    write_file(&root.join("tables/coi/table.csv"), &build_coi_csv(1.0));
    write_file(
        &root.join("tables/coi_ulsg_guar/set.toml"),
        &categorical_set_toml(
            "coi_ulsg_guar",
            "# Synthetic lower guaranteed COI (0.35x coi).",
        ),
    );
    write_file(
        &root.join("tables/coi_ulsg_guar/table.csv"),
        &build_coi_csv(0.35),
    );
    write_file(
        &root.join("tables/expense/unit_load.csv"),
        &build_unit_load_csv(),
    );

    // 2. Copy engine-keep reference tables into the synthetic tables/ root.
    for rel in [
        "tables/corridor/corridor_factors.csv",
        "tables/lapse/lapse_simple.csv",
    ] {
        let dst = root.join(rel);
        fs::create_dir_all(dst.parent().unwrap()).expect("create copied table parent dir");
        fs::copy(repo_data.join(rel), &dst).expect("copy engine-keep table");
    }

    // 3. Clean-room assumption bundles (only synth_mort and lapse_simple).
    let vm20_margin = "[[expenses.categories.adjustments]]\nname = \"VM-20 §9 Expense Margin\"\ntype = \"overall_factor\"\nvalue = 1.05\n";
    let bundles: [(&str, String); 15] = [
        (
            "ul_standard_statutory_2025Q1.toml",
            simple_bundle(
                "ul_standard_statutory_2025Q1",
                0.0425,
                0.02,
                &format!(
                    "{}{EXPENSE_TWO_CATEGORIES}",
                    adj_block("Regulatory Margin", 1.05)
                ),
            ),
        ),
        (
            "ul_standard_best_estimate_2025Q1.toml",
            simple_bundle(
                "ul_standard_best_estimate_2025Q1",
                0.045,
                0.0,
                &format!(
                    "{}[behavior.lapse.base]\ntable = \"lapse_simple\"\n{EXPENSE_TWO_CATEGORIES}\
                     [[commissions.categories]]\nname = \"first_year\"\ndeferrable = true\naccount = \"unassigned\"\n\
                     [[commissions.categories.durations]]\nfrom = 1\npct_premium_up_to_target = 0.55\npct_premium_over_target = 0.03\n\
                     [[commissions.categories.durations]]\nfrom = 2\n\
                     [[commissions.categories]]\nname = \"renewal\"\ndeferrable = false\naccount = \"unassigned\"\n\
                     [[commissions.categories.durations]]\nfrom = 1\n\
                     [[commissions.categories.durations]]\nfrom = 2\npct_premium_up_to_target = 0.05\npct_premium_over_target = 0.02\n",
                    adj_block("Company Experience", 0.95)
                ),
            ),
        ),
        (
            "ul_standard_guaranteed_gpv_2025Q1.toml",
            simple_bundle("ul_standard_guaranteed_gpv_2025Q1", 0.04, 0.0, ""),
        ),
        (
            "ul_standard_nlg_2025Q1.toml",
            simple_bundle("ul_standard_nlg_2025Q1", 0.04, 0.0, ""),
        ),
        (
            "ul_standard_altmin_2025Q1.toml",
            simple_bundle(
                "ul_standard_altmin_2025Q1",
                0.035,
                0.0,
                &adj_block("Alt-Min Margin", 1.50),
            ),
        ),
        (
            "vul_custom_statutory_2025Q1.toml",
            simple_bundle("vul_custom_statutory_2025Q1", 0.0425, 0.0, ""),
        ),
        (
            "vul_custom_best_estimate_2025Q1.toml",
            simple_bundle("vul_custom_best_estimate_2025Q1", 0.045, 0.0, ""),
        ),
        (
            "vul_custom_guaranteed_gpv_2025Q1.toml",
            simple_bundle("vul_custom_guaranteed_gpv_2025Q1", 0.04, 0.0, ""),
        ),
        (
            "pricing_2025Q1.toml",
            simple_bundle(
                "pricing_2025Q1",
                0.05,
                0.02,
                &format!(
                    "[behavior.lapse.base]\ntable = \"lapse_simple\"\n[behavior.loans]\nutilization = 0.10\n{EXPENSE_TWO_CATEGORIES}[credited_rate]\nstrategy = \"SpreadOffEarned\"\nspread = 0.015\ncap = 0.08\n"
                ),
            ),
        ),
        (
            "vm20_statutory_2025Q1.toml",
            format!(
                "bundle_id = \"vm20_statutory_2025Q1\"\neffective_start = \"2025-01-01\"\n[discount]\nrate = 0.04\n[inflation]\nmode = \"Scenario\"\nbase_date = \"2025-01-01\"\nreal_rate = 0.015\nmargin = 0.0025\n[mortality]\ntable = \"synth_mort\"\n[[expenses.categories]]\nname = \"acquisition\"\ndeferrable = true\n[expenses.categories.columns.at_issue]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n[[expenses.categories.durations]]\nfrom = 1\nat_issue = 250.0\n{vm20_margin}[[expenses.categories]]\nname = \"maintenance\"\ndeferrable = false\n[expenses.categories.columns.per_policy]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n[[expenses.categories.durations]]\nfrom = 1\nper_policy = 90.0\npct_paid_premium = 0.02\n{vm20_margin}"
            ),
        ),
        (
            "whole_life_loans_best_estimate_2025Q1.toml",
            simple_bundle(
                "whole_life_loans_best_estimate_2025Q1",
                0.045,
                0.0,
                "[behavior.loans]\nutilization = 0.08\n",
            ),
        ),
        (
            "ulsg_reserve_demo_statutory_2025Q1.toml",
            simple_bundle(
                "ulsg_reserve_demo_statutory_2025Q1",
                0.0425,
                0.0,
                &format!(
                    "{}{}[[mortality.adjustments]]\nname = \"Selection Flat Extra\"\ntype = \"policy_year_offsets\"\noffsets = [[1, 0.002], [2, 0.001], [3, 0.0005]]\n",
                    adj_block("Company Experience", 0.92),
                    adj_block("Regulatory Margin", 1.05),
                ),
            ),
        ),
        (
            "ulsg_reserve_demo_altmin_2025Q1.toml",
            simple_bundle(
                "ulsg_reserve_demo_altmin_2025Q1",
                0.035,
                0.0,
                &adj_block("Conservative Uplift (1980 CSO Proxy)", 1.50),
            ),
        ),
        (
            "ulsg_xxx_deficiency_1980cso.toml",
            format!(
                "bundle_id = \"ulsg_xxx_deficiency\"\neffective_start = \"1980-01-01\"\neffective_end = \"2003-12-31\"\n\
                 [discount]\nrate = 0.035\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n[mortality]\ntable = \"synth_mort\"\n{}",
                adj_block("Conservative Uplift (1980 CSO Proxy)", 1.50),
            ),
        ),
        (
            "ulsg_xxx_deficiency_2001cso.toml",
            format!(
                "bundle_id = \"ulsg_xxx_deficiency\"\neffective_start = \"2004-01-01\"\n\
                 [discount]\nrate = 0.035\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n[mortality]\ntable = \"synth_mort\"\n{}\
                 [mortality.x_factor]\nfactors = [[1, 0.35], [2, 0.40], [3, 0.45], [4, 0.50], [5, 0.55], [6, 0.60], [7, 0.65], [8, 0.70], [9, 0.75], [10, 0.80], [11, 0.85], [12, 0.90], [13, 0.95], [14, 1.00]]\n",
                adj_block("Conservative Uplift (2001 CSO Proxy)", 1.20),
            ),
        ),
    ];
    for (file, body) in bundles {
        write_file(&root.join("assumptions/use-cases").join(file), &body);
    }

    // 4. Clean-room product definitions covering all core UL archetypes.
    for (file, body) in [
        ("ul_standard.toml", UL_STANDARD_TOML),
        ("ul_banded.toml", UL_BANDED_TOML),
        ("vul_custom.toml", VUL_CUSTOM_TOML),
        ("iul_accumulation.toml", IUL_ACCUMULATION_TOML),
        ("sul_survivorship.toml", SUL_SURVIVORSHIP_TOML),
        ("gul_lifetime.toml", GUL_LIFETIME_TOML),
        ("ulsg_reserve_demo.toml", ULSG_RESERVE_DEMO_TOML),
    ] {
        write_file(&root.join("products").join(file), body);
    }

    // 5. Illustrative synthetic scenario configs (non-NAIC/non-Conning).
    write_file(&root.join("scenarios/cir_test_set.toml"), CIR_TEST_SET_TOML);
    write_file(
        &root.join("scenarios/prescribed_vm20.toml"),
        PRESCRIBED_VM20_TOML,
    );

    FixtureRoot {
        _dir: dir,
        path: root,
    }
}

pub(crate) fn root() -> &'static Path {
    &FIXTURES.get_or_init(init_fixtures).path
}

pub(crate) fn tables_dir() -> PathBuf {
    root().join("tables")
}

pub(crate) fn assumptions_dir() -> PathBuf {
    root().join("assumptions")
}

pub(crate) fn products_dir() -> PathBuf {
    root().join("products")
}

pub(crate) fn cir_test_set_path() -> PathBuf {
    root().join("scenarios/cir_test_set.toml")
}

pub(crate) fn prescribed_vm20_path() -> PathBuf {
    root().join("scenarios/prescribed_vm20.toml")
}

pub(crate) fn method_library() -> ValuationMethodLibrary {
    ValuationMethodLibrary::from_directory(repo_data_dir().join("valuation-methods"))
        .expect("engine-keep valuation method library must load")
}

pub(crate) fn rate_table_registry() -> RateTableRegistry {
    RateTableRegistry::from_directory(tables_dir()).expect("synthetic rate tables must load")
}

pub(crate) fn assumption_registry() -> ValuationAssumptionRegistry {
    let mut reg = ValuationAssumptionRegistry::new();
    reg.load_directory(
        assumptions_dir(),
        crate::valuation_assumptions::AssumptionSource::Production,
    )
    .expect("synthetic assumption bundles must load");
    reg
}

const UL_STANDARD_TOML: &str = "\
corridor_factors_table = \"corridor_factors\"
[product]
product_id = \"UL_2025_Standard\"
product_code = \"UL_BASIC\"
coi_rate_convention = \"Compound\"
guaranteed_interest_rate = 0.04
[constraints]
issue_age = [20, 75]
face_amount = [50_000.0, 10_000_000.0]
db_options = [\"LevelA\", \"IncreasingB\"]
default_db_option = \"LevelA\"
premium_modes = [1, 12]
default_premium_mode = 1
[[charges]]
name = \"policy_fee\"\namount = 60.0\nfrequency = \"Annual\"\nbasis = \"Flat\"
[[charges]]
name = \"premium_load\"\namount = 0.05\nguaranteed_amount = 0.06\nfrequency = \"PerPremium\"\nbasis = \"PercentOfPremium\"
[[charges]]
name = \"unit_load\"\namount = 0.25\nfrequency = \"Monthly\"\nbasis = \"PerThousand\"
[surrender_schedule]
is_percentage = true
charges = [0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi\"
[[rate_table_mappings]]
role = \"unit_load\"\ntable = \"unit_load\"
[[valuation_bases]]
name = \"statutory\"\nmethod = \"ul_crvm_model_reg\"\nassumption_set = \"ul_standard_statutory_2025Q1\"
[[valuation_bases]]
name = \"tax\"\ntax_multiplier = 0.925\nderived_from = \"statutory\"
[[valuation_bases]]
name = \"best_estimate\"\nmethod = \"best_estimate_pv_continue_current\"\nassumption_set = \"ul_standard_best_estimate_2025Q1\"
[[valuation_bases]]
name = \"guaranteed_gpv\"\nmethod = \"gpv_guaranteed_continue_premiums_floored\"\nassumption_set = \"ul_standard_guaranteed_gpv_2025Q1\"
[[valuation_bases]]
name = \"alt_min_1980_cso\"\nassumption_set = \"ul_standard_altmin_2025Q1\"
";

const UL_BANDED_TOML: &str = "\
corridor_factors_table = \"corridor_factors\"
[product]
product_id = \"UL_2025_Banded\"\nproduct_code = \"UL_BASIC\"\ncoi_rate_convention = \"Compound\"\nguaranteed_interest_rate = 0.04
[constraints]
issue_age = [20, 75]\nface_amount = [50_000.0, 10_000_000.0]\ndb_options = [\"LevelA\", \"IncreasingB\"]\ndefault_db_option = \"LevelA\"\npremium_modes = [1, 12]\ndefault_premium_mode = 1
[[charges]]
name = \"policy_fee\"\namount = 60.0\nfrequency = \"Annual\"\nbasis = \"Flat\"
[[charges]]
name = \"premium_load\"\namount = 0.05\nguaranteed_amount = 0.06\nfrequency = \"PerPremium\"\nbasis = \"PercentOfPremium\"
[[charges]]
name = \"unit_load\"\namount = 0.25\nfrequency = \"Monthly\"\nbasis = \"PerThousand\"
[surrender_schedule]
is_percentage = true\ncharges = [0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi\"
[[rate_table_mappings]]
role = \"unit_load\"\ntable = \"unit_load\"
[[valuation_bases]]
name = \"statutory\"\nmethod = \"ul_crvm_model_reg\"\nassumption_set = \"ul_standard_statutory_2025Q1\"
[[valuation_bases]]
name = \"best_estimate\"\nmethod = \"best_estimate_pv_continue_current\"\nassumption_set = \"ul_standard_best_estimate_2025Q1\"
[[valuation_bases]]
name = \"guaranteed_gpv\"\nmethod = \"gpv_guaranteed_continue_premiums_floored\"\nassumption_set = \"ul_standard_guaranteed_gpv_2025Q1\"
[[valuation_bases]]
name = \"alt_min_1980_cso\"\nassumption_set = \"ul_standard_altmin_2025Q1\"
[[banded_coi.bands]]
upper_naar = 100_000.0\nrate_multiplier = 1.00\nkind = \"MultiplyBaseRate\"
[[banded_coi.bands]]
upper_naar = 500_000.0\nrate_multiplier = 0.95\nkind = \"MultiplyBaseRate\"
[[banded_coi.bands]]
rate_multiplier = 0.90\nkind = \"MultiplyBaseRate\"
";

const VUL_CUSTOM_TOML: &str = "\
cycle_steps = [\"EnforceTaxLimits\", \"ApplyPremium\", \"DeductExpenseCharges\", \"CreditInterest\", \"CalculateDeathBenefit\", \"CalculateNAAR\", \"DeductCOI\", \"ApplyMortality\", \"ApplyLapse\", \"CalculateSurrenderValue\", \"RecordEndOfPeriod\"]
[product]
product_id = \"VUL_2025_Growth\"\nproduct_code = \"UL_BASIC\"\ncoi_rate_convention = \"Compound\"\nguaranteed_interest_rate = 0.02
[constraints]
issue_age = [21, 75]\nface_amount = [100_000.0, 25_000_000.0]\ndb_options = [\"LevelA\", \"IncreasingB\"]\ndefault_db_option = \"IncreasingB\"\npremium_modes = [1]\ndefault_premium_mode = 1
[[charges]]
name = \"policy_fee\"\namount = 180.0\nfrequency = \"Annual\"\nbasis = \"Flat\"
[[charges]]
name = \"premium_load\"\namount = 0.05\nfrequency = \"PerPremium\"\nbasis = \"PercentOfPremium\"
[[charges]]
name = \"m_and_e\"\namount = 0.000625\nfrequency = \"Monthly\"\nbasis = \"PercentOfAV\"
[[charges]]
name = \"unit_load\"\namount = 0.30\nfrequency = \"Monthly\"\nbasis = \"PerThousand\"
[surrender_schedule]
is_percentage = true\ncharges = [0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi\"
[[valuation_bases]]
name = \"statutory\"\nmethod = \"vul_carvm_no_deficiency\"\nassumption_set = \"vul_custom_statutory_2025Q1\"
[[valuation_bases]]
name = \"tax\"\ntax_multiplier = 0.925\nderived_from = \"statutory\"
[[valuation_bases]]
name = \"best_estimate\"\nmethod = \"best_estimate_pv_continue_current\"\nassumption_set = \"vul_custom_best_estimate_2025Q1\"
[[valuation_bases]]
name = \"guaranteed_gpv\"\nmethod = \"gpv_guaranteed_continue_premiums_floored\"\nassumption_set = \"vul_custom_guaranteed_gpv_2025Q1\"
[[valuation_bases]]
name = \"vm20_dr\"\nassumption_set = \"vm20_statutory_2025Q1\"
[[valuation_bases]]
name = \"alt_min_1980_cso\"\nassumption_set = \"ul_standard_altmin_2025Q1\"
[separate_account]
proxy_tenor_months = 120\nproxy_spread = 0.025
[[investment_option]]
class = \"Equity\"\nexpense = 0.0125\nreturn = 0.08\nproxy_tenor_months = 120\nproxy_spread = 0.045
[[investment_option]]
class = \"FixedIncome\"\nexpense = 0.0075\nreturn = 0.04
[[investment_option]]
class = \"MoneyMarket\"\nexpense = 0.0050\nreturn = 0.02
";

const IUL_ACCUMULATION_TOML: &str = "\
cycle_steps = [\"EnforceTaxLimits\", \"ApplyPremium\", \"DeductExpenseCharges\", \"CreditInterest\", \"CalculateDeathBenefit\", \"CalculateNAAR\", \"DeductCOI\", \"ApplyMortality\", \"ApplyLapse\", \"CalculateSurrenderValue\", \"RecordEndOfPeriod\"]
corridor_factors_table = \"corridor_factors\"
[product]
product_id = \"IUL_2025_Accumulation\"\nproduct_code = \"UL_BASIC\"\ncoi_rate_convention = \"UnearnedCompound\"\nguaranteed_interest_rate = 0.0
[constraints]
issue_age = [20, 70]\nface_amount = [100_000.0, 20_000_000.0]\ndb_options = [\"LevelA\", \"IncreasingB\"]\ndefault_db_option = \"LevelA\"\npremium_modes = [1, 12]\ndefault_premium_mode = 1
[indexed_crediting]
holding_rate = 0.025\nbuy_in_delay_months = 1\ncharge_deduction = \"pro_rata\"\nindex_map = { SP500 = \"equity\" }
[[indexed_crediting.strategies]]
name = \"sp500_cap\"\nindex = \"SP500\"\nterm_months = 12\ncap = 0.085\nparticipation = 1.0\nfloor = 0.0\nallocation = 0.60
[[indexed_crediting.strategies]]
name = \"sp500_par75\"\nindex = \"SP500\"\nterm_months = 24\ncap = 1.0e9\nparticipation = 0.75\nfloor = 0.0\nallocation = 0.40
[[charges]]
name = \"policy_fee\"\namount = 150.0\nfrequency = \"Annual\"\nbasis = \"Flat\"
[[charges]]
name = \"premium_load\"\namount = 0.06\nguaranteed_amount = 0.08\nfrequency = \"PerPremium\"\nbasis = \"PercentOfPremium\"\nschedule = [0.10, 0.08, 0.06]\nguaranteed_schedule = [0.12, 0.10, 0.08]
[[charges]]
name = \"unit_load\"\namount = 0.30\nguaranteed_amount = 0.45\nfrequency = \"Monthly\"\nbasis = \"PerThousand\"\nschedule = [0.40, 0.35, 0.30]\nguaranteed_schedule = [0.55, 0.50, 0.45]
[surrender_schedule]
is_percentage = true\ncharges = [0.12, 0.11, 0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi\"
[[valuation_bases]]
name = \"statutory\"\nmethod = \"ul_crvm_model_reg\"\nassumption_set = \"ul_standard_statutory_2025Q1\"
[[valuation_bases]]
name = \"best_estimate\"\nmethod = \"best_estimate_pv_continue_current\"\nassumption_set = \"ul_standard_best_estimate_2025Q1\"
[[valuation_bases]]
name = \"alt_min_1980_cso\"\nassumption_set = \"ul_standard_altmin_2025Q1\"
";

const SUL_SURVIVORSHIP_TOML: &str = "\
corridor_factors_table = \"corridor_factors\"
[product]
product_id = \"SUL_2025_Survivorship\"\nproduct_code = \"UL_BASIC\"\ncoi_rate_convention = \"Compound\"\nguaranteed_interest_rate = 0.035
[constraints]
issue_age = [20, 75]\nface_amount = [250_000.0, 25_000_000.0]\ndb_options = [\"LevelA\", \"IncreasingB\"]\ndefault_db_option = \"LevelA\"\npremium_modes = [1, 12]\ndefault_premium_mode = 1
[[charges]]
name = \"policy_fee\"\namount = 90.0\nfrequency = \"Annual\"\nbasis = \"Flat\"
[[charges]]
name = \"premium_load\"\namount = 0.05\nfrequency = \"PerPremium\"\nbasis = \"PercentOfPremium\"
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi\"
[[valuation_bases]]
name = \"statutory\"\nmethod = \"ul_crvm_model_reg\"\nassumption_set = \"ul_standard_statutory_2025Q1\"
[[valuation_bases]]
name = \"best_estimate\"\nmethod = \"best_estimate_pv_continue_current\"\nassumption_set = \"ul_standard_best_estimate_2025Q1\"
[[valuation_bases]]
name = \"alt_min_1980_cso\"\nassumption_set = \"ul_standard_altmin_2025Q1\"
";

const GUL_LIFETIME_TOML: &str = "\
corridor_factors_table = \"corridor_factors\"
[product]
product_id = \"GUL_2025_Lifetime\"\nproduct_code = \"UL_BASIC\"\ncoi_rate_convention = \"Compound\"\nguaranteed_interest_rate = 0.03
[constraints]
issue_age = [20, 75]\nface_amount = [100_000.0, 10_000_000.0]\ndb_options = [\"LevelA\"]\ndefault_db_option = \"LevelA\"\npremium_modes = [1, 12]\ndefault_premium_mode = 1
[[charges]]
name = \"policy_fee\"\namount = 100.0\nfrequency = \"Annual\"\nbasis = \"Flat\"
[[charges]]
name = \"premium_load\"\namount = 0.06\nfrequency = \"PerPremium\"\nbasis = \"PercentOfPremium\"
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi\"
[[valuation_bases]]
name = \"statutory\"\nmethod = \"ag38_section_8d_model_reg\"\nassumption_set = \"ul_standard_statutory_2025Q1\"
[[valuation_bases]]
name = \"best_estimate\"\nmethod = \"best_estimate_pv_continue_current\"\nassumption_set = \"ul_standard_best_estimate_2025Q1\"
[[valuation_bases]]
name = \"alt_min_1980_cso\"\nassumption_set = \"ul_standard_altmin_2025Q1\"
[enhanced_no_lapse_guarantee]
enabled = true\nguarantee_period = \"to_maturity\"\ncatch_up_allowed = false\ntest_frequency = \"PremiumDate\"\naccumulate_with_interest = true\naccumulation_rate = 0.03
";

const ULSG_RESERVE_DEMO_TOML: &str = "\
corridor_factors_table = \"corridor_factors\"
[product]
product_id = \"ULSG_2025_ReserveDemo\"\nproduct_code = \"UL_BASIC\"\ncoi_rate_convention = \"Compound\"\nguaranteed_interest_rate = 0.04
[constraints]
issue_age = [25, 80]\nface_amount = [50_000.0, 5_000_000.0]\ndb_options = [\"LevelA\"]\ndefault_db_option = \"LevelA\"\npremium_modes = [1, 12]\ndefault_premium_mode = 12
[[charges]]
name = \"policy_fee\"\namount = 84.0\nfrequency = \"Annual\"\nbasis = \"Flat\"
[[charges]]
name = \"premium_load\"\namount = 0.03\nguaranteed_amount = 0.04\nfrequency = \"PerPremium\"\nbasis = \"PercentOfPremium\"
[[charges]]
name = \"unit_load\"\namount = 0.15\nguaranteed_amount = 0.25\nfrequency = \"Monthly\"\nbasis = \"PerThousand\"\nschedule = [0.20, 0.18, 0.15]\nguaranteed_schedule = [0.30, 0.28, 0.25]
[surrender_schedule]
is_percentage = true\ncharges = [0.08, 0.06, 0.04, 0.02, 0.01]
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi\"\nbasis = \"Current\"
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi_ulsg_guar\"\nbasis = \"Guaranteed\"
[[valuation_bases]]
name = \"statutory_model_reg\"\nmethod = \"ag38_section_8d_model_reg\"\nassumption_set = \"ulsg_reserve_demo_statutory_2025Q1\"
[[valuation_bases]]
name = \"statutory_no_deficiency\"\nmethod = \"ul_crvm_no_deficiency\"\nassumption_set = \"ulsg_reserve_demo_statutory_2025Q1\"
[[valuation_bases]]
name = \"tax\"\ntax_multiplier = 0.925\nderived_from = \"statutory_model_reg\"
[[valuation_bases]]
name = \"alt_min_1980_cso\"\nassumption_set = \"ulsg_reserve_demo_altmin_2025Q1\"
[[valuation_bases]]
name = \"xxx_statutory\"\nmethod = \"xxx_segmented_deficiency\"\nassumption_set = \"ulsg_reserve_demo_statutory_2025Q1\"
[[valuation_bases]]
name = \"xxx_deficiency\"\nassumption_set = \"ulsg_xxx_deficiency\"
[enhanced_no_lapse_guarantee]
enabled = true\nguarantee_period = \"to_maturity\"\ncatch_up_allowed = false\ntest_frequency = \"PremiumDate\"\naccumulate_with_interest = true\naccumulation_rate = 0.03
";

const CIR_TEST_SET_TOML: &str = "\
correlation = [[1.0, -0.3, 0.0], [-0.3, 1.0, 0.1], [0.0, 0.1, 1.0]]
initial_factors = [0.03, 0.01, 0.005]
credit_spread = 0.01
projection_months = 360
num_scenarios = 16
seed = 20260530
tenors = [3, 12, 24, 60, 120, 360]
factors = [
  { kappa = 0.1, theta = 0.03, sigma = 0.02 },
  { kappa = 0.5, theta = 0.01, sigma = 0.01 },
  { kappa = 1.0, theta = 0.005, sigma = 0.005 },
]
";

const PRESCRIBED_VM20_TOML: &str = "\
observable_curve = [[1, 0.028], [3, 0.029], [6, 0.0295], [12, 0.030], [24, 0.031], [36, 0.032], [60, 0.033], [84, 0.034], [120, 0.035], [240, 0.038], [360, 0.040]]
transition_months = 120
equity_return_annual = 0.04
credit_spread = 0.0
tenors = [1, 3, 6, 12, 24, 36, 60, 84, 120, 240, 360]
projection_months = 360
[ultimate]
kind = \"explicit\"
value = [[1, 0.037], [3, 0.038], [6, 0.039], [12, 0.040], [24, 0.041], [36, 0.042], [60, 0.043], [84, 0.044], [120, 0.045], [240, 0.047], [360, 0.048]]
";
