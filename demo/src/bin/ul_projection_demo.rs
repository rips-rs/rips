//! UL End-to-End Projection Demo
//!
//! Demonstrates the full pipeline from TOML product config + CSV rate tables
//! to projection results, using the RateTableRegistry.
//!
//! Run with:
//!   cargo run -p rips-demo --bin ul_projection_demo

use std::collections::HashMap;
use std::io::Write;

use actuarial_math::ProjectionBasis;
use actuarial_math::common::RateTableRegistry;
use actuarial_math::decrement::LapseTable;
use actuarial_math::mortality::{
    MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
};
use flexible_engine::assumption_bundle::build_mortality_from_bundle;
use flexible_engine::product_config::InnerLoopBasis;
use flexible_engine::product_config::{PolicyInputs, ProductConfigFile};
use flexible_engine::valuation_assumptions::ValuationAssumptionRegistry;
use flexible_engine::{
    FlexibleAssumptions, FlexibleProductEngine, InnerLoopConfig, InnerLoopFrequency,
    adjust_reserve_to_valuation_date,
};

/// Format a float with commas as thousands separators and 2 decimal places.
fn fmt_dollars(val: f64) -> String {
    if !val.is_finite() {
        return format!("{:.2}", val);
    }
    let negative = val < 0.0;
    let formatted = format!("{:.2}", val.abs());
    let (whole, decimal) = match formatted.split_once('.') {
        Some((w, d)) => (w, d),
        None => (formatted.as_str(), "00"),
    };

    let mut result = String::new();
    for (i, ch) in whole.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(ch);
    }
    let result: String = result.chars().rev().collect();

    if negative {
        format!("-{}.{}", result, decimal)
    } else {
        format!("{}.{}", result, decimal)
    }
}

