//! Product Mapping Configuration
//!
//! Maps product output variables (cash flow categories) to Chart of Accounts
//! codes. Supports three-level resolution: defaults -> product-specific -> block-level.
//!
//! # Configuration File Format
//!
//! ```toml
//! [defaults]
//! cash = "A11010"
//! PremiumReceived = "R41010"
//! DeathClaim = "X52010"
//!
//! [products.TERM_20]
//! # Uses all defaults
//!
//! [products.UL_BASIC]
//! coi_charge = "R41020"
//! expense_charge = "X53010"
//!
//! [blocks.GAAP_BLOCK]
//! PremiumReceived = "G41010"
//! DeathClaim = "G52010"
//! ```
//!
//! # Resolution Order
//!
//! 1. Block-level override (if block code provided)
//! 2. Product-specific mapping
//! 3. Default mapping
//!
//! If a category has no mapping at any level, it is reported as unmapped.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use crate::error::{ActuarialError, ActuarialResult};

use super::CashFlowCategory;

// ============================================================================
// Configuration Types
// ============================================================================

/// The `[alm]` section.
///
/// Only `accounts` today. It is a struct rather than a bare map so that adding
/// a sibling key later does not change the shape of the file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlmSection {
    /// Cash-flow category -> Chart of Accounts code, including `cash`.
    #[serde(default)]
    pub accounts: HashMap<String, String>,
}

/// One `[products.<CODE>]` declaration.
///
/// Constructor parameters and account codes are separate tables rather than one
/// flat map. Flattening them would put `term_years` and `PremiumReceived` in the
/// same namespace, so a future parameter sharing a name with a cash-flow
/// category would silently shadow it. Separating them makes that impossible
/// instead of unlikely.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductSection {
    /// Optional name of a `[product_templates.<NAME>]` base section whose
    /// `kind`, `params`, `accounts`, and `valuation_bases` are inherited and
    /// overlaid by this section (audit item C11). `inforce_types` is never
    /// inherited so each concrete product owns its labels explicitly.
    #[serde(default)]
    pub extends: Option<String>,

    /// Product mechanism, registered in Rust. Configuration selects among
    /// mechanisms; it cannot define one.
    #[serde(default)]
    pub kind: String,

    /// Inforce labels that resolve to this product code. A label claimed by
    /// two products is a load error — see `ProductMappingConfig::validate`.
    #[serde(default)]
    pub inforce_types: Vec<String>,

    /// Parameters for this product's `kind`, e.g. `term_years` for
    /// `term_life`. Kept untyped here so the shared config struct does not
    /// grow a field per kind; each kind's constructor reads what it needs.
    #[serde(default)]
    pub params: HashMap<String, toml::Value>,

    /// Cash-flow category -> Chart of Accounts code. Declared in full: nothing
    /// is inherited from `[defaults]`, which ships empty.
    #[serde(default)]
    pub accounts: HashMap<String, String>,

    /// The valuation bases a FIXED product resolves against, by name — the
    /// same shape a UL product declares in its own TOML. `best_estimate`
    /// feeds the outer loop; `statutory` is the basis its reserve is computed
    /// on (spec fixed-products-in-blocks DEC-6). A UL product leaves this
    /// empty: its bases live in `data/products/*.toml`.
    #[serde(default)]
    pub valuation_bases: Vec<FixedValuationBasis>,

    /// Optional versioned valuation rules (`spec/valuation-versioning`, `#628`
    /// Track 3A, `#639` `VAL-01`) governing per-cohort basis/method/edition/bundle
    /// selection across valuation-date, issue-date, and transition-election rules.
    #[serde(default)]
    pub valuation_rules: Vec<crate::common::ValuationRuleDecl>,
}

/// One named basis of a fixed product: the assumption bundle it resolves to.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixedValuationBasis {
    pub name: String,
    pub assumption_set: String,
}

impl ProductSection {
    /// Read a `u32` parameter, naming the product and parameter on failure.
    pub fn u32_param(&self, product_code: &str, name: &str) -> ActuarialResult<u32> {
        let v = self.params.get(name).ok_or_else(|| {
            ActuarialError::MissingData(format!(
                "product '{product_code}' (kind '{}') is missing required parameter '{name}'",
                self.kind
            ))
        })?;
        v.as_integer()
            .and_then(|i| u32::try_from(i).ok())
            .ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "product '{product_code}': parameter '{name}' must be a non-negative integer, got {v}"
                ))
            })
    }
}

