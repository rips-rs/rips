//! Small utility functions for the rips-engine binary.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use insurance_core::ChartOfAccounts;

/// Resolve a config path: absolute paths pass through unchanged; relative paths
/// are joined onto `base` (typically `--data-dir`).
pub(crate) fn resolve_relative(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let p = path.as_ref();
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn category_from_mapping_key(name: &str) -> actuarial_math::product::CashFlowCategory {
    actuarial_math::product::ProjectionItem::from_field_name(name)
        .map(|i| i.category())
        .unwrap_or_else(|| actuarial_math::product::CashFlowCategory::from_str_flexible(name))
}

/// Build `ExtensibleAccountMappings` for ALM cash flows from declared mappings.
///
/// `accounts` maps a cash-flow category name to a Chart of Accounts code, and
/// must contain `cash`. Every code must exist in `chart`.
///
/// An account code absent from the chart is an error rather than a skipped
/// category. The previous implementation silently dropped such a mapping, so the
/// cash flow never reached the ledger and the only symptom was a transaction
/// count lower than the run declared. That failure mode cost real money twice in
/// this codebase — UL's charge income, and R4030 sitting in code for three
/// months without a row in the books.
pub(crate) fn build_alm_account_mappings(
    chart: &ChartOfAccounts,
    accounts: &HashMap<String, String>,
) -> anyhow::Result<actuarial_math::integration::transaction_generator::ExtensibleAccountMappings> {
    let cash_code = accounts
        .get("cash")
        .ok_or_else(|| anyhow::anyhow!("ALM mappings declare no `cash` account"))?;
    let cash_id = chart
        .get_by_code(cash_code)
        .ok_or_else(|| {
            anyhow::anyhow!("ALM `cash` maps to account '{cash_code}', which is not in the chart")
        })?
        .id;

    let mut mappings =
        actuarial_math::integration::transaction_generator::ExtensibleAccountMappings::new(cash_id);

    // `reserve_expense` names the account every reserve movement settles
    // against. It is no longer a field of its own on the mappings: it is the
    // COUNTERPART of the reserve-moving categories, applied below. The config
    // key stays because that is how the file has always said it.
    let reserve_counterpart = match accounts.get("reserve_expense") {
        Some(code) => Some(
            chart
                .get_by_code(code)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "ALM `reserve_expense` maps to account '{code}', which is not in the chart"
                    )
                })?
                .id,
        ),
        None => None,
    };

    // Memo / statistical accounts. Not categories and not counterparts: a memo
    // quantity is a LEVEL, posted as its monthly change, and it pairs against
    // the offset rather than against anything the cash-flow machinery knows.
    if let Some(offset_code) = accounts.get("memo_offset") {
        let offset = chart.get_by_code(offset_code).ok_or_else(|| {
            anyhow::anyhow!(
                "ALM `memo_offset` maps to account '{offset_code}', which is not in the chart"
            )
        })?;
        for key in [
            "memo_account_value",
            "memo_lives_in_force",
            "memo_policy_loan_balance",
            "memo_face_amount",
            "memo_surrender_value",
            "memo_guaranteed_cash_value",
        ]
        .into_iter()
        .chain(
            insurance_core::alm::transaction_generator::PAR_WL_MEMO_KEYS
                .iter()
                .copied(),
        ) {
            if let Some(code) = accounts.get(key) {
                let account = chart.get_by_code(code).ok_or_else(|| {
                    anyhow::anyhow!(
                        "ALM `{key}` maps to account '{code}', which is not in the chart"
                    )
                })?;
                mappings = mappings.with_memo(key, account.id, offset.id);
            }
        }
    }

    // `suspense` is the ledger home for a category nobody mapped. Like `cash`
    // and `reserve_expense` it is a sibling of the categories, not one of them,
    // so it is filtered out of the loop below.
    if let Some(code) = accounts.get("suspense") {
        let account = chart.get_by_code(code).ok_or_else(|| {
            anyhow::anyhow!("ALM `suspense` maps to account '{code}', which is not in the chart")
        })?;
        mappings = mappings.with_suspense(account.id);
    }

    // The non-cash counterparts. Like `cash` and `reserve_expense` these are
    // the OTHER SIDE of an entry rather than categories of their own, so they
    // are filtered out of the loop below.
    for (key, which) in [
        (
            "policy_liability",
            actuarial_math::product::Counterpart::PolicyLiability,
        ),
        (
            "policy_loan",
            actuarial_math::product::Counterpart::PolicyLoan,
        ),
        (
            "dividends_applied",
            actuarial_math::product::Counterpart::DividendsApplied,
        ),
    ] {
        if let Some(code) = accounts.get(key) {
            let account = chart.get_by_code(code).ok_or_else(|| {
                anyhow::anyhow!("ALM `{key}` maps to account '{code}', which is not in the chart")
            })?;
            mappings = mappings.with_counterpart(which, account.id);
        }
    }

    // Non-statutory reserve bases (e.g. `gaap_reserve` + `gaap_reserve_expense`
    // mapped to `00214001`/`00514051`, `tax_reserve` + `tax_reserve_expense`
    // mapped to `00214002`/`00514052`). Each configured basis posts to its own
    // separate 8-digit AA-BB-CC-DD account pair so bases never aggregate into
    // the same account balance (AGENTS.md §7).
    for &(basis, liab_key, exp_key) in
        insurance_core::alm::transaction_generator::NON_STATUTORY_RESERVE_BASES
    {
        match (accounts.get(liab_key), accounts.get(exp_key)) {
            (Some(liab_code), Some(exp_code)) => {
                let liab = chart.get_by_code(liab_code).ok_or_else(|| {
                    anyhow::anyhow!(
                        "ALM `{liab_key}` maps to account '{liab_code}', which is not in the chart"
                    )
                })?;
                let exp = chart.get_by_code(exp_code).ok_or_else(|| {
                    anyhow::anyhow!(
                        "ALM `{exp_key}` maps to account '{exp_code}', which is not in the chart"
                    )
                })?;
                mappings = mappings.with_reserve_basis_accounts(basis, liab.id, exp.id);
            }
            (Some(_), None) => {
                return Err(anyhow::anyhow!(
                    "ALM `{liab_key}` requires matching `{exp_key}` to post {basis} reserve movements"
                ));
            }
            (None, Some(_)) => {
                return Err(anyhow::anyhow!(
                    "ALM `{exp_key}` requires matching `{liab_key}` to post {basis} reserve movements"
                ));
            }
            (None, None) => {}
        }
    }

    // Sorted so an error names the same category every run rather than
    // following HashMap iteration.
    let mut names: Vec<&String> = accounts
        .keys()
        .filter(|k| {
            !matches!(
                k.as_str(),
                "cash"
                    | "reserve_expense"
                    | "suspense"
                    | "policy_liability"
                    | "policy_loan"
                    | "dividends_applied"
                    | "memo_offset"
                    | "memo_account_value"
                    | "memo_lives_in_force"
                    | "memo_policy_loan_balance"
                    | "memo_face_amount"
                    | "memo_surrender_value"
                    | "memo_guaranteed_cash_value"
            ) && !insurance_core::alm::transaction_generator::PAR_WL_MEMO_KEYS.contains(&k.as_str())
                && !insurance_core::alm::transaction_generator::NON_STATUTORY_RESERVE_BASES
                    .iter()
                    .any(|&(_, lk, ek)| k.as_str() == lk || k.as_str() == ek)
        })
        .collect();
    names.sort();

    for name in names {
        let code = &accounts[name];
        let legacy_overhead_alias =
            name == "expense_charge" && !accounts.contains_key("block_overhead");
        if legacy_overhead_alias {
            tracing::warn!(
                "deprecated `[alm.accounts] expense_charge` mapping used for block overhead; \
                 rename to `block_overhead`"
            );
        }

        // `unassigned` is a legal answer, and a different one from silence: the
        // category is inventoried and deliberately has no ledger home. It posts
        // nothing and the generator stays quiet about it, where an ABSENT
        // category now warns.
        if code == actuarial_math::product::mappings::UNASSIGNED {
            mappings = mappings.with_unassigned(category_from_mapping_key(name));
            if legacy_overhead_alias {
                mappings = mappings.with_unassigned(
                    actuarial_math::product::CashFlowCategory::Custom("block_overhead".to_string()),
                );
            }
            continue;
        }

        let account = chart.get_by_code(code).ok_or_else(|| {
            anyhow::anyhow!(
                "ALM category '{name}' maps to account '{code}', which is not in the chart"
            )
        })?;
        let category = category_from_mapping_key(name);
        // A reserve movement is not a cash flow — statutory accounting takes it
        // to the summary of operations (SSAP No. 51R ¶35) — so it settles
        // against `reserve_expense`, never the default.
        let counterpart = if category.is_reserve_movement() {
            reserve_counterpart
        } else {
            None
        };
        let mapping = actuarial_math::integration::transaction_generator::AccountMapping {
            account: account.id,
            counterpart,
        };
        mappings.category_accounts.insert(category, mapping);
        if legacy_overhead_alias {
            mappings.category_accounts.insert(
                actuarial_math::product::CashFlowCategory::Custom("block_overhead".to_string()),
                mapping,
            );
        }
    }

    insurance_core::alm::transaction_generator::apply_reinsurance_sub_accounts(&mut mappings);

    Ok(mappings)
}