fn main() {
    println!("===============================================================");
    println!("  RIPS -- Universal Life Projection Demo");
    println!("===============================================================");
    println!();

    let data_dir = rips_demo::resolve_data_dir();
    let product_toml = data_dir.join("products/ul_standard.toml");
    let tables_dir = data_dir.join("tables");
    let assumptions_dir = data_dir.join("assumptions");
    let assumptions_local_dir = data_dir.join("assumptions-local");

    // ── Step 1: Load rate tables from CSV directory ───────────────
    println!("1. Loading rate tables from {}/", tables_dir.display());
    let registry =
        RateTableRegistry::from_directory(&tables_dir).expect("Failed to load rate tables");
    let mut table_names: Vec<&str> = registry.names().collect();
    table_names.sort();
    println!("   Loaded {} table sets: {:?}", registry.len(), table_names);
    println!();

    // ── Step 2: Load product configuration from TOML ─────────────
    println!("2. Loading product config from {}", product_toml.display());
    let mut config =
        ProductConfigFile::from_file(&product_toml).expect("Failed to load product TOML");
    let method_lib = flexible_engine::valuation_method::load_method_library_for(&data_dir)
        .expect("Failed to load valuation-method library");
    config
        .hydrate_with_library(&method_lib)
        .expect("Failed to resolve valuation methods");
    println!("   Product: {}", config.product.product_id);
    println!(
        "   COI convention: {:?}",
        config.product.coi_rate_convention
    );
    println!(
        "   Guaranteed rate: {:.1}%",
        config.product.guaranteed_interest_rate * 100.0
    );
    println!("   Charges defined: {}", config.charges.len());
    println!(
        "   Rate table mappings: {}",
        config.rate_table_mappings.len()
    );
    println!();

    // ── Step 3: Build product for a specific policy ──────────────
    let issue_age = 35;
    let face_amount = 500_000.0;
    let target_premium = 5_000.0;
    let gender = "M";
    let risk_class = "NS";

    println!("3. Building product for policy:");
    println!("   Issue age: {}", issue_age);
    println!("   Face amount: ${}", fmt_dollars(face_amount));
    println!("   Target premium: ${}/year", fmt_dollars(target_premium));
    println!("   Gender: {}, Risk class: {}", gender, risk_class);

    let product = config
        .build_with_registry(
            PolicyInputs {
                issue_age,
                face_amount,
                target_premium,
                db_option: None,
                premium_mode: None,
                characteristics: HashMap::from([
                    ("Gender".into(), gender.into()),
                    ("Risk_Class".into(), risk_class.into()),
                ]),
            },
            &registry,
        )
        .expect("Failed to build product");

    println!("   DB option: {:?}", product.db_option);
    println!(
        "   Premium mode: {} ({})",
        product.premium_mode,
        match product.premium_mode {
            1 => "annual",
            2 => "semi-annual",
            4 => "quarterly",
            12 => "monthly",
            _ => "unknown",
        }
    );
    println!(
        "   Corridor factor at age 65: {:.4}",
        product.corridor_factors[65]
    );
    println!(
        "   Resolved COI table: {:?}",
        product.resolved_table("coi", ProjectionBasis::Current)
    );
    println!();

    // ── Step 4: Resolve COI table from registry ──────────────────
    println!("4. Resolving COI rates from registry");
    let coi_name = product
        .resolved_table("coi", ProjectionBasis::Current)
        .expect("No COI table resolved");
    let coi_table = registry
        .resolve_with_characteristics(coi_name, &product.characteristics)
        .expect("Failed to resolve COI table");
    println!(
        "   COI table dimensions: {:?}",
        coi_table
            .dimensions()
            .iter()
            .map(|d| format!("{} [{}..{}]", d.name, d.min, d.max))
            .collect::<Vec<_>>()
    );

    // Sample some COI rates
    for age in [35, 45, 55, 65] {
        if let Some(rate) = coi_table.get(&[age, 1]) {
            println!("   COI rate (age={}, year=1): {:.6}", age, rate);
        }
    }
    println!();

    // ── Step 5: Resolve lapse table from registry ────────────────
    println!("5. Loading lapse rates from registry");
    let lapse_rt = registry
        .resolve_with_characteristics("lapse_base", &product.characteristics)
        .expect("Failed to resolve lapse table");
    let lapse_table = LapseTable::from_rate_table(lapse_rt, "Lapse_UL_2024")
        .expect("Failed to build LapseTable from CSV");
    println!(
        "   Lapse table dimensions: {:?}",
        lapse_rt
            .dimensions()
            .iter()
            .map(|d| format!("{} [{}..{}]", d.name, d.min, d.max))
            .collect::<Vec<_>>()
    );
    // Sample some lapse rates (stored as probabilities after /1000 conversion)
    for py in [1, 5, 10, 20] {
        use actuarial_math::decrement::LapseLookupParams;
        use actuarial_math::decrement::StaticAssumption;
        let params = LapseLookupParams {
            issue_age,
            policy_year: py,
        };
        if let Some(rate) = StaticAssumption::base_rate(&lapse_table, &params) {
            println!(
                "   Lapse rate (issue_age={}, year={}): {:.4} ({:.1}%)",
                issue_age,
                py,
                rate,
                rate * 100.0
            );
        }
    }
    println!();

    // ── Step 6: Build mortality assumptions ───────────────────────
    // For this demo we use synthetic mortality. In production, you'd load
    // from a mortality CSV or SOA table.
    println!("6. Building mortality assumptions (synthetic for demo)");
    let mortality = build_demo_mortality(issue_age);
    println!(
        "   Mortality table: ages {}..85, up to 50 policy years",
        issue_age
    );
    println!();

    // ── Step 7: Construct assumptions and run projection ─────────
    let credited_rate = 0.045; // 4.5% current credited rate
    println!("7. Running projection");
    println!("   Credited rate: {:.1}% (current)", credited_rate * 100.0);
    println!("   Basis: Current");

    let max_months = 50 * 12; // Match mortality table's 50 policy years
    let assumptions = FlexibleAssumptions::new(&mortality, credited_rate)
        .with_coi_table(coi_table)
        .with_lapse(&lapse_table)
        .with_max_months(max_months)
        .with_projection_basis(ProjectionBasis::Current);

    let engine = FlexibleProductEngine::new();
    let projection = engine
        .project_ul(&product, &assumptions, target_premium)
        .expect("Projection failed");

    println!("   Projection months: {}", projection.num_months());
    if let Some(ref reason) = projection.termination_reason {
        println!("   Termination: {}", reason);
    }
    println!();

    // ── Step 8: Display results ──────────────────────────────────
    println!("8. Projection Results");
    println!();

    // Annual summary (every 12 months)
    println!(
        "   {:<6} {:>12} {:>10} {:>10} {:>12} {:>12} {:>12}",
        "Year", "Premium", "COI", "Expenses", "Interest", "Acct Value", "Surr Value"
    );
    println!("   {}", "-".repeat(82));

    let mut year = 0u32;
    let mut annual_premium = 0.0;
    let mut annual_coi = 0.0;
    let mut annual_expense = 0.0;
    let mut annual_interest = 0.0;

    for period in &projection.periods {
        annual_premium += period.premium;
        annual_coi += period.coi_charge;
        annual_expense += period.expense_charges;
        annual_interest += period.interest_credited;

        if period.month % 12 == 0 {
            year += 1;
            println!(
                "   {:<6} {:>12} {:>10} {:>10} {:>12} {:>12} {:>12}",
                year,
                fmt_dollars(annual_premium),
                fmt_dollars(annual_coi),
                fmt_dollars(annual_expense),
                fmt_dollars(annual_interest),
                fmt_dollars(period.eom_account_value),
                fmt_dollars(period.surrender_value),
            );
            annual_premium = 0.0;
            annual_coi = 0.0;
            annual_expense = 0.0;
            annual_interest = 0.0;

            // Stop printing once policy has fully lapsed or gone to NaN
            if period.eom_account_value <= 0.0
                || !period.eom_account_value.is_finite()
                || period.eom_inforce <= 0.0
                || !period.eom_inforce.is_finite()
            {
                if year < projection.num_months() as u32 / 12 {
                    println!("   ...    (policy lapsed -- remaining years omitted)");
                }
                break;
            }
        }
    }

    println!();
    println!("   -- Summary --");
    println!(
        "   Final account value:   ${:>14}",
        fmt_dollars(projection.final_account_value)
    );
    println!(
        "   PV premiums:           ${:>14}",
        fmt_dollars(projection.pv_premiums)
    );
    println!(
        "   PV death claims:       ${:>14}",
        fmt_dollars(projection.pv_death_claims)
    );
    println!(
        "   PV surrender benefits: ${:>14}",
        fmt_dollars(projection.pv_surrender_benefits)
    );
    println!(
        "   NPV:                   ${:>14}",
        fmt_dollars(projection.npv)
    );
    println!();

    // ── Step 9: Run guaranteed basis for comparison ──────────────
    println!("9. Guaranteed basis comparison");
    println!(
        "   Guaranteed credited rate: {:.1}%",
        product.guaranteed_interest_rate * 100.0
    );

    let guaranteed_assumptions = FlexibleAssumptions::new(&mortality, credited_rate)
        .with_coi_table(coi_table)
        .with_lapse(&lapse_table)
        .with_max_months(max_months)
        .with_projection_basis(ProjectionBasis::Guaranteed);

    let guaranteed_projection = engine
        .project_ul(&product, &guaranteed_assumptions, target_premium)
        .expect("Guaranteed projection failed");

    println!(
        "   Projection months: {}",
        guaranteed_projection.num_months()
    );
    if let Some(ref reason) = guaranteed_projection.termination_reason {
        println!("   Termination: {}", reason);
    }
    println!(
        "   Final account value:   ${:>14}",
        fmt_dollars(guaranteed_projection.final_account_value)
    );
    println!(
        "   NPV:                   ${:>14}",
        fmt_dollars(guaranteed_projection.npv)
    );
    println!();

    // Compare key years
    println!("   Year-by-year AV comparison (current vs guaranteed):");
    println!(
        "   {:<6} {:>14} {:>14} {:>14}",
        "Year", "Current AV", "Guaranteed AV", "Difference"
    );
    println!("   {}", "-".repeat(52));
    for year_num in [5, 10, 15, 20, 30] {
        let month = year_num * 12;
        let current_av = projection
            .periods
            .get(month - 1)
            .map(|p| {
                if p.eom_account_value.is_finite() {
                    p.eom_account_value
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0);
        let guaranteed_av = guaranteed_projection
            .periods
            .get(month - 1)
            .map(|p| {
                if p.eom_account_value.is_finite() {
                    p.eom_account_value
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0);
        println!(
            "   {:<6} {:>14} {:>14} {:>14}",
            year_num,
            fmt_dollars(current_av),
            fmt_dollars(guaranteed_av),
            fmt_dollars(current_av - guaranteed_av),
        );
    }

    // ── Step 10: Multi-basis inner loop reserves (TOML-driven) ────
    // Valuation basis *methodology* comes from [[valuation_bases]] in the product TOML.
    // Assumptions (rates) come from valuation assumption TOML files resolved by
    // (valuation_group, issue_date).
    println!("10. Running projection with TOML-defined reserve bases (single outer loop)");
    println!();
    println!("    Bases defined in product TOML:");
    for basis in &config.valuation_bases {
        if basis.is_derived() {
            println!(
                "      {} — derived ({}x of {})",
                basis.name,
                basis.tax_multiplier.unwrap_or(0.0),
                basis.derived_from.as_deref().unwrap_or("?")
            );
        } else {
            println!(
                "      {} — {:?}, premium: {:?}, floor_at_zero: {}",
                basis.name,
                basis.reserve_formula_resolved().unwrap(),
                basis.premium_treatment_resolved(),
                basis.floor_at_zero_resolved()
            );
        }
    }
    println!("    Frequency: annual (every 12 months)");
    println!();

    // Load valuation assumption registry (production + local overrides)
    let assumption_registry = ValuationAssumptionRegistry::from_directories(
        assumptions_dir.to_str().unwrap(),
        assumptions_local_dir.to_str().unwrap(),
    )
    .expect("Failed to load valuation assumptions");
    println!(
        "    Loaded {} assumption bundle(s): {:?}",
        assumption_registry.len(),
        assumption_registry.bundle_ids()
    );

    // Each basis resolves through its own assumption bundle (per-basis
    // `assumption_set`).
    let issue_date = chrono::NaiveDate::from_ymd_opt(2025, 3, 1).unwrap(); // demo issue date
    println!();

    // Build mortality from assumption TOML for each non-derived basis.
    // Each basis gets its own MortalityAssumptionSet (potentially different
    // adjustments, e.g., statutory has margin, best_estimate doesn't).
    let characteristics = HashMap::from([
        ("Gender".into(), gender.into()),
        ("Risk_Class".into(), risk_class.into()),
    ]);

    let inner_loop_basis_configs: Vec<_> = config.inner_loop_bases().collect();
    let inner_mortalities: Vec<MortalityAssumptionSet> = inner_loop_basis_configs
        .iter()
        .map(|basis_cfg| {
            // Look up this basis's assumptions from its bundle
            match assumption_registry.resolve_bundle(basis_cfg.assumption_set_name(), issue_date) {
                Some(bundle) => {
                    let mort = build_mortality_from_bundle(bundle, &registry, &characteristics)
                        .unwrap_or_else(|e| {
                            panic!(
                                "Failed to build mortality for basis '{}': {}",
                                basis_cfg.name, e
                            )
                        });
                    println!(
                        "    Built mortality for '{}': table='{}', {} adjustment(s), discount={:.2}%",
                        basis_cfg.name,
                        bundle.mortality.table,
                        bundle.effective_mortality_adjustments().len(),
                        bundle.discount_rate() * 100.0,
                    );
                    mort
                }
                None => {
                    // Fallback to demo mortality if basis not in assumption file
                    println!(
                        "    Basis '{}' not in assumption file — using synthetic mortality",
                        basis_cfg.name
                    );
                    build_demo_mortality(issue_age)
                }
            }
        })
        .collect();
    println!();

    // Build per-basis lapse tables from the assumption TOML.
    // Bases without a lapse_table (statutory, NLG) get None.
    let inner_lapse_tables: Vec<Option<LapseTable>> = inner_loop_basis_configs
        .iter()
        .map(|basis_cfg| {
            let bundle =
                assumption_registry.resolve_bundle(basis_cfg.assumption_set_name(), issue_date);
            match bundle.and_then(|b| b.behavior.lapse.base.as_ref().map(|l| l.table.as_str())) {
                Some(lapse_name) => {
                    let lapse_rt = registry
                        .resolve_with_characteristics(lapse_name, &product.characteristics)
                        .unwrap_or_else(|e| {
                            panic!(
                                "Failed to resolve lapse table '{}' for basis '{}': {}",
                                lapse_name, basis_cfg.name, e
                            )
                        });
                    let lt =
                        LapseTable::from_rate_table(lapse_rt, lapse_name).unwrap_or_else(|e| {
                            panic!(
                                "Failed to build LapseTable '{}' for basis '{}': {}",
                                lapse_name, basis_cfg.name, e
                            )
                        });
                    println!(
                        "    Resolved lapse for '{}': table='{}'",
                        basis_cfg.name, lapse_name
                    );
                    Some(lt)
                }
                None => {
                    println!(
                        "    No lapse for '{}' (per assumption TOML)",
                        basis_cfg.name
                    );
                    None
                }
            }
        })
        .collect();

    let valuations: Vec<_> = inner_loop_basis_configs
        .iter()
        .zip(inner_mortalities.iter())
        .zip(inner_lapse_tables.iter())
        .filter_map(|((basis_cfg, mort), lapse_opt)| {
            let bundle =
                assumption_registry.resolve_bundle(basis_cfg.assumption_set_name(), issue_date);
            let (cr, proj_basis) = match basis_cfg.projection_basis_resolved() {
                InnerLoopBasis::Guaranteed => (
                    product.guaranteed_interest_rate,
                    ProjectionBasis::Guaranteed,
                ),
                InnerLoopBasis::Current => (credited_rate, ProjectionBasis::Current),
            };

            // Discount rate: from assumption TOML (distinct from credited rate)
            let dr = bundle.map(|b| b.discount_rate()).unwrap_or(cr);

            let mut assumptions = FlexibleAssumptions::new(mort, cr)
                .with_coi_table(coi_table)
                .with_max_months(max_months)
                .with_projection_basis(proj_basis)
                .with_discount_rate(dr);

            // Only attach lapse if the basis specifies one
            if let Some(lt) = lapse_opt.as_ref() {
                assumptions = assumptions.with_lapse(lt);
            }

            println!(
                "    Basis '{}': credited={:.2}%, discount={:.2}%, lapse={}",
                basis_cfg.name,
                cr * 100.0,
                dr * 100.0,
                if lapse_opt.is_some() { "yes" } else { "no" },
            );

            basis_cfg.to_inner_loop_valuation(assumptions)
        })
        .collect();

    let inner_config = InnerLoopConfig {
        valuations,
        frequency: InnerLoopFrequency::Annual,
        stochastic: None,
    };

    let mut reserve_projection = engine
        .project_ul_with_reserves(&product, &assumptions, target_premium, &inner_config)
        .expect("Reserve projection failed");

    // Apply derived bases (IRC §807(d): min(stat, max(mult · stat, CSV))) post-hoc
    for period in &mut reserve_projection.periods {
        config.apply_derived_reserves_with_csv(&mut period.reserves, Some(period.surrender_value));
    }

    // Build display columns from the TOML-defined bases
    let basis_names: Vec<&str> = config
        .valuation_bases
        .iter()
        .map(|b| b.name.as_str())
        .collect();

    println!("    Projection months: {}", reserve_projection.num_months());
    println!();

    // Dynamic header from TOML basis names
    let mut header = format!("    {:<6} {:>14}", "Year", "Account Value");
    for name in &basis_names {
        header.push_str(&format!(" {:>14}", name));
    }
    header.push_str(&format!(" {:>14}", "Surr Value"));
    println!("{}", header);
    println!(
        "    {}",
        "-".repeat(14 + 1 + 14 * (basis_names.len() + 1) + basis_names.len() + 1)
    );

    for period in &reserve_projection.periods {
        if period.month % 12 == 0 {
            let year_num = period.month / 12;
            let mut line = format!(
                "    {:<6} {:>14}",
                year_num,
                fmt_dollars(period.eom_account_value)
            );
            for name in &basis_names {
                let val = period.reserves.get(*name).copied().unwrap_or(0.0);
                line.push_str(&format!(" {:>14}", fmt_dollars(val)));
            }
            line.push_str(&format!(" {:>14}", fmt_dollars(period.surrender_value)));
            println!("{}", line);

            if period.eom_account_value <= 0.0
                || !period.eom_account_value.is_finite()
                || period.eom_inforce <= 0.0
                || !period.eom_inforce.is_finite()
            {
                if year_num < reserve_projection.num_months() as u32 / 12 {
                    println!("    ...    (policy lapsed -- remaining years omitted)");
                }
                break;
            }
        }
    }
    println!();

    // ── Step 10b: Valuation date adjustment illustration ──────
    // Reuse statutory reserves from Step 10 to show the effect of
    // adjust_reserve_to_valuation_date — no extra projection needed.
    println!();
    println!("10b. Valuation date adjustment illustration (demo only)");
    println!("     Using statutory reserves from Step 10");
    println!("     Scenario: valuation date falls 10 days into a 30-day policy month");
    println!();

    let monthly_rate = product.guaranteed_interest_rate / 12.0;
    let fractional_fwd = 0.67; // snapped forward: 20 days ahead, discount back
    let fractional_bwd = -0.33; // snapped backward: 10 days back, accumulate forward

    println!(
        "     Monthly rate: {:.6} ({:.2}% annual / 12)",
        monthly_rate,
        product.guaranteed_interest_rate * 100.0
    );
    println!(
        "     Forward snap:  +{:.2} months (discount back to valuation date)",
        fractional_fwd
    );
    println!(
        "     Backward snap: {:.2} months (accumulate forward to valuation date)",
        fractional_bwd
    );
    println!();
    println!(
        "     {:<6} {:>14} {:>14} {:>14} {:>14}",
        "Year", "Statutory", "Adj (fwd snap)", "Adj (bwd snap)", "No Adjust"
    );
    println!("     {}", "-".repeat(62));

    for period in &reserve_projection.periods {
        if period.month % 12 == 0 {
            let year_num = period.month / 12;
            let raw = period.reserves.get("statutory").copied().unwrap_or(0.0);
            let adj_fwd = adjust_reserve_to_valuation_date(raw, monthly_rate, fractional_fwd);
            let adj_bwd = adjust_reserve_to_valuation_date(raw, monthly_rate, fractional_bwd);
            println!(
                "     {:<6} {:>14} {:>14} {:>14} {:>14}",
                year_num,
                fmt_dollars(raw),
                fmt_dollars(adj_fwd),
                fmt_dollars(adj_bwd),
                fmt_dollars(raw), // no adjustment = same as raw
            );

            if period.eom_account_value <= 0.0
                || !period.eom_account_value.is_finite()
                || period.eom_inforce <= 0.0
                || !period.eom_inforce.is_finite()
            {
                break;
            }
        }
    }

    println!();
    println!("     The 'No Adjust' column is identical to Statutory — this is the path a");
    println!("     best-estimate or fair-value basis would take: skip the adjustment,");
    println!("     use the month-boundary reserve as-is. The forward/backward snap");
    println!("     columns show the statutory-style simple interest correction.");
    println!();

    // ── Step 11: Export CSV files ─────────────────────────────────
    println!();
    println!("11. Exporting CSV files");

    let output_dir = "output";
    std::fs::create_dir_all(output_dir).expect("Failed to create output directory");

    // Monthly detail — current basis
    let monthly_path = format!("{}/projection_monthly.csv", output_dir);
    write_monthly_csv(&monthly_path, &projection, "Current", &[]);
    println!("   Monthly detail (current):    {}", monthly_path);

    // Monthly detail — with reserves
    let reserve_path = format!("{}/projection_monthly_with_reserves.csv", output_dir);
    let reserve_col_refs: Vec<&str> = basis_names.to_vec();
    write_monthly_csv(
        &reserve_path,
        &reserve_projection,
        "Current",
        &reserve_col_refs,
    );
    println!("   Monthly w/ reserves:         {}", reserve_path);

    // Monthly detail — guaranteed basis
    let monthly_gtd_path = format!("{}/projection_monthly_guaranteed.csv", output_dir);
    write_monthly_csv(&monthly_gtd_path, &guaranteed_projection, "Guaranteed", &[]);
    println!("   Monthly detail (guaranteed): {}", monthly_gtd_path);

    // Annual summary — both bases side by side
    let annual_path = format!("{}/projection_annual_comparison.csv", output_dir);
    write_annual_comparison_csv(&annual_path, &projection, &guaranteed_projection);
    println!("   Annual comparison:           {}", annual_path);

    println!();
    println!("Done.");
}

/// Write monthly projection detail to CSV.
///
/// When `reserve_columns` is non-empty, additional columns are appended for
/// each named reserve basis.
fn write_monthly_csv(
    path: &str,
    projection: &flexible_engine::FlexibleProjection,
    basis: &str,
    reserve_columns: &[&str],
) {
    let mut f = std::fs::File::create(path).expect("Failed to create CSV file");

    let mut header = String::from(
        "Basis,Month,Policy_Year,BOM_Account_Value,BOM_Inforce,Premium,\
         COI_Charge,Expense_Charges,Interest_Credited,Death_Benefit,\
         Death_Claims,AV_Released_At_Death,Surrender_Value,Surrender_Benefits,\
         AV_Released_At_Lapse,\
         EOM_Account_Value,EOM_Inforce,Mortality_Rate,Lapse_Rate,\
         Net_Cash_Flow,Present_Value",
    );
    for col in reserve_columns {
        header.push_str(&format!(",Reserve_{}", col));
    }
    writeln!(f, "{}", header).unwrap();

    for p in &projection.periods {
        let policy_year = p.month.div_ceil(12);
        write!(
            f,
            "{},{},{},{:.6},{:.10},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.10},{:.10},{:.10},{:.6},{:.6}",
            basis,
            p.month,
            policy_year,
            p.bom_account_value,
            p.bom_inforce,
            p.premium,
            p.coi_charge,
            p.expense_charges,
            p.interest_credited,
            p.death_benefit,
            p.death_claims,
            p.av_released_at_death,
            p.surrender_value,
            p.surrender_benefits,
            p.av_released_at_lapse,
            p.eom_account_value,
            p.eom_inforce,
            p.mortality_rate,
            p.lapse_rate,
            p.net_cash_flow(),
            p.present_value,
        )
        .unwrap();
        for col in reserve_columns {
            let val = p.reserves.get(*col).copied().unwrap_or(0.0);
            write!(f, ",{:.6}", val).unwrap();
        }
        writeln!(f).unwrap();
    }
}

/// Write annual comparison CSV with current and guaranteed side by side.
fn write_annual_comparison_csv(
    path: &str,
    current: &flexible_engine::FlexibleProjection,
    guaranteed: &flexible_engine::FlexibleProjection,
) {
    let mut f = std::fs::File::create(path).expect("Failed to create CSV file");

    writeln!(
        f,
        "Year,Cur_Premium,Cur_COI,Cur_Expenses,Cur_Interest,Cur_Death_Claims,\
         Cur_Surrender_Benefits,Cur_Account_Value,Cur_Surrender_Value,Cur_Inforce,\
         Gtd_Premium,Gtd_COI,Gtd_Expenses,Gtd_Interest,Gtd_Death_Claims,\
         Gtd_Surrender_Benefits,Gtd_Account_Value,Gtd_Surrender_Value,Gtd_Inforce"
    )
    .unwrap();

    let max_months = current.periods.len().max(guaranteed.periods.len());
    let max_years = max_months.div_ceil(12);

    for year in 1..=max_years {
        let cur = annual_totals(&current.periods, year);
        let gtd = annual_totals(&guaranteed.periods, year);
        writeln!(
            f,
            "{},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.10},\
             {:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.10}",
            year,
            cur.premium,
            cur.coi,
            cur.expenses,
            cur.interest,
            cur.death_claims,
            cur.surrender_benefits,
            cur.eom_av,
            cur.surrender_value,
            cur.eom_inforce,
            gtd.premium,
            gtd.coi,
            gtd.expenses,
            gtd.interest,
            gtd.death_claims,
            gtd.surrender_benefits,
            gtd.eom_av,
            gtd.surrender_value,
            gtd.eom_inforce,
        )
        .unwrap();
    }
}

struct AnnualTotals {
    premium: f64,
    coi: f64,
    expenses: f64,
    interest: f64,
    death_claims: f64,
    surrender_benefits: f64,
    eom_av: f64,
    surrender_value: f64,
    eom_inforce: f64,
}

fn annual_totals(periods: &[flexible_engine::MonthlyPeriod], year: usize) -> AnnualTotals {
    let start = (year - 1) * 12;
    let end = (year * 12).min(periods.len());
    let mut t = AnnualTotals {
        premium: 0.0,
        coi: 0.0,
        expenses: 0.0,
        interest: 0.0,
        death_claims: 0.0,
        surrender_benefits: 0.0,
        eom_av: 0.0,
        surrender_value: 0.0,
        eom_inforce: 0.0,
    };
    if start >= periods.len() {
        return t;
    }
    for p in &periods[start..end] {
        t.premium += p.premium;
        t.coi += p.coi_charge;
        t.expenses += p.expense_charges;
        t.interest += p.interest_credited;
        t.death_claims += p.death_claims;
        t.surrender_benefits += p.surrender_benefits;
    }
    if let Some(last) = periods.get(end - 1) {
        t.eom_av = last.eom_account_value;
        t.surrender_value = last.surrender_value;
        t.eom_inforce = last.eom_inforce;
    }
    t
}

/// Build a synthetic mortality table for the demo.
///
/// Uses a simple Makeham-style formula: qx increases exponentially with age.
/// This is illustrative only -- production code should load from CSV or SOA tables.
fn build_demo_mortality(min_issue_age: u32) -> MortalityAssumptionSet {
    let max_age = 85u32;
    let max_policy_years = 50u32;

    let mut rates = Vec::new();
    for issue_age in min_issue_age..=max_age {
        for policy_year in 1..=max_policy_years {
            let attained_age = issue_age + policy_year;
            // Makeham-style: qx = 0.0005 + 0.00003 * 10^(0.04 * age)
            let qx = 0.0005 + 0.00003 * 10_f64.powf(0.04 * attained_age as f64);
            rates.push(qx.min(1.0));
        }
    }

    let base = MortalityTable::new(rates, min_issue_age, max_age, max_policy_years, 0);
    let precomputed = PrecomputedMortalityTable::from_base_and_adjustments(&base, &[]);
    MortalityAssumptionSet::new(precomputed)
}