/// The account value that means "inventoried, but no accounting home chosen".
///
/// Legal, and different in kind from an item being absent. An absent item is a
/// load error; an `unassigned` one posts nothing, on purpose, and says so.
pub const UNASSIGNED: &str = "unassigned";

/// Where one [`ProjectionItem`](super::ProjectionItem) lands in the ledger.
///
/// `direction` is deliberately NOT a field here. Which way money moves is a
/// property of the quantity — a premium is income wherever it is booked — so it
/// comes from the item itself and data cannot contradict code. What IS a
/// judgment, and therefore data, is the account and the sub-account.
///
/// See `spec/transaction-account-mapping` D-2 and D-7.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemMapping {
    /// The item's name, matching its `MonthlyPeriod` field.
    pub name: String,
    /// Chart of Accounts code, or [`UNASSIGNED`].
    pub account: String,
    /// Optional dimension on the posting. `R4040` + `"coi"` is read as
    /// `R4040-001`-style detail; it is a tag, never an account code of its own,
    /// so it needs no chart row (D-7).
    #[serde(default)]
    pub sub_account: Option<String>,
    /// Override the item's default counterpart. Omitted means the item's own —
    /// which is right for every item shipped today.
    #[serde(default)]
    pub counterpart: Option<String>,
}

/// How one account is classified on one basis.
///
/// The pair is the point: a statement LINE without a class cannot be summed,
/// and a class without a line cannot be presented. Both vary by basis, which
/// is the whole reason this type exists rather than a field on the account.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StatementLine {
    /// The line it rolls into, e.g. "Premium Income".
    pub line: String,
    /// How it is classified on that basis.
    pub class: StatementClass,
}

/// A statement classification, independent of `insurance-core`'s `AccountType`.
///
/// Deliberately a separate type. `AccountType` sits on the ACCOUNT and can hold
/// only one answer; the whole point here is that the answer differs by basis —
/// universal-life premium is revenue statutorily and a policyholder deposit
/// under FAS 97, from the same posting.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum StatementClass {
    Asset,
    Liability,
    Equity,
    Revenue,
    Expense,
}

/// Where one account appears on the financial statements, per basis.
///
/// The account is the fact; the presentation is the opinion. A ledger coded
/// this way posts once and is read many ways, which is how a real general
/// ledger serves statutory and GAAP from the same entries — rather than
/// carrying a basis letter in the account code and posting twice.
///
/// **Partial on purpose.** An account with no entry here falls back to its
/// `AccountType`, which is what every account did before this existed. Filling
/// it in is incremental and never a prerequisite for posting.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresentationEntry {
    /// Chart of Accounts code this describes.
    pub account: String,
    /// When `true`, this account appears ONLY on the financial statements whose
    /// basis is explicitly populated on this entry (`statutory`, `gaap`, `tax`),
    /// and is omitted from other bases' statements (it still appears on the raw
    /// carrying trial balance). Used for basis-specific reserve accounts so a
    /// statutory statement never displays GAAP or tax reserves.
    #[serde(default)]
    pub basis_only: bool,
    /// Statutory presentation. Omitted means "as the account's own type says"
    /// unless `basis_only` is `true` (in which case it is omitted).
    #[serde(default)]
    pub statutory: Option<StatementLine>,
    /// GAAP presentation. Omitted means the same.
    #[serde(default)]
    pub gaap: Option<StatementLine>,
    /// Tax presentation (IRC §807). Omitted means the same.
    #[serde(default)]
    pub tax: Option<StatementLine>,
}

/// Product mapping configuration loaded from TOML.
///
/// Three-level resolution: defaults -> product-specific -> block-level overrides.
#[derive(Debug, Clone, Deserialize)]
pub struct ProductMappingConfig {
    /// Default mappings applied to all products unless overridden
    #[serde(default)]
    pub defaults: HashMap<String, String>,

    /// Reusable product templates referenced by `[products.<CODE>].extends`
    /// (audit item C11). Templates are NOT concrete products and are not
    /// registered in `products`.
    #[serde(default)]
    pub product_templates: HashMap<String, ProductSection>,

    /// Product declarations keyed by product code. Each section says what the
    /// product IS (`kind` + params), which inforce labels resolve to it, and
    /// which account each of its categories posts to.
    #[serde(default)]
    pub products: HashMap<String, ProductSection>,

    /// Block-level overrides keyed by block code
    #[serde(default)]
    pub blocks: HashMap<String, HashMap<String, String>>,

    /// How accounts appear on the statements, per basis. Partial by design —
    /// see [`PresentationEntry`].
    #[serde(default)]
    pub presentation: Vec<PresentationEntry>,