/// ALM mappings for ONE product: the global `[alm.accounts]` map with the
/// product's own `[products.<CODE>.accounts]` overlaid on top.
///
/// Overlay rather than replace, because a product section states only what it
/// decides differently — `UL_BASIC` names `coi_charge` and `expense_charges`
/// and says nothing about `suspense`, `policy_liability` or the reserve
/// counterpart, all of which it still needs.
///
/// `expense_charge` SINGULAR is dropped from the product section, and this is
/// the subtle part of the function.
///
/// In `[alm.accounts]` block overhead is named `block_overhead` (with deprecated
/// fallback support for `expense_charge`) and posts to `00518500`. In a product
/// section `expense_charge` is the **per-policy charge deducted from account
/// value**, because that is the category name the UL product EMITS, and the load
/// requires an account for every emitted category.
///
/// Overlaying it would leak the product's per-policy charge mapping onto the
/// deprecated `expense_charge` key. The ALM path names per-policy quantities
/// after their `MonthlyPeriod` field, so the per-policy charge reaches the
/// ledger as `expense_charges` — plural — which the product section states
/// alongside it. Nothing is lost: both quantities post, to the accounts they
/// belong in.
pub(crate) fn build_product_account_mappings(
    chart: &ChartOfAccounts,
    alm_accounts: &HashMap<String, String>,
    product_code: &str,
    product_accounts: &HashMap<String, String>,
    items: &[actuarial_math::product::mappings::ItemMapping],
) -> anyhow::Result<actuarial_math::integration::transaction_generator::ExtensibleAccountMappings> {
    // A product stating the per-policy charge ONLY under the singular key would
    // lose it on this path, since the singular is dropped below. Say so rather
    // than posting it to suspense and calling that a warning.
    if product_accounts.contains_key("expense_charge")
        && !product_accounts.contains_key("expense_charges")
    {
        return Err(anyhow::anyhow!(
            "product '{product_code}' declares `expense_charge` but not `expense_charges`. \
             On the ALM path block overhead uses `block_overhead` (00518500) and the per-policy \
             deduction is `expense_charges` (plural, after its MonthlyPeriod field) — state both"
        ));
    }

    let mut merged = alm_accounts.clone();
    for (key, code) in product_accounts {
        // See above: on this path the singular belongs to block overhead.
        if key == "expense_charge" {
            continue;
        }
        merged.insert(key.clone(), code.clone());
    }
    // Siblings and non-item categories first, then the item DEFAULTS, then the
    // product's own overrides last. `merged` already has the product section
    // layered over `[alm.accounts]`, so applying items in between would let a
    // default beat an override — the items go on first and the product section
    // is re-applied after.
    //
    // The base is built from `merged`, not `[alm.accounts]` alone, so a product
    // that names its own counterpart takes it: a variable annuity settles its
    // charges, growth and releases against ITS account-value liability
    // (`policy_liability = "40214010"`, spec/variable-annuity D-5), not the UL
    // family's. A product naming no counterpart inherits the global one, as
    // before.
    let base = build_alm_account_mappings(chart, &merged)?;
    let with_items = apply_item_accounts(base, items, chart)?;
    apply_category_overrides(with_items, &merged, chart)
}

