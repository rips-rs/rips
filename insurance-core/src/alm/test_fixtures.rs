//! Clean-room synthetic ALM test fixtures for `insurance-core` (MIT OR Apache-2.0).
//!
//! Materializes deterministic closed-form rate tables, assumption bundles, and
//! product TOMLs once per test binary in a `tempfile::TempDir` so tests never
//! depend on internal/SOA datasets under `data/`. Only `engine-keep` repository
//! tables (`data/tables/corridor/corridor_factors.csv`,
//! `data/tables/lapse/lapse_simple.csv`) are copied into the temp root.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use actuarial_math::common::RateTableRegistry;
use flexible_engine::valuation_assumptions::{AssumptionSource, ValuationAssumptionRegistry};
use tempfile::TempDir;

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

fn makeham_q(age_x: f64) -> f64 {
    (0.0003 + 0.00012 * (0.096 * (age_x - 20.0)).exp()).min(1.0)
}

fn build_mortality_csv() -> String {
    let mut csv = String::with_capacity(140_000);
    csv.push_str("Issue_Age,Policy_Year,Rate\n");
    for age in 20u32..=85 {
        for dur in 1u32..=105 {
            let q = makeham_q((age + dur - 1) as f64);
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
            let rate = (1000.0 * 1.15 * makeham_q((age + dur - 1) as f64) * scale).min(500.0);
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

fn categorical_set_toml(name: &str) -> String {
    format!(
        "name = \"{name}\"\ncategorical = [\"Gender\", \"Risk_Class\"]\n\
         [[table]]\nfile = \"table.csv\"\nGender = [\"M\", \"F\"]\n\
         Risk_Class = [\"SPF\", \"PF\", \"NS\", \"PSM\", \"SM\"]\n"
    )
}

fn simple_bundle(id: &str, discount: f64, extra: &str) -> String {
    format!(
        "bundle_id = \"{id}\"\neffective_start = \"2025-01-01\"\n\
         [discount]\nrate = {discount}\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n\
         [mortality]\ntable = \"synth_mort\"\n{extra}"
    )
}

fn ul_base_toml(
    top: &str,
    product_id: &str,
    face_min: &str,
    face_max: &str,
    coi_mappings: &str,
    bases: &str,
    extra: &str,
) -> String {
    format!(
        "{top}corridor_factors_table = \"corridor_factors\"\n\
         [product]\nproduct_id = \"{product_id}\"\nproduct_code = \"UL_BASIC\"\n\
         coi_rate_convention = \"Compound\"\nguaranteed_interest_rate = 0.04\n\
         [constraints]\nissue_age = [20, 80]\nface_amount = [{face_min}, {face_max}]\n\
         db_options = [\"LevelA\", \"IncreasingB\"]\ndefault_db_option = \"LevelA\"\n\
         premium_modes = [1, 12]\ndefault_premium_mode = 12\n\
         [[charges]]\nname = \"policy_fee\"\namount = 120.0\nfrequency = \"Annual\"\nbasis = \"Flat\"\n\
         [[charges]]\nname = \"premium_load\"\namount = 0.05\nguaranteed_amount = 0.06\n\
         frequency = \"PerPremium\"\nbasis = \"PercentOfPremium\"\n\
         [[charges]]\nname = \"unit_load\"\namount = 0.25\nguaranteed_amount = 0.40\n\
         frequency = \"Monthly\"\nbasis = \"PerThousand\"\n\
         schedule = [0.35, 0.30, 0.25]\nguaranteed_schedule = [0.60, 0.55, 0.50, 0.45, 0.40]\n\
         [surrender_schedule]\nis_percentage = true\n\
         charges = [0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]\n\
         {coi_mappings}\n[[rate_table_mappings]]\nrole = \"unit_load\"\ntable = \"unit_load\"\n\
         {bases}{extra}"
    )
}

const STD_COI: &str = "[[rate_table_mappings]]\nrole = \"coi\"\ntable = \"coi\"";
const SPLIT_COI: &str = "[[rate_table_mappings]]\nrole = \"coi\"\ntable = \"coi\"\nbasis = \"Current\"\n[[rate_table_mappings]]\nrole = \"coi\"\ntable = \"coi_ulsg_guar\"\nbasis = \"Guaranteed\"";
const STD_BASES: &str = "\
[[valuation_bases]]\nname = \"statutory\"\nmethod = \"ul_crvm_model_reg\"\nassumption_set = \"ul_standard_statutory_2025Q1\"\n\
[[valuation_bases]]\nname = \"tax\"\ntax_multiplier = 0.925\nderived_from = \"statutory\"\n\
[[valuation_bases]]\nname = \"best_estimate\"\nmethod = \"best_estimate_pv_continue_current\"\nassumption_set = \"ul_standard_best_estimate_2025Q1\"\n\
[[valuation_bases]]\nname = \"guaranteed_gpv\"\nmethod = \"gpv_guaranteed_continue_premiums_floored\"\nassumption_set = \"ul_standard_guaranteed_gpv_2025Q1\"\n\
[[valuation_bases]]\nname = \"alt_min_1980_cso\"\nassumption_set = \"ul_standard_altmin_2025Q1\"\n";
const DEMO_BASES: &str = "\
[[valuation_bases]]\nname = \"best_estimate\"\nmethod = \"best_estimate_pv_continue_current\"\nassumption_set = \"ul_standard_best_estimate_2025Q1\"\n\
[[valuation_bases]]\nname = \"statutory_model_reg\"\nmethod = \"ul_crvm_model_reg\"\nassumption_set = \"ul_standard_statutory_2025Q1\"\n\
[[valuation_bases]]\nname = \"vm20_sr\"\nmethod = \"vm20_stochastic_reserve\"\nassumption_set = \"vm20_statutory_2025Q1\"\n\
[[valuation_bases]]\nname = \"alt_min_1980_cso\"\nassumption_set = \"ul_standard_altmin_2025Q1\"\n";
const LOAN_CYCLE: &str = "cycle_steps = [\"ApplyLapse\", \"EnforceTaxLimits\", \"ApplyPremium\", \"DeductExpenseCharges\", \"CalculateDeathBenefit\", \"CalculateNAAR\", \"DeductCOI\", \"CreditInterest\", \"MaintainPolicyLoan\", \"ApplyMortality\", \"CalculateSurrenderValue\", \"Evaluate7702\", \"RecordEndOfPeriod\"]\n";
const NLG_BLOCK: &str = "[enhanced_no_lapse_guarantee]\nenabled = true\nguarantee_period = \"to_maturity\"\ncatch_up_allowed = false\ntest_frequency = \"PremiumDate\"\naccumulate_with_interest = true\naccumulation_rate = 0.03\n";
const BEST_EST_EXTRA: &str = "\
[[mortality.adjustments]]\nname = \"Company Experience\"\ntype = \"overall_factor\"\nvalue = 0.95\n\
[behavior.lapse.base]\ntable = \"lapse_simple\"\n\
[[expenses.categories]]\nname = \"acquisition\"\ndeferrable = true\n\
[expenses.categories.columns.at_issue]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
[[expenses.categories.durations]]\nfrom = 1\nat_issue = 250.0\n\
[[expenses.categories]]\nname = \"maintenance\"\ndeferrable = false\n\
[expenses.categories.columns.per_policy]\ninflate = true\nanchor = \"calendar\"\nstated = \"CY(2025)\"\n\
[[expenses.categories.durations]]\nfrom = 1\nper_policy = 90.0\npct_paid_premium = 0.02\n\
[[commissions.categories]]\nname = \"first_year\"\ndeferrable = true\naccount = \"unassigned\"\n\
[[commissions.categories.durations]]\nfrom = 1\npct_premium_up_to_target = 0.55\npct_premium_over_target = 0.03\n\
[[commissions.categories.durations]]\nfrom = 2\n\
[[commissions.categories]]\nname = \"renewal\"\ndeferrable = false\naccount = \"unassigned\"\n\
[[commissions.categories.durations]]\nfrom = 1\n\
[[commissions.categories.durations]]\nfrom = 2\npct_premium_up_to_target = 0.05\npct_premium_over_target = 0.02\n";

fn init_fixtures() -> FixtureRoot {
    let dir = tempfile::tempdir().expect("create insurance-core fixture tempdir");
    let root = dir.path().to_path_buf();
    let repo_data = repo_data_dir();

    write_file(
        &root.join("tables/mortality/synth_mort/set.toml"),
        &categorical_set_toml("synth_mort"),
    );
    write_file(
        &root.join("tables/mortality/synth_mort/table.csv"),
        &build_mortality_csv(),
    );
    write_file(
        &root.join("tables/coi/set.toml"),
        &categorical_set_toml("coi"),
    );
    write_file(&root.join("tables/coi/table.csv"), &build_coi_csv(1.0));
    write_file(
        &root.join("tables/coi_ulsg_guar/set.toml"),
        &categorical_set_toml("coi_ulsg_guar"),
    );
    write_file(
        &root.join("tables/coi_ulsg_guar/table.csv"),
        &build_coi_csv(0.35),
    );
    write_file(
        &root.join("tables/expense/unit_load.csv"),
        &build_unit_load_csv(),
    );
    for rel in [
        "tables/corridor/corridor_factors.csv",
        "tables/lapse/lapse_simple.csv",
    ] {
        let dst = root.join(rel);
        fs::create_dir_all(dst.parent().unwrap()).expect("create copied table parent dir");
        fs::copy(repo_data.join(rel), &dst).expect("copy engine-keep table");
    }

    for (file, body) in [
        (
            "ul_standard_statutory_2025Q1.toml",
            simple_bundle(
                "ul_standard_statutory_2025Q1",
                0.0425,
                "[[mortality.adjustments]]\nname = \"Regulatory Margin\"\ntype = \"overall_factor\"\nvalue = 1.05\n",
            ),
        ),
        (
            "ul_standard_best_estimate_2025Q1.toml",
            simple_bundle("ul_standard_best_estimate_2025Q1", 0.045, BEST_EST_EXTRA),
        ),
        (
            "ul_standard_guaranteed_gpv_2025Q1.toml",
            simple_bundle("ul_standard_guaranteed_gpv_2025Q1", 0.04, ""),
        ),
        (
            "ul_standard_altmin_2025Q1.toml",
            simple_bundle(
                "ul_standard_altmin_2025Q1",
                0.035,
                "[[mortality.adjustments]]\nname = \"Alt-Min Margin\"\ntype = \"overall_factor\"\nvalue = 1.50\n",
            ),
        ),
        (
            "ulsg_reserve_demo_statutory_2025Q1.toml",
            simple_bundle("ulsg_reserve_demo_statutory_2025Q1", 0.0425, ""),
        ),
        (
            "ulsg_reserve_demo_altmin_2025Q1.toml",
            simple_bundle("ulsg_reserve_demo_altmin_2025Q1", 0.035, ""),
        ),
        (
            "ulsg_xxx_deficiency_2001cso.toml",
            simple_bundle("ulsg_xxx_deficiency", 0.035, ""),
        ),
        (
            "vm20_statutory_2025Q1.toml",
            simple_bundle("vm20_statutory_2025Q1", 0.04, ""),
        ),
    ] {
        write_file(&root.join("assumptions/use-cases").join(file), &body);
    }

    let ulsg_bases = "\
[[valuation_bases]]\nname = \"statutory_model_reg\"\nmethod = \"ag38_section_8d_model_reg\"\nassumption_set = \"ulsg_reserve_demo_statutory_2025Q1\"\n\
[[valuation_bases]]\nname = \"alt_min_1980_cso\"\nassumption_set = \"ulsg_reserve_demo_altmin_2025Q1\"\n\
[[valuation_bases]]\nname = \"xxx_deficiency\"\nassumption_set = \"ulsg_xxx_deficiency\"\n";
    let banded_extra = "\
[[banded_coi.bands]]\nupper_naar = 100_000.0\nrate_multiplier = 1.00\nkind = \"MultiplyBaseRate\"\n\
[[banded_coi.bands]]\nupper_naar = 500_000.0\nrate_multiplier = 0.95\nkind = \"MultiplyBaseRate\"\n\
[[banded_coi.bands]]\nrate_multiplier = 0.90\nkind = \"MultiplyBaseRate\"\n";

    let products: [(&str, String); 12] = [
        (
            "ul_standard.toml",
            ul_base_toml(
                "",
                "UL_2025_Standard",
                "25_000.0",
                "10_000_000.0",
                STD_COI,
                STD_BASES,
                "",
            ),
        ),
        (
            "ul_reserve_demo.toml",
            ul_base_toml(
                "",
                "UL_2025_ReserveDemo",
                "25_000.0",
                "10_000_000.0",
                STD_COI,
                DEMO_BASES,
                "",
            ),
        ),
        (
            "ul_maturity_demo.toml",
            ul_base_toml(
                "maturity_age = 95\n",
                "UL_2025_MaturityDemo",
                "25_000.0",
                "10_000_000.0",
                STD_COI,
                DEMO_BASES,
                "",
            ),
        ),
        (
            "ul_naer_demo.toml",
            ul_base_toml(
                "",
                "UL_2025_NaerDemo",
                "25_000.0",
                "10_000_000.0",
                STD_COI,
                STD_BASES,
                "",
            ),
        ),
        (
            "ul_banded.toml",
            ul_base_toml(
                "",
                "UL_2025_Banded",
                "25_000.0",
                "10_000_000.0",
                STD_COI,
                STD_BASES,
                banded_extra,
            ),
        ),
        (
            "sul_survivorship.toml",
            ul_base_toml(
                "",
                "SUL_2025_Survivorship",
                "250_000.0",
                "25_000_000.0",
                STD_COI,
                STD_BASES,
                "",
            ),
        ),
        (
            "gul_lifetime.toml",
            ul_base_toml(
                "",
                "GUL_2025_Lifetime",
                "25_000.0",
                "10_000_000.0",
                STD_COI,
                STD_BASES,
                NLG_BLOCK,
            ),
        ),
        (
            "ulsg_reserve_demo.toml",
            ul_base_toml(
                "",
                "ULSG_2025_ReserveDemo",
                "50_000.0",
                "5_000_000.0",
                SPLIT_COI,
                ulsg_bases,
                NLG_BLOCK,
            ),
        ),
        (
            "ul_standard_loan.toml",
            ul_base_toml(
                LOAN_CYCLE,
                "UL_2025_Loan",
                "25_000.0",
                "10_000_000.0",
                STD_COI,
                STD_BASES,
                "[policy_loan]\nloan_interest_rate = 0.06\nloan_credited_rate = 0.04\ninterest_convention = \"Arrears\"\n",
            ),
        ),
        (
            "ul_standard_loan_advance.toml",
            ul_base_toml(
                LOAN_CYCLE,
                "UL_2025_LoanAdvance",
                "25_000.0",
                "10_000_000.0",
                STD_COI,
                STD_BASES,
                "[policy_loan]\nloan_interest_rate = 0.06\nloan_credited_rate = 0.04\ninterest_convention = \"Advance\"\n",
            ),
        ),
        ("vul_custom.toml", VUL_CUSTOM_TOML.to_string()),
        ("iul_accumulation.toml", IUL_ACCUMULATION_TOML.to_string()),
    ];
    for (file, body) in products {
        write_file(&root.join("products").join(file), &body);
    }

    FixtureRoot {
        _dir: dir,
        path: root,
    }
}

fn root() -> &'static Path {
    &FIXTURES.get_or_init(init_fixtures).path
}

pub(crate) fn products_dir() -> PathBuf {
    root().join("products")
}

pub(crate) fn rate_table_registry() -> RateTableRegistry {
    RateTableRegistry::from_directory(root().join("tables"))
        .expect("synthetic insurance-core rate tables must load")
}

pub(crate) fn assumption_registry() -> ValuationAssumptionRegistry {
    let mut reg = ValuationAssumptionRegistry::new();
    reg.load_directory(root().join("assumptions"), AssumptionSource::Production)
        .expect("synthetic insurance-core assumption bundles must load");
    reg
}

const VUL_CUSTOM_TOML: &str = "\
cycle_steps = [\"EnforceTaxLimits\", \"ApplyPremium\", \"DeductExpenseCharges\", \"CreditInterest\", \"CalculateDeathBenefit\", \"CalculateNAAR\", \"DeductCOI\", \"ApplyMortality\", \"ApplyLapse\", \"CalculateSurrenderValue\", \"RecordEndOfPeriod\"]
[product]
product_id = \"VUL_2025_Growth\"\nproduct_code = \"UL_BASIC\"\ncoi_rate_convention = \"Compound\"\nguaranteed_interest_rate = 0.02
[constraints]
issue_age = [21, 75]\nface_amount = [100_000.0, 25_000_000.0]\ndb_options = [\"LevelA\", \"IncreasingB\"]\ndefault_db_option = \"IncreasingB\"\npremium_modes = [1]\ndefault_premium_mode = 1
[[charges]]
name = \"policy_fee\"\namount = 180.0\nfrequency = \"Annual\"\nbasis = \"Flat\"
[[rate_table_mappings]]
role = \"coi\"\ntable = \"coi\"
[separate_account]
proxy_tenor_months = 120\nproxy_spread = 0.025
[[investment_option]]
class = \"Equity\"\nexpense = 0.0125\nreturn = 0.08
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
";