    /// Where each projection item lands in the ledger.
    ///
    /// Must be **total**: an entry per
    /// [`ProjectionItem`](super::ProjectionItem), or the load fails naming what
    /// is missing. That is the whole point — an item nobody decided about used
    /// to be skipped in silence.
    #[serde(default)]
    pub items: Vec<ItemMapping>,

    /// Asset/liability management cash flows.
    ///
    /// A sibling of `products`, not one of them: the ALM path emits
    /// block-aggregate transactions with no `policy_id`, so per-product
    /// resolution does not apply and there is exactly one set of mappings.
    #[serde(default)]
    pub alm: AlmSection,
}

impl ProductMappingConfig {
    /// Load mappings from a TOML file.
    pub fn load_from_file(path: impl AsRef<Path>) -> ActuarialResult<Self> {
        let content = std::fs::read_to_string(path.as_ref()).map_err(|e| {
            ActuarialError::MissingData(format!("Failed to read mapping file: {}", e))
        })?;
        Self::parse(&content)
    }

    /// Parse mappings from a TOML string and resolve `[product_templates.*]`
    /// inheritance on `[products.*]` sections.
    pub fn parse(toml_content: &str) -> ActuarialResult<Self> {
        let mut cfg: Self = toml::from_str(toml_content).map_err(|e| {
            ActuarialError::MissingData(format!("Failed to parse mapping config: {}", e))
        })?;
        cfg.resolve_product_templates()?;
        let mut codes: Vec<&String> = cfg.products.keys().collect();
        codes.sort();
        for code in codes {
            let sec = &cfg.products[code];
            if !sec.valuation_rules.is_empty() {
                crate::common::validate_product_valuation_rules(code, &sec.valuation_rules, false)
                    .map_err(ActuarialError::Validation)?;
            }
        }
        Ok(cfg)
    }