/// Layer a category -> account-code map over existing mappings.
///
/// Only the CATEGORY keys: `cash`, `suspense` and the counterparts were already
/// resolved when the base was built, and re-resolving them here would be a
/// second place that has to know which keys are siblings.
fn apply_category_overrides(
    mut mappings: actuarial_math::integration::transaction_generator::ExtensibleAccountMappings,
    accounts: &HashMap<String, String>,
    chart: &ChartOfAccounts,
) -> anyhow::Result<actuarial_math::integration::transaction_generator::ExtensibleAccountMappings> {
    let mut names: Vec<&String> = accounts
        .keys()
        .filter(|k| {
            !matches!(
                k.as_str(),
                "cash"
                    | "reserve_expense"
                    | "suspense"
                    | "policy_liability"
                    | "policy_loan"
                    | "dividends_applied"
                    | "memo_offset"
                    | "memo_account_value"
                    | "memo_lives_in_force"
                    | "memo_policy_loan_balance"
                    | "memo_face_amount"
                    | "memo_surrender_value"
                    | "memo_guaranteed_cash_value"
            ) && !insurance_core::alm::transaction_generator::PAR_WL_MEMO_KEYS.contains(&k.as_str())
                && !insurance_core::alm::transaction_generator::NON_STATUTORY_RESERVE_BASES
                    .iter()
                    .any(|&(_, lk, ek)| k.as_str() == lk || k.as_str() == ek)
        })
        .collect();
    names.sort();

    for name in names {
        let code = &accounts[name];
        if code == actuarial_math::product::mappings::UNASSIGNED {
            mappings = mappings.with_unassigned(category_from_mapping_key(name));
            continue;
        }
        let account = chart.get_by_code(code).ok_or_else(|| {
            anyhow::anyhow!("category '{name}' maps to account '{code}', which is not in the chart")
        })?;
        let category = category_from_mapping_key(name);
        // A reserve movement settles against the section's own
        // `reserve_expense` (SSAP No. 51R ¶35), never against cash. The base
        // may declare no ReserveChange at all — the ALM section does not,
        // since UL books no reserve — so the counterpart is read from the
        // merged accounts rather than inherited from a mapping that is not
        // there (issue #133 PR-3).
        let counterpart = if category.is_reserve_movement() {
            match accounts.get("reserve_expense") {
                Some(code) => Some(
                    chart
                        .get_by_code(code)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "`reserve_expense` maps to account '{code}', which is not in the \
                                 chart"
                            )
                        })?
                        .id,
                ),
                None => None,
            }
        } else {
            mappings
                .category_accounts
                .get(&category)
                .and_then(|m| m.counterpart)
        };
        mappings.category_accounts.insert(
            category,
            actuarial_math::integration::transaction_generator::AccountMapping {
                account: account.id,
                counterpart,
            },
        );
    }
    Ok(mappings)
}

/// Apply the item inventory's account decisions.
///
/// `[[items]]` is the DEFAULT answer for every projection item — the first
/// landing spot — and `[products.<CODE>.accounts]` overrides it where a product
/// disagrees. Applied before the product section for exactly that reason.
///
/// Until 2026-09-14 this section was validated at load and then never
/// consulted, so there were two declarations of where an item posts and they
/// diverged in silence: the inventory said `coi_charge` was `unassigned` while
/// the UL product section posted it to `G44450`. Validating a thing nobody
/// reads is worse than not having it, because it looks authoritative.
///
/// Keyed through the item's own `category()`, never through its NAME.
/// `from_str_flexible` does not know the plural spellings — it would turn
/// `death_claims` into `Custom("death_claims")` and quietly strand it away from
/// `CashFlowCategory::DeathClaim`, which is where the item actually posts.
///
/// `unassigned` is skipped, and means what it always meant: inventoried,
/// decided, no ledger home — so it falls through to suspense.
pub(crate) fn apply_item_accounts(
    mut mappings: actuarial_math::integration::transaction_generator::ExtensibleAccountMappings,
    items: &[actuarial_math::product::mappings::ItemMapping],
    chart: &ChartOfAccounts,
) -> anyhow::Result<actuarial_math::integration::transaction_generator::ExtensibleAccountMappings> {
    for entry in items {
        if entry.account == actuarial_math::product::mappings::UNASSIGNED {
            continue;
        }
        let Some(item) = actuarial_math::product::ProjectionItem::from_field_name(&entry.name)
        else {
            continue;
        };
        let account = chart.get_by_code(&entry.account).ok_or_else(|| {
            anyhow::anyhow!(
                "item '{}' maps to account '{}', which is not in the chart",
                entry.name,
                entry.account
            )
        })?;
        mappings.category_accounts.insert(
            item.category(),
            actuarial_math::integration::transaction_generator::AccountMapping {
                account: account.id,
                // None, so the ITEM's own counterpart applies. Stating one here
                // would override a property of the quantity with a property of
                // the mapping — the bug that booked COI charges against cash.
                counterpart: None,
            },
        );
    }
    Ok(mappings)
}

/// Apply the sub-account tags an item inventory declares.
///
/// The tags come from `[[items]]` (keyed by item name), while product-specific
/// account codes overlay the `[[items]].account` defaults from `[alm.accounts]`
/// and `[products.<CODE>.accounts]`. The sub-account tag describes the
/// quantity itself and does not vary with where it lands (e.g., COI charges
/// carry `"coi"` whether booked to `30417541` or `00110190`).
pub(crate) fn apply_sub_accounts(
    mut mappings: actuarial_math::integration::transaction_generator::ExtensibleAccountMappings,
    items: &[actuarial_math::product::mappings::ItemMapping],
) -> actuarial_math::integration::transaction_generator::ExtensibleAccountMappings {
    for entry in items {
        let Some(tag) = &entry.sub_account else {
            continue;
        };
        // Through the item's OWN category, not `from_str_flexible`. The item
        // inventory is total over `ProjectionItem`, and `category()` is the
        // canonical conversion — `from_str_flexible` carries special cases for
        // the standard spellings and does not know the plural ones, which is
        // exactly how a tag would attach to the wrong category.
        if let Some(item) = actuarial_math::product::ProjectionItem::from_field_name(&entry.name) {
            mappings = mappings.with_sub_account(item.category(), tag.clone());
        }
    }
    mappings
}

/// Fingerprint of the account mappings and chart a run posts through.
///
/// Every other input a run consumes is hashed into the manifest; this one was
/// not, and the gap was real rather than theoretical.
/// `config/product_mappings.toml` lives OUTSIDE `data_dir`, which
/// `hash_directory` walks, so editing it and re-running produced a different
/// ledger with nothing in the manifest to say anything had changed. A run was
/// reproducible in its numbers and not in its accounts.
///
/// Hashes the SOURCE BYTES rather than the parsed result, the way
/// `product_hashes` does for product files. That is deliberate: the bytes are
/// what the loader reads a few hundred lines later, so the fingerprint cannot
/// disagree with what was actually used. A comment-only edit moves the hash,
/// which is conservative and matches every other input here.
///
/// The chart is folded in because an account renamed or retyped changes what a
/// posting MEANS without changing a single mapping.
pub(crate) fn account_mapping_fingerprint_from_bytes(
    mapping_bytes: Option<&[u8]>,
    chart: &ChartOfAccounts,
) -> String {
    use actuarial_math::common::sha256_hex;

    let source = match mapping_bytes {
        Some(bytes) => format!("file:{}", sha256_hex(bytes)),
        None => "none".to_string(),
    };

    // Sorted so the digest is stable across chart iteration order.
    // Filter to active accounts so loading inactive accounts does not alter the digest.
    let mut rows: Vec<String> = chart
        .all_accounts()
        .filter(|a| a.is_active)
        .map(|a| format!("{}\t{:?}", a.account_code, a.account_type))
        .collect();
    rows.sort();

    sha256_hex(format!("{source}\n{}", rows.join("\n")).as_bytes())
}

#[cfg(test)]
pub(crate) fn account_mapping_fingerprint(
    mapping_source: Option<&std::path::Path>,
    chart: &ChartOfAccounts,
) -> String {
    use actuarial_math::common::sha256_hex;

    match mapping_source {
        Some(path) => match std::fs::read(path) {
            Ok(bytes) => account_mapping_fingerprint_from_bytes(Some(&bytes), chart),
            // Unreadable here means the load a few lines later fails loudly and
            // the run stops; record that we could not read it rather than
            // silently fingerprinting the fallback we are not using.
            Err(e) => {
                let mut rows: Vec<String> = chart
                    .all_accounts()
                    .filter(|a| a.is_active)
                    .map(|a| format!("{}\t{:?}", a.account_code, a.account_type))
                    .collect();
                rows.sort();
                sha256_hex(format!("file:unreadable:{e}\n{}", rows.join("\n")).as_bytes())
            }
        },
        None => account_mapping_fingerprint_from_bytes(None, chart),
    }
}