    /// Resolve `extends = "<template>"` inheritance chains on
    /// `product_templates` and `products` (C11).
    fn resolve_product_templates(&mut self) -> ActuarialResult<()> {
        fn merge_child_over_base(base: &ProductSection, child: &ProductSection) -> ProductSection {
            let mut params = base.params.clone();
            for (k, v) in &child.params {
                params.insert(k.clone(), v.clone());
            }
            let mut accounts = base.accounts.clone();
            for (k, v) in &child.accounts {
                accounts.insert(k.clone(), v.clone());
            }
            ProductSection {
                extends: None,
                kind: if child.kind.is_empty() {
                    base.kind.clone()
                } else {
                    child.kind.clone()
                },
                inforce_types: child.inforce_types.clone(),
                params,
                accounts,
                valuation_bases: if child.valuation_bases.is_empty() {
                    base.valuation_bases.clone()
                } else {
                    child.valuation_bases.clone()
                },
                valuation_rules: if child.valuation_rules.is_empty() {
                    base.valuation_rules.clone()
                } else {
                    child.valuation_rules.clone()
                },
            }
        }

        fn resolve_template(
            name: &str,
            templates: &HashMap<String, ProductSection>,
            resolved: &mut HashMap<String, ProductSection>,
            visiting: &mut Vec<String>,
        ) -> ActuarialResult<ProductSection> {
            if let Some(done) = resolved.get(name) {
                return Ok(done.clone());
            }
            if visiting.iter().any(|v| v == name) {
                return Err(ActuarialError::Validation(format!(
                    "cyclic product_templates inheritance involving '{name}' ({})",
                    visiting.join(" -> ")
                )));
            }
            let raw = templates.get(name).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "unknown product_templates entry '{name}' referenced by `extends`"
                ))
            })?;
            visiting.push(name.to_string());
            let out = if let Some(parent_name) = &raw.extends {
                let parent = resolve_template(parent_name, templates, resolved, visiting)?;
                merge_child_over_base(&parent, raw)
            } else {
                raw.clone()
            };
            visiting.pop();
            resolved.insert(name.to_string(), out.clone());
            Ok(out)
        }

        let mut resolved_templates = HashMap::with_capacity(self.product_templates.len());
        let template_names: Vec<String> = self.product_templates.keys().cloned().collect();
        let mut visiting = Vec::new();
        for name in &template_names {
            resolve_template(
                name,
                &self.product_templates,
                &mut resolved_templates,
                &mut visiting,
            )?;
        }

        let product_names: Vec<String> = self.products.keys().cloned().collect();
        for code in product_names {
            let needs_parent = self.products[&code].extends.clone();
            if let Some(parent_name) = needs_parent {
                let parent = resolved_templates.get(&parent_name).ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "product '{code}' extends unknown template '{parent_name}'; \
                         declare [product_templates.{parent_name}]"
                    ))
                })?;
                let child = self.products.get(&code).expect("product exists");
                let merged = merge_child_over_base(parent, child);
                self.products.insert(code, merged);
            }
        }
        self.product_templates = resolved_templates;
        Ok(())
    }

    /// Create an empty configuration.
    pub fn empty() -> Self {
        Self {
            defaults: HashMap::new(),
            product_templates: HashMap::new(),
            products: HashMap::new(),
            blocks: HashMap::new(),
            items: Vec::new(),
            alm: AlmSection::default(),
            presentation: Vec::new(),
        }
    }

    /// Builder method: add a default mapping.
    pub fn with_default(mut self, category: &str, account_code: &str) -> Self {
        self.defaults
            .insert(category.to_string(), account_code.to_string());
        self
    }

    /// Builder method: add a product-specific mapping.
    pub fn with_product_mapping(
        mut self,
        product_code: &str,
        category: &str,
        account_code: &str,
    ) -> Self {
        self.products
            .entry(product_code.to_string())
            .or_default()
            .accounts
            .insert(category.to_string(), account_code.to_string());
        self
    }

    /// Builder method: add a block-level override.
    pub fn with_block_override(
        mut self,
        block_code: &str,
        category: &str,
        account_code: &str,
    ) -> Self {
        self.blocks
            .entry(block_code.to_string())
            .or_default()
            .insert(category.to_string(), account_code.to_string());
        self
    }

    /// Resolve the account code for a given category.
    ///
    /// Resolution order: block override -> product-specific -> defaults.
    pub fn resolve(
        &self,
        product_code: &str,
        block_code: Option<&str>,
        category: &CashFlowCategory,
    ) -> Option<String> {
        let key = category.to_string();

        // 1. Block-level override
        if let Some(block) = block_code
            && let Some(block_mappings) = self.blocks.get(block)
            && let Some(code) = block_mappings.get(&key)
        {
            return Some(code.clone());
        }

        // 2. Product-specific mapping
        if let Some(section) = self.products.get(product_code)
            && let Some(code) = section.accounts.get(&key)
        {
            return Some(code.clone());
        }

        // 3. Default mapping
        self.defaults.get(&key).cloned()
    }

    /// Resolve the cash account code (the double-entry "other side").
    pub fn resolve_cash_account(
        &self,
        product_code: &str,
        block_code: Option<&str>,
    ) -> Option<String> {
        self.resolve_key(product_code, block_code, "cash")
    }

    /// Resolve the reserve-expense account code — the other side of a reserve
    /// movement, which never posts against cash. Required by every product
    /// that emits `ReserveChange`.
    pub fn resolve_reserve_expense_account(
        &self,
        product_code: &str,
        block_code: Option<&str>,
    ) -> Option<String> {
        self.resolve_key(product_code, block_code, "reserve_expense")
    }

    /// Resolve the suspense account code — where a category with no mapping
    /// posts, so that the amount lands in the ledger rather than nowhere.
    ///
    /// Optional. A product that names none keeps the older behaviour, in which
    /// an unmapped category posts nothing at all.
    pub fn resolve_suspense_account(
        &self,
        product_code: &str,
        block_code: Option<&str>,
    ) -> Option<String> {
        self.resolve_key(product_code, block_code, "suspense")
    }

    fn resolve_key(
        &self,
        product_code: &str,
        block_code: Option<&str>,
        key: &str,
    ) -> Option<String> {
        if let Some(block) = block_code
            && let Some(block_mappings) = self.blocks.get(block)
            && let Some(code) = block_mappings.get(key)
        {
            return Some(code.clone());
        }

        if let Some(section) = self.products.get(product_code)
            && let Some(code) = section.accounts.get(key)
        {
            return Some(code.clone());
        }

        self.defaults.get(key).cloned()
    }

    /// Resolve all mappings for a product's declared categories.
    ///
    /// Returns a [`ResolvedMappings`] with the resolved codes and any unmapped categories.
    pub fn resolve_all(
        &self,
        product_code: &str,
        block_code: Option<&str>,
        categories: &[CashFlowCategory],
    ) -> ResolvedMappings {
        let mut mappings = HashMap::new();
        let mut unmapped = Vec::new();

        for category in categories {
            match self.resolve(product_code, block_code, category) {
                Some(code) => {
                    mappings.insert(category.clone(), code);
                }
                None => {
                    unmapped.push(category.clone());
                }
            }
        }

        let cash_account = self.resolve_cash_account(product_code, block_code);
        let reserve_expense_account =
            self.resolve_reserve_expense_account(product_code, block_code);

        ResolvedMappings {
            mappings,
            cash_account,
            reserve_expense_account,
            unmapped,
        }
    }

    /// Validate that all declared categories for a product have mappings.
    ///
    /// Returns the list of unmapped categories (empty if all are mapped).
    pub fn validate_product(
        &self,
        product_code: &str,
        block_code: Option<&str>,
        categories: &[CashFlowCategory],
    ) -> Vec<CashFlowCategory> {
        self.resolve_all(product_code, block_code, categories)
            .unmapped
    }

    /// Every projection item has exactly one entry, and every entry names a
    /// real item.
    ///
    /// This is the inversion the spec exists for. The transaction generator's
    /// rule is that *"categories that have no mapping are silently skipped"* —
    /// so a quantity nobody decided about vanishes without a word. Here a
    /// missing item is a **load error naming it**, and an item deliberately
    /// left out of the ledger says so with [`UNASSIGNED`] instead of by absence.
    ///
    /// Returns every problem at once rather than the first, so one run tells
    /// the author everything to fix.
    pub fn validate_items(&self) -> Result<(), Vec<String>> {
        use super::ProjectionItem;

        let mut problems = Vec::new();
        let mut seen: Vec<&str> = Vec::new();

        for entry in &self.items {
            if ProjectionItem::from_field_name(&entry.name).is_none() {
                problems.push(format!(
                    "item mapping '{}' names no known projection item",
                    entry.name
                ));
            }
            if seen.contains(&entry.name.as_str()) {
                problems.push(format!("item '{}' is mapped more than once", entry.name));
            }
            seen.push(&entry.name);

            if let Some(c) = &entry.counterpart
                && !matches!(
                    c.as_str(),
                    "cash" | "policy_liability" | "policy_loan" | "dividends_applied"
                )
            {
                problems.push(format!(
                    "item '{}': counterpart '{c}' is not one of cash, policy_liability, \
                     policy_loan, dividends_applied",
                    entry.name
                ));
            }
            if entry.account.is_empty() {
                problems.push(format!(
                    "item '{}': account is empty; use \"{UNASSIGNED}\" to say it has no \
                     accounting home yet",
                    entry.name
                ));
            }
        }

        for item in ProjectionItem::ALL {
            if !seen.contains(&item.field_name()) {
                problems.push(format!(
                    "projection item '{}' has no mapping entry; give it an account or \"{UNASSIGNED}\"",
                    item.field_name()
                ));
            }
        }

        problems.sort();
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }

    /// The distinct `sub_account` values in the mapping, with how many entries
    /// use each.
    ///
    /// The vocabulary is the file itself (D-7), so a typo silently creates a
    /// bucket. A value used exactly once is worth a look. This is a lint the
    /// caller reports, not a constraint — a closed enum would put the bucket
    /// list back in code, which is what the dimension exists to avoid.
    pub fn sub_account_usage(&self) -> Vec<(String, usize)> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for entry in &self.items {
            if let Some(sa) = &entry.sub_account {
                *counts.entry(sa.as_str()).or_default() += 1;
            }
        }
        let mut out: Vec<(String, usize)> = counts
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        out.sort();
        out
    }
}