/// Formats a Unix epoch (seconds + milliseconds remainder) as an RFC 3339 UTC
/// string with millisecond precision: `"2026-05-11T12:34:56.789Z"`.
///
/// This is a pure-arithmetic implementation that avoids `chrono` runtime state
/// in the panic hook closure.
///
/// The algorithm converts total seconds to (year, month, day, hour, min, sec)
/// using the Gregorian calendar algorithm from the C standard (POSIX gmtime).
pub(crate) fn format_rfc3339_millis(secs: u64, ms: u32) -> String {
    use actuarial_math::product::{days_in_month, is_leap_year};

    let days_total = (secs / 86400) as u32;
    let time_of_day = (secs % 86400) as u32;

    let hour = time_of_day / 3600;
    let min = (time_of_day % 3600) / 60;
    let sec = time_of_day % 60;

    // Derive year and day-of-year from days_total (days since 1970-01-01).
    let mut year = 1970i32;
    let mut remaining = days_total;
    loop {
        let days_in_year = if is_leap_year(year) { 366 } else { 365 };
        if remaining < days_in_year {
            break;
        }
        remaining -= days_in_year;
        year += 1;
    }

    // Derive month and day from the day-of-year remainder.
    let mut month = 1u32;
    for m in 1..=12 {
        let dim = days_in_month(year, m);
        if remaining < dim {
            month = m;
            break;
        }
        remaining -= dim;
    }
    let day = remaining + 1;

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, hour, min, sec, ms
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three benefit outgoes post to accounts named for them. Surrenders
    /// posted to X5020 "Commission Expense" until 2026-09-07 — a code that
    /// happened to be free when the table was written, never reconciled.
    ///
    /// UNALLOCATED since 2026-09-14: this table serves runs that name no
    /// mapping file, and such a run has said nothing about which product family
    /// anything belongs to. `00` is the honest answer, not a placeholder.
    #[test]
    fn fallback_benefit_categories_post_to_benefit_accounts() {
        let chart = insurance_core::chart_of_accounts::ChartOfAccounts::from_standard_accounts();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/product_mappings.toml");
        let config = actuarial_math::product::ProductMappingConfig::load_from_file(&path).unwrap();
        for (item_name, expected) in [
            ("death_claims", "Death Benefits - Unallocated"),
            ("surrender_benefits", "Surrender Benefits - Unallocated"),
            ("maturity_benefit", "Maturity Benefits - Unallocated"),
        ] {
            let code = config
                .items
                .iter()
                .find(|i| i.name == item_name)
                .map(|i| i.account.as_str())
                .unwrap_or_else(|| panic!("{item_name} missing from config/product_mappings.toml"));
            let account = chart
                .get_by_code(code)
                .unwrap_or_else(|| panic!("{code} absent from the standard chart"));
            assert_eq!(account.description, expected, "{item_name} -> {code}");
        }
    }

    #[test]
    fn format_rfc3339_millis_epoch_zero() {
        assert_eq!(format_rfc3339_millis(0, 0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn format_rfc3339_millis_known_timestamp() {
        // 2026-05-11T00:00:00.000Z = 1778457600
        let result = format_rfc3339_millis(1_778_457_600, 0);
        assert_eq!(result, "2026-05-11T00:00:00.000Z");
    }

    #[test]
    fn format_rfc3339_millis_with_ms() {
        let result = format_rfc3339_millis(1_778_457_600, 789);
        assert_eq!(result, "2026-05-11T00:00:00.789Z");
    }

    #[test]
    fn format_rfc3339_millis_ends_in_z_and_has_three_decimal_digits() {
        let result = format_rfc3339_millis(1_747_000_000, 42);
        assert!(result.ends_with('Z'), "result must end in Z: {result}");
        // The dot-separated millisecond segment must be exactly 3 digits.
        let dot_pos = result.rfind('.').expect("must contain dot");
        let z_pos = result.rfind('Z').expect("must contain Z");
        let ms_str = &result[dot_pos + 1..z_pos];
        assert_eq!(
            ms_str.len(),
            3,
            "millisecond segment must be 3 digits: {ms_str}"
        );
    }
}

/// The bridge between the product files and the mapping config, and the trap
/// that overlaying the two sets.
#[cfg(test)]
mod product_account_overlay {
    use super::*;
    use insurance_core::ChartOfAccounts;

    fn alm() -> HashMap<String, String> {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/product_mappings.toml");
        let config = actuarial_math::product::ProductMappingConfig::load_from_file(&path).unwrap();
        config.alm.accounts
    }

    /// A fixed product books a reserve (issue #133 PR-3): its section names
    /// `ReserveChange` and `reserve_expense`, and the movement must settle
    /// against that expense — not against cash, and not against nothing
    /// because the ALM base never declared the category.
    #[test]
    fn a_sections_reserve_change_settles_against_its_own_reserve_expense() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let product: HashMap<String, String> = [
            ("ReserveChange".to_string(), "00214000".to_string()),
            ("reserve_expense".to_string(), "00514050".to_string()),
        ]
        .into_iter()
        .collect();
        let m = build_product_account_mappings(&chart, &alm(), "TERM_20", &product, &[])
            .expect("builds");
        let reserve = m
            .category_accounts
            .get(&actuarial_math::product::CashFlowCategory::ReserveChange)
            .expect("the section declared it");
        assert_eq!(
            Some(reserve.account),
            chart.get_by_code("00214000").map(|a| a.id)
        );
        assert_eq!(
            reserve.counterpart,
            chart.get_by_code("00514050").map(|a| a.id)
        );
    }

    /// `spec/ul-loans` REQ-504: through the shipped file, UL's loan items
    /// post to UL's accounts and whole life's to its own, and none of them
    /// is unassigned (so none reaches suspense).
    #[test]
    fn the_shipped_loan_items_post_to_each_familys_accounts() {
        use actuarial_math::product::CashFlowCategory;
        let chart = ChartOfAccounts::from_standard_accounts();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/product_mappings.toml");
        let config = actuarial_math::product::mappings::ProductMappingConfig::load_from_file(&path)
            .expect("shipped config loads");
        let wl_loan = actuarial_math::product::mappings::ProductMappingConfig::parse(
            r#"
[products.WL_20PAY_LOAN]
kind = "whole_life"
inforce_types = []
[products.WL_20PAY_LOAN.params]
loan_rate = 0.06
premium_years = 20
cash_value_factors = [0.0, 0.03, 0.06]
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
"#,
        )
        .expect("inline WL_20PAY_LOAN parses");
        for (product, section, loans, loss, opening) in [
            (
                "UL_BASIC",
                &config.products["UL_BASIC"].accounts,
                "30112500",
                "30512500",
                "30412500",
            ),
            (
                "WL_20PAY_LOAN",
                &wl_loan.products["WL_20PAY_LOAN"].accounts,
                "20112500",
                "20512500",
                "20412500",
            ),
        ] {
            let m = build_product_account_mappings(&chart, &alm(), product, section, &config.items)
                .expect("builds");
            let id = |code: &str| chart.get_by_code(code).map(|a| a.id).unwrap();
            for (item, code) in [
                ("loan_advanced", loans),
                ("loan_repaid", loans),
                ("loan_released_at_death", loans),
                ("loan_released_at_surrender", loans),
                ("loan_released_at_maturity", loans),
                ("loan_loss", loss),
                ("loan_opening", opening),
            ] {
                let got = m
                    .category_accounts
                    .get(&CashFlowCategory::Custom(item.into()))
                    .unwrap_or_else(|| panic!("{product}: {item} has no account"));
                assert_eq!(got.account, id(code), "{product}: {item}");
            }
        }
    }

    /// The overlay adds the product's decisions and keeps everything the
    /// product did not mention — `suspense`, the counterparts, the benefit
    /// accounts. A product section states only what it decides differently.
    #[test]
    fn the_product_section_overlays_rather_than_replaces() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let product: HashMap<String, String> = [("coi_charge".to_string(), "G44450".to_string())]
            .into_iter()
            .collect();

        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/product_mappings.toml");
        let config = actuarial_math::product::ProductMappingConfig::load_from_file(&path).unwrap();
        let m = build_product_account_mappings(
            &chart,
            &config.alm.accounts,
            "UL_BASIC",
            &product,
            &config.items,
        )
        .expect("builds");

        let coi = actuarial_math::product::CashFlowCategory::Custom("coi_charge".into());
        assert_eq!(
            m.account_for(&coi),
            chart.get_by_code("G44450").map(|a| a.id),
            "the product's own decision applies"
        );
        assert_eq!(
            m.suspense_account,
            chart.get_by_code("00110190").map(|a| a.id),
            "and everything it did not mention survives"
        );
        assert_eq!(
            m.account_for(&actuarial_math::product::CashFlowCategory::DeathClaim),
            chart.get_by_code("00516020").map(|a| a.id)
        );
    }

    /// The singular ALONE is refused. A product stating only `expense_charge`
    /// means the per-policy deduction — that is the category it emits — but on
    /// this path the singular belongs to block overhead, so the charge would
    /// vanish into suspense. The error names the fix.
    #[test]
    fn the_singular_alone_is_refused() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let product: HashMap<String, String> =
            [("expense_charge".to_string(), "G44470".to_string())]
                .into_iter()
                .collect();

        let err = build_product_account_mappings(&chart, &alm(), "UL_BASIC", &product, &[])
            .expect_err("must refuse");
        assert!(
            err.to_string().contains("expense_charges"),
            "the error names the fix: {err}"
        );
    }

    /// With BOTH stated, the singular is ignored on this path and block
    /// overhead keeps 00518500 — the collision the overlay exists to survive.
    #[test]
    fn the_singular_does_not_capture_block_overhead() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let product: HashMap<String, String> = [
            ("expense_charge".to_string(), "G44470".to_string()),
            ("expense_charges".to_string(), "G44470".to_string()),
        ]
        .into_iter()
        .collect();

        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/product_mappings.toml");
        let config = actuarial_math::product::ProductMappingConfig::load_from_file(&path).unwrap();
        let m = build_product_account_mappings(
            &chart,
            &config.alm.accounts,
            "UL_BASIC",
            &product,
            &config.items,
        )
        .expect("builds");
        assert_eq!(
            m.account_for(&actuarial_math::product::CashFlowCategory::Custom(
                "block_overhead".into()
            )),
            chart.get_by_code("00518500").map(|a| a.id),
            "block overhead stays on G&A"
        );
        assert_eq!(
            m.account_for(&actuarial_math::product::CashFlowCategory::Custom(
                "expense_charges".into()
            )),
            chart.get_by_code("G44470").map(|a| a.id),
            "and the per-policy charge goes where the product says"
        );
    }

    /// The plural alone is fine, and lands where the product says.
    #[test]
    fn the_plural_expense_charges_is_the_per_policy_item() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let product: HashMap<String, String> =
            [("expense_charges".to_string(), "G44470".to_string())]
                .into_iter()
                .collect();

        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/product_mappings.toml");
        let config = actuarial_math::product::ProductMappingConfig::load_from_file(&path).unwrap();
        let m = build_product_account_mappings(
            &chart,
            &config.alm.accounts,
            "UL_BASIC",
            &product,
            &config.items,
        )
        .expect("builds");
        assert_eq!(
            m.account_for(&actuarial_math::product::CashFlowCategory::Custom(
                "expense_charges".into()
            )),
            chart.get_by_code("G44470").map(|a| a.id)
        );
        // And block overhead is untouched, still on 00518500.
        assert_eq!(
            m.account_for(&actuarial_math::product::CashFlowCategory::Custom(
                "block_overhead".into()
            )),
            chart.get_by_code("00518500").map(|a| a.id)
        );
    }

    /// Existing configs that still specify `[alm.accounts] expense_charge`
    /// resolve `block_overhead` to that account without posting to suspense.
    #[test]
    fn deprecated_alm_expense_charge_maps_to_block_overhead_without_suspense() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let legacy_alm: HashMap<String, String> = [
            ("cash".to_string(), "00110100".to_string()),
            ("suspense".to_string(), "00110190".to_string()),
            ("expense_charge".to_string(), "00518500".to_string()),
        ]
        .into_iter()
        .collect();
        let product: HashMap<String, String> = [
            ("expense_charge".to_string(), "30417542".to_string()),
            ("expense_charges".to_string(), "30417542".to_string()),
        ]
        .into_iter()
        .collect();

        let m = build_product_account_mappings(&chart, &legacy_alm, "UL_BASIC", &product, &[])
            .expect("legacy [alm.accounts] expense_charge builds cleanly");
        assert_eq!(
            m.account_for(&actuarial_math::product::CashFlowCategory::Custom(
                "block_overhead".into()
            )),
            chart.get_by_code("00518500").map(|a| a.id),
            "deprecated [alm.accounts] expense_charge aliases block_overhead to 00518500"
        );
        assert_eq!(
            m.account_for(&actuarial_math::product::CashFlowCategory::Custom(
                "expense_charges".into()
            )),
            chart.get_by_code("30417542").map(|a| a.id),
            "product per-policy expense_charges stays on 30417542"
        );
    }

    /// Snake_case item keys (`death_claims`, `surrender_benefits`) in a product
    /// section map onto `DeathClaim` and `SurrenderBenefit` without requiring
    /// duplicate PascalCase lines.
    #[test]
    fn snake_case_item_overrides_map_to_standard_categories() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/product_mappings.toml");
        let config = actuarial_math::product::mappings::ProductMappingConfig::load_from_file(&path)
            .expect("shipped config loads");

        let synth_prods = actuarial_math::product::mappings::ProductMappingConfig::parse(
            r#"
[products.VA_GROWTH]
kind = "variable_annuity"
[products.VA_GROWTH.accounts]
death_claims = "40516020"
surrender_benefits = "40516530"
[products.VA_US_S]
kind = "variable_annuity"
[products.VA_US_S.accounts]
death_claims = "40516020"
surrender_benefits = "40516530"
[products.MYGA_US_S]
kind = "fixed_annuity"
[products.MYGA_US_S.accounts]
death_claims = "40516026"
surrender_benefits = "40516536"
"#,
        )
        .expect("inline snake_case product config parses");
        for (product, death_code, surr_code) in [
            ("VA_GROWTH", "40516020", "40516530"),
            ("VA_US_S", "40516020", "40516530"),
            ("MYGA_US_S", "40516026", "40516536"),
        ] {
            let section = &synth_prods.products[product].accounts;
            assert!(
                !section.contains_key("DeathClaim") && !section.contains_key("SurrenderBenefit"),
                "{product} should not carry duplicate DeathClaim/SurrenderBenefit keys"
            );
            let m = build_product_account_mappings(&chart, &alm(), product, section, &config.items)
                .expect("builds");
            assert_eq!(
                m.account_for(&actuarial_math::product::CashFlowCategory::DeathClaim),
                chart.get_by_code(death_code).map(|a| a.id),
                "{product} death_claims override"
            );
            assert_eq!(
                m.account_for(&actuarial_math::product::CashFlowCategory::SurrenderBenefit),
                chart.get_by_code(surr_code).map(|a| a.id),
                "{product} surrender_benefits override"
            );
        }
    }

    /// Config completeness gate (#491):
    /// - Every VA, RILA, and fixed-annuity product must route `maturity_benefit`
    ///   to its product-family account (`40516532` / `40516537`), never falling
    ///   back to unallocated `00516532` or Suspense `00110190`.
    /// - Every product declaring `av_released_at_death` or `av_released_at_lapse`
    ///   must also map `av_released_at_maturity` to a non-Suspense account.
    /// - Legacy GAAP-only presentation entries (`G44450`, `G44470`) must set
    ///   `basis_only = true` so they never leak onto Statutory statements.
    #[test]
    fn shipped_product_mappings_maturity_and_basis_isolation_are_complete() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/product_mappings.toml");
        let config = actuarial_math::product::mappings::ProductMappingConfig::load_from_file(&path)
            .expect("shipped config loads");

        let suspense_id = chart.get_by_code("00110190").map(|a| a.id).unwrap();
        let unallocated_maturity_id = chart.get_by_code("00516532").map(|a| a.id).unwrap();

        for (code, prod) in &config.products {
            let m = build_product_account_mappings(
                &chart,
                &config.alm.accounts,
                code,
                &prod.accounts,
                &config.items,
            )
            .unwrap_or_else(|e| panic!("product {code} account mappings failed: {e}"));

            let kind = prod.kind.as_str();
            if matches!(kind, "variable_annuity" | "rila" | "fixed_annuity") {
                let want_code = if kind == "fixed_annuity" {
                    "40516537"
                } else {
                    "40516532"
                };
                let want_id = chart.get_by_code(want_code).map(|a| a.id);
                let got_id =
                    m.account_for(&actuarial_math::product::CashFlowCategory::MaturityBenefit);
                assert_ne!(
                    got_id,
                    Some(unallocated_maturity_id),
                    "{code} ({kind}) fell back to unallocated 00516532 on maturity_benefit"
                );
                assert_ne!(
                    got_id,
                    Some(suspense_id),
                    "{code} ({kind}) fell back to Suspense on maturity_benefit"
                );
                assert_eq!(
                    got_id, want_id,
                    "{code} ({kind}) maturity_benefit should resolve to {want_code}"
                );
            }

            if prod.accounts.contains_key("av_released_at_death")
                || prod.accounts.contains_key("av_released_at_lapse")
            {
                let got_mat = m.account_for(&actuarial_math::product::CashFlowCategory::Custom(
                    "av_released_at_maturity".into(),
                ));
                assert!(
                    got_mat.is_some() && got_mat != Some(suspense_id),
                    "{code} maps av_released_at_death/lapse but av_released_at_maturity resolved to {got_mat:?} (Suspense={suspense_id})"
                );
            }
        }

        for legacy in ["G44450", "G44470"] {
            let entry = config
                .presentation
                .iter()
                .find(|p| p.account == legacy)
                .unwrap_or_else(|| panic!("missing [[presentation]] entry for {legacy}"));
            assert!(
                entry.basis_only,
                "{legacy} must set basis_only = true so it never leaks onto Statutory statements"
            );
            assert!(
                entry.gaap.is_some(),
                "{legacy} must define gaap presentation"
            );
            assert!(
                entry.statutory.is_none(),
                "{legacy} is GAAP-only and must omit statutory presentation"
            );
        }
    }
}