// ============================================================================
// Resolved Mappings
// ============================================================================

/// Resolved mappings for a specific product and block combination.
#[derive(Debug, Clone)]
pub struct ResolvedMappings {
    /// Category -> account code mappings
    pub mappings: HashMap<CashFlowCategory, String>,
    /// The cash account code (for the "other side" of double-entry)
    pub cash_account: Option<String>,
    /// The reserve-expense account code (the other side of a reserve movement)
    pub reserve_expense_account: Option<String>,
    /// Categories that could not be resolved
    pub unmapped: Vec<CashFlowCategory>,
}

impl ResolvedMappings {
    /// Whether all categories were successfully mapped, including the
    /// reserve-expense account when a reserve movement is among them.
    pub fn is_complete(&self) -> bool {
        self.unmapped.is_empty() && self.cash_account.is_some() && !self.needs_reserve_expense()
    }

    /// A reserve-moving category is mapped but no reserve-expense account is.
    pub fn needs_reserve_expense(&self) -> bool {
        self.reserve_expense_account.is_none()
            && self
                .mappings
                .keys()
                .any(CashFlowCategory::is_reserve_movement)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> ProductMappingConfig {
        ProductMappingConfig::empty()
            .with_default("cash", "A11010")
            .with_default("PremiumReceived", "R41010")
            .with_default("DeathClaim", "X52010")
            .with_default("SurrenderBenefit", "X52020")
            .with_default("ReserveChange", "L31010")
            .with_product_mapping("UL_BASIC", "coi_charge", "R41020")
            .with_product_mapping("UL_BASIC", "expense_charge", "X53010")
            .with_block_override("GAAP_BLOCK", "PremiumReceived", "G41010")
            .with_block_override("GAAP_BLOCK", "DeathClaim", "G52010")
    }

    #[test]
    fn test_resolve_defaults() {
        let config = sample_config();
        let result = config.resolve("TERM_20", None, &CashFlowCategory::PremiumReceived);
        assert_eq!(result, Some("R41010".to_string()));
    }

    #[test]
    fn test_resolve_product_specific() {
        let config = sample_config();
        let coi = CashFlowCategory::Custom("coi_charge".to_string());
        let result = config.resolve("UL_BASIC", None, &coi);
        assert_eq!(result, Some("R41020".to_string()));
    }

    #[test]
    fn test_resolve_block_override() {
        let config = sample_config();
        let result = config.resolve(
            "TERM_20",
            Some("GAAP_BLOCK"),
            &CashFlowCategory::PremiumReceived,
        );
        assert_eq!(result, Some("G41010".to_string()));
    }

    #[test]
    fn test_resolve_fallthrough() {
        let config = sample_config();
        // SurrenderBenefit has no block override, should fall through to defaults
        let result = config.resolve(
            "TERM_20",
            Some("GAAP_BLOCK"),
            &CashFlowCategory::SurrenderBenefit,
        );
        assert_eq!(result, Some("X52020".to_string()));
    }

    #[test]
    fn test_resolve_unmapped() {
        let config = sample_config();
        let custom = CashFlowCategory::Custom("unknown_category".to_string());
        let result = config.resolve("TERM_20", None, &custom);
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_cash_account() {
        let config = sample_config();
        assert_eq!(
            config.resolve_cash_account("TERM_20", None),
            Some("A11010".to_string())
        );
    }

    #[test]
    fn test_resolve_all() {
        let config = sample_config();
        let categories = vec![
            CashFlowCategory::PremiumReceived,
            CashFlowCategory::DeathClaim,
            CashFlowCategory::SurrenderBenefit,
        ];

        let resolved = config.resolve_all("TERM_20", None, &categories);
        assert!(resolved.is_complete());
        assert!(resolved.unmapped.is_empty());
        assert_eq!(resolved.mappings.len(), 3);
    }

    #[test]
    fn test_resolve_all_with_unmapped() {
        let config = sample_config();
        let categories = vec![
            CashFlowCategory::PremiumReceived,
            CashFlowCategory::Custom("unknown".to_string()),
        ];

        let resolved = config.resolve_all("TERM_20", None, &categories);
        assert!(!resolved.is_complete());
        assert_eq!(resolved.unmapped.len(), 1);
    }

    #[test]
    fn test_validate_product() {
        let config = sample_config();
        let categories = vec![
            CashFlowCategory::PremiumReceived,
            CashFlowCategory::DeathClaim,
            CashFlowCategory::Custom("coi_charge".to_string()),
            CashFlowCategory::Custom("expense_charge".to_string()),
        ];

        let unmapped = config.validate_product("UL_BASIC", None, &categories);
        assert!(unmapped.is_empty());
    }

    #[test]
    /// Three-level resolution: [defaults] -> [products.*] -> [blocks.*].
    ///
    /// `[defaults]` is still populated here on purpose. The resolution
    /// machinery is unchanged and must keep working; it is
    /// `ProductLibrary::from_config` that rejects a non-empty `[defaults]`,
    /// one layer up. Keeping the two concerns separate is deliberate.
    #[allow(clippy::doc_overindented_list_items)]
    fn test_parse_toml() {
        let toml = r#"
[defaults]
cash = "A11010"
PremiumReceived = "R41010"
DeathClaim = "X52010"

[products.UL_BASIC.accounts]
coi_charge = "R41020"

[blocks.GAAP]
PremiumReceived = "G41010"
"#;
        let config = ProductMappingConfig::parse(toml).unwrap();
        assert_eq!(
            config.resolve("UL_BASIC", None, &CashFlowCategory::PremiumReceived),
            Some("R41010".to_string())
        );
        assert_eq!(
            config.resolve(
                "UL_BASIC",
                None,
                &CashFlowCategory::Custom("coi_charge".to_string())
            ),
            Some("R41020".to_string())
        );
        assert_eq!(
            config.resolve("TERM_20", Some("GAAP"), &CashFlowCategory::PremiumReceived),
            Some("G41010".to_string())
        );
    }
}

#[cfg(test)]
mod item_mapping_tests {
    use super::*;
    use crate::product::ProjectionItem;

    fn with_items(items: &str) -> ProductMappingConfig {
        ProductMappingConfig::parse(items).expect("parses")
    }

    /// Every item, once, is the passing shape.
    fn all_items_toml() -> String {
        let mut s = String::new();
        for item in ProjectionItem::ALL {
            s.push_str(&format!(
                "[[items]]\nname = \"{}\"\naccount = \"unassigned\"\n\n",
                item.field_name()
            ));
        }
        s
    }

    #[test]
    fn a_total_mapping_validates() {
        assert!(with_items(&all_items_toml()).validate_items().is_ok());
    }

    /// The inversion this spec exists for: absence is an error naming the item,
    /// where the generator's rule is to skip it without a word.
    #[test]
    fn a_missing_item_is_an_error_naming_it() {
        let toml = all_items_toml().replace(
            "[[items]]\nname = \"coi_charge\"\naccount = \"unassigned\"\n\n",
            "",
        );
        let problems = with_items(&toml).validate_items().unwrap_err();
        assert!(
            problems.iter().any(|p| p.contains("coi_charge")),
            "the error must name the missing item; got {problems:?}"
        );
    }

    /// And `unassigned` is not absence — it is a decision, and it passes.
    #[test]
    fn unassigned_is_a_decision_not_a_gap() {
        assert!(with_items(&all_items_toml()).validate_items().is_ok());
        assert!(
            all_items_toml().contains(UNASSIGNED),
            "the fixture is entirely unassigned, and that is a valid mapping"
        );
    }

    #[test]
    fn an_unknown_item_name_is_an_error_naming_it() {
        let toml = all_items_toml() + "[[items]]\nname = \"not_a_thing\"\naccount = \"X5010\"\n";
        let problems = with_items(&toml).validate_items().unwrap_err();
        assert!(problems.iter().any(|p| p.contains("not_a_thing")));
    }

    #[test]
    fn a_duplicate_item_is_an_error() {
        let toml =
            all_items_toml() + "[[items]]\nname = \"first_year_premium\"\naccount = \"R4010\"\n";
        let problems = with_items(&toml).validate_items().unwrap_err();
        assert!(problems.iter().any(|p| p.contains("more than once")));
    }

    #[test]
    fn an_unknown_counterpart_is_an_error() {
        let toml = all_items_toml().replace(
            "[[items]]\nname = \"first_year_premium\"\naccount = \"unassigned\"\n",
            "[[items]]\nname = \"first_year_premium\"\naccount = \"unassigned\"\ncounterpart = \"vibes\"\n",
        );
        let problems = with_items(&toml).validate_items().unwrap_err();
        assert!(problems.iter().any(|p| p.contains("vibes")));
    }

    /// All problems at once, so one run tells the author everything to fix.
    #[test]
    fn problems_are_collected_not_short_circuited() {
        let toml = "[[items]]\nname = \"not_a_thing\"\naccount = \"X5010\"\n";
        let problems = with_items(toml).validate_items().unwrap_err();
        assert!(
            problems.len() > 10,
            "one unknown name plus nineteen missing items; got {}",
            problems.len()
        );
    }

    #[test]
    fn sub_account_usage_counts_the_vocabulary() {
        let toml = all_items_toml().replace(
            "[[items]]\nname = \"coi_charge\"\naccount = \"unassigned\"\n",
            "[[items]]\nname = \"coi_charge\"\naccount = \"unassigned\"\nsub_account = \"coi\"\n",
        );
        let usage = with_items(&toml).sub_account_usage();
        assert_eq!(usage, vec![("coi".to_string(), 1)]);
    }

    /// The shipped file is total, and its accounts are the ones posting today.
    #[test]
    fn the_shipped_config_is_total() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../config/product_mappings.toml");
        let config = ProductMappingConfig::load_from_file(&path).expect("shipped config loads");

        if let Err(problems) = config.validate_items() {
            panic!(
                "shipped config/product_mappings.toml is not total:\n  {}",
                problems.join("\n  ")
            );
        }

        // NFR-001: exactly the policy items that post today carry a real
        // account. Anything else gaining one is a ledger change, and must be a
        // deliberate commit rather than a drive-by edit.
        //
        // `premium` became `first_year_premium` + `renewal_premium` on
        // 2026-09-14 — a partition, not an addition. Both post to R4010, which
        // is where premium posted as one item, so the ledger is unchanged and
        // the list is one entry longer. Giving either half its own account is
        // the next data change, and this assertion is what will catch it.
        //
        // The six whole-life loan items took accounts on 2026-11-06
        // (spec/policy-loans T-301, actuary): every product that does not
        // offer loans emits them as zero, so the eight existing gate cases do
        // not move; only the loan sections post them.
        let posting: Vec<&str> = config
            .items
            .iter()
            .filter(|i| i.account != UNASSIGNED)
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(
            posting,
            vec![
                "first_year_premium",
                "renewal_premium",
                "death_claims",
                "surrender_benefits",
                "maturity_benefit",
                // 2026-12-15: expensed as incurred on 00518500 (UL overrides to
                // 30518500, sub_account = "acquisition") per user-approved #637 ACC
                // strict suspense-gate decision (recorded in training-data/rips-decisions.jsonl).
                "acquisition_expense",
                // 2026-09-14: the first item moved OFF unassigned. It is a real
                // ledger movement — 31,338.60 leaves suspense — not a rename,
                // which is why this assertion exists to make it deliberate.
                "maintenance_expense",
                "loan_advanced",
                "loan_repaid",
                "loan_released_at_death",
                "loan_released_at_surrender",
                "loan_released_at_maturity",
                "loan_loss",
            ],
            "an item moved off `unassigned` — that changes the ledger; see NFR-001"
        );
    }

    #[test]
    fn product_templates_extends_merges_and_detects_errors() {
        let toml = r#"
[product_templates.BASE]
kind = "variable_annuity"

[product_templates.BASE.params]
me_rate = 0.02
rebalancing = "never"

[product_templates.BASE.accounts]
cash = "00110100"
maturity_benefit = "40516532"

[[product_templates.BASE.valuation_bases]]
name = "best_estimate"
assumption_set = "va_base"

[products.CHILD]
extends = "BASE"
inforce_types = ["C1"]

[products.CHILD.params]
me_rate = 0.015

[products.CHILD.accounts]
death_claims = "40516020"
"#;
        let cfg = ProductMappingConfig::parse(toml).expect("template parses");
        let child = cfg.products.get("CHILD").expect("CHILD present");
        assert_eq!(child.kind, "variable_annuity");
        assert_eq!(child.inforce_types, vec!["C1"]);
        assert_eq!(
            child.params.get("me_rate").and_then(|v| v.as_float()),
            Some(0.015)
        );
        assert_eq!(
            child.params.get("rebalancing").and_then(|v| v.as_str()),
            Some("never")
        );
        assert_eq!(
            child.accounts.get("cash").map(String::as_str),
            Some("00110100")
        );
        assert_eq!(
            child.accounts.get("maturity_benefit").map(String::as_str),
            Some("40516532")
        );
        assert_eq!(
            child.accounts.get("death_claims").map(String::as_str),
            Some("40516020")
        );
        assert_eq!(child.valuation_bases.len(), 1);
        assert!(!cfg.products.contains_key("BASE"));

        // Unknown template refused.
        let bad_missing = r#"
[products.ORPHAN]
extends = "DOES_NOT_EXIST"
"#;
        assert!(ProductMappingConfig::parse(bad_missing).is_err());

        // Cyclic template chain refused.
        let bad_cycle = r#"
[product_templates.A]
extends = "B"
[product_templates.B]
extends = "A"
"#;
        assert!(ProductMappingConfig::parse(bad_cycle).is_err());

        let parsed_rules = ProductMappingConfig::parse(
            r#"
[product_templates.TERM_BASE]
kind = "term_life"
params = { term_years = 20 }
[[product_templates.TERM_BASE.valuation_rules]]
rule_id = "stat_2025"
basis = "statutory"
edition = "2025"
assumption_set = "term_stat_2025"
applicability = { issue_date_to = "2026-12-31", business_scope = "prospective_issues" }
[products.TERM_CHILD]
extends = "TERM_BASE"
inforce_types = ["T20"]
"#,
        )
        .expect("template valuation_rules parse");
        assert_eq!(
            parsed_rules.products["TERM_CHILD"].valuation_rules[0].rule_id,
            "stat_2025"
        );

        assert!(
            ProductMappingConfig::parse(
                r#"
[products.TERM_BAD]
kind = "term_life"
[[products.TERM_BAD.valuation_rules]]
rule_id = "missing_issue_window"
basis = "statutory"
edition = "2027"
assumption_set = "term_stat_2027"
applicability = { business_scope = "prospective_issues" }
"#,
            )
            .is_err()
        );
    }
}