/// The fingerprint that closes the one input a run did not record.
#[cfg(test)]
mod account_mapping_fingerprint_tests {
    use super::*;
    use insurance_core::ChartOfAccounts;
    use std::io::Write;

    fn temp_mapping(body: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().expect("temp file");
        f.write_all(body.as_bytes()).expect("write");
        f.flush().expect("flush");
        f
    }

    /// The load-bearing property. Editing the mapping file must move the
    /// fingerprint — otherwise the manifest still cannot tell two runs apart,
    /// which is the whole defect.
    #[test]
    fn editing_the_mapping_moves_the_fingerprint() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let a = temp_mapping("[alm.accounts]\ncash = \"A1010\"\n");
        let b = temp_mapping("[alm.accounts]\ncash = \"A1020\"\n");

        assert_ne!(
            account_mapping_fingerprint(Some(a.path()), &chart),
            account_mapping_fingerprint(Some(b.path()), &chart)
        );
    }

    /// And an unchanged file must NOT move it, or the fingerprint is noise and
    /// nobody will trust it.
    #[test]
    fn an_unchanged_mapping_keeps_the_fingerprint() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let f = temp_mapping("[alm.accounts]\ncash = \"A1010\"\n");

        assert_eq!(
            account_mapping_fingerprint(Some(f.path()), &chart),
            account_mapping_fingerprint(Some(f.path()), &chart),
            "must be a pure function of its inputs"
        );
    }

    /// A run that names no file still gets a fingerprint, covering the built-in
    /// fallback — and it differs from any file-based one, so "which path did
    /// this run take" is answerable from the manifest.
    #[test]
    fn the_builtin_fallback_is_fingerprinted_too_and_differs() {
        let chart = ChartOfAccounts::from_standard_accounts();
        let f = temp_mapping("[alm.accounts]\ncash = \"A1010\"\n");

        let builtin = account_mapping_fingerprint(None, &chart);
        assert!(!builtin.is_empty());
        assert_ne!(builtin, account_mapping_fingerprint(Some(f.path()), &chart));
    }

    /// The chart is folded in, because renaming or retyping an account changes
    /// what a posting MEANS without touching a single mapping.
    #[test]
    fn changing_the_chart_moves_the_fingerprint() {
        use insurance_core::{Account, AccountType};

        let full = ChartOfAccounts::from_standard_accounts();
        let trimmed = ChartOfAccounts::from_accounts(vec![Account {
            id: uuid::Uuid::new_v4(),
            account_code: "A1010".to_string(),
            description: "Cash".to_string(),
            account_type: AccountType::Asset,
            is_active: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }]);

        assert_ne!(
            account_mapping_fingerprint(None, &full),
            account_mapping_fingerprint(None, &trimmed)
        );
    }

    /// It must not depend on the account ids, which are fresh UUIDs on every
    /// `from_standard_accounts()`. If it did, every run would differ from every
    /// other and the fingerprint would mean nothing.
    #[test]
    fn the_fingerprint_is_stable_across_chart_rebuilds() {
        assert_eq!(
            account_mapping_fingerprint(None, &ChartOfAccounts::from_standard_accounts()),
            account_mapping_fingerprint(None, &ChartOfAccounts::from_standard_accounts()),
        );
    }

    #[test]
    fn inactive_accounts_do_not_alter_account_mapping_fingerprint() {
        use insurance_core::{Account, AccountType};

        let active_only = ChartOfAccounts::from_standard_accounts();
        let mut with_inactive_vec: Vec<Account> = active_only.all_accounts().cloned().collect();
        with_inactive_vec.push(Account {
            id: uuid::Uuid::new_v4(),
            account_code: "Z9999".to_string(),
            description: "Retired Legacy Account".to_string(),
            account_type: AccountType::Expense,
            is_active: false,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        });
        let with_inactive = ChartOfAccounts::from_accounts(with_inactive_vec);

        assert_eq!(
            account_mapping_fingerprint(None, &active_only),
            account_mapping_fingerprint(None, &with_inactive),
        );
    }

    #[test]
    fn product_account_overrides_exclude_non_statutory_reserve_basis_keys_from_categories() {
        use actuarial_math::product::CashFlowCategory;

        let chart = ChartOfAccounts::from_standard_accounts();
        let alm = HashMap::from([
            ("cash".to_string(), "00110100".to_string()),
            ("suspense".to_string(), "00110190".to_string()),
        ]);
        let product = HashMap::from([
            ("gaap_reserve".to_string(), "00214001".to_string()),
            ("gaap_reserve_expense".to_string(), "00514051".to_string()),
        ]);

        let mapped = build_product_account_mappings(&chart, &alm, "TEST_UL", &product, &[])
            .expect("product account mappings must build");
        assert!(
            mapped.reserve_basis_accounts.contains_key("gaap"),
            "gaap reserve pair must populate reserve_basis_accounts"
        );
        assert!(
            !mapped
                .category_accounts
                .contains_key(&CashFlowCategory::Custom("gaap_reserve".to_string())),
            "gaap_reserve must not leak into category_accounts"
        );
        assert!(
            !mapped
                .category_accounts
                .contains_key(&CashFlowCategory::Custom(
                    "gaap_reserve_expense".to_string()
                )),
            "gaap_reserve_expense must not leak into category_accounts"
        );
    }

    #[test]
    fn resolve_relative_joins_relative_and_preserves_absolute_paths() {
        let base = Path::new("/workspace/data");
        assert_eq!(
            resolve_relative(base, "tables/coi.csv"),
            PathBuf::from("/workspace/data/tables/coi.csv")
        );
        assert_eq!(
            resolve_relative(base, "/etc/custom.csv"),
            PathBuf::from("/etc/custom.csv")
        );
    }
}
