//! Affinity grouping — group contracts by (product_id, issue_age, gender, risk_class)
//! to minimize redundant product builds and enable block-level processing.

use std::collections::{BTreeMap, HashMap, HashSet};

use actuarial_math::annuity::DeferredAnnuityTemplate;
use actuarial_math::common::{RateTableRegistry, ValuationRuleDecl};
use actuarial_math::fixed::FixedProductTemplate;
use actuarial_math::policy_month::fund::Fund;
use actuarial_math::policy_month::iswl_template::IswlTemplate;
use actuarial_math::policy_month::loan::{Loan, LoanTerms};
use actuarial_math::policy_month::par_wl::ParWlState;
use actuarial_math::policy_month::par_wl_template::ParWlTemplate;
use flexible_engine::DeathBenefitOption;
use flexible_engine::product_config::{PolicyInputs, ProductConfigFile, ValuationBasisConfig};
use insurance_core::alm::{
    BlockProduct, ContractState, DeferredAnnuityBlockProduct, FixedBlockProduct, IswlBlockProduct,
    ParWlBlockProduct, PolicyLoan,
};

use crate::product_catalog::{ProductCatalog, ProductDeclaration};

use super::contracts::Contract;

// ── Types ────────────────────────────────────────────────────────

/// `Ord` is derived, and it is load-bearing rather than incidental: affinity
/// groups are collected into a `BTreeMap` so their order is a property of the
/// KEY and not of a hash seed. Field order gives the sort — product, then age,
/// then gender, then risk class.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct AffinityKey {
    pub product_id: String,
    pub issue_age: u32,
    pub gender: String,
    pub risk_class: String,
    /// The UL death-benefit option when it differs from the product's
    /// `default_db_option`; `None` means the default. The option is a contract
    /// form, like gender and class, so policies that differ in it need
    /// different group products. Keying only on a non-default option keeps a
    /// blank field and an explicit default in one group, and keeps
    /// `product_key` unchanged for them.
    pub db_option: Option<DeathBenefitOption>,
    /// Optional versioned valuation cohort slug (`spec/valuation-versioning`,
    /// `#628` Track 3A, `#639` `VAL-01`). Populated **only** when contracts of
    /// `product_id` in the active run resolve to `>= 2` distinct per-basis rule
    /// tuples; `None` on all single-cohort / unversioned runs so `product_key()`
    /// and group count stay byte-identical.
    pub valuation_cohort: Option<String>,
}

impl AffinityKey {
    pub fn product_key(&self) -> String {
        let base = format!(
            "{}_{}_{}_age{}",
            self.product_id, self.gender, self.risk_class, self.issue_age
        );
        let with_db = match self.db_option {
            Some(db) => format!("{base}_{db:?}"),
            None => base,
        };
        match &self.valuation_cohort {
            Some(cohort) => format!("{with_db}_vc_{cohort}"),
            None => with_db,
        }
    }

    /// Key into per-cohort valuation configurations (`effective_ul_configs`,
    /// `per_product`, `cohort_non_ul_bases`): `"{product_id}@{cohort}"` when
    /// split across `>= 2` cohorts, or `product_id` verbatim otherwise.
    pub fn valuation_config_key(&self) -> String {
        match &self.valuation_cohort {
            Some(cohort) => format!("{}@{cohort}", self.product_id),
            None => self.product_id.clone(),
        }
    }

    /// Which BLOCK this group belongs to — the asset-liability boundary.
    ///
    /// `product_key` is doing two jobs today, and they are about to come apart.
    /// As a PRODUCT key it selects one built `UniversalLifeProduct` for one
    /// demographic cell, and it has to keep the age/gender/risk dimensions to
    /// do that. As a BLOCK key it names an asset portfolio, a credited-rate
    /// strategy and an asset model — and those dimensions have no business
    /// being there. `affinity.rs`'s own header says the grouping exists "to
    /// minimize redundant product builds": it is a computational device that
    /// got promoted into an economic boundary (issue #101).
    ///
    /// The block a product belongs to when configuration names none: its own.
    ///
    /// The demographic dimensions are gone — in `data/inforce/policies.csv`
    /// that took 122 blocks down to 5, and with them 122 private asset
    /// portfolios down to 5 shared ones. Nothing is lost on the liability side:
    /// `step_one_policy` resolves the product per policy from
    /// `entry.product_key`, which keeps every dimension it ever had.
    ///
    /// `BlockComposition` overrides this when a run declares blocks, which is
    /// why callers read `AffinityGroup::block_id` rather than calling here.
    pub fn default_block_id(&self) -> String {
        self.product_id.clone()
    }

    /// Key for per-class valuation-mortality maps: (gender, risk_class).
    pub fn mortality_key(&self) -> MortalityKey {
        (self.gender.clone(), self.risk_class.clone())
    }
}

/// (gender, risk_class) — the characteristics that select a valuation
/// mortality variant when the table is categorical.
pub(crate) type MortalityKey = (String, String);

pub(crate) struct AffinityGroup {
    pub key: AffinityKey,
    /// The block this group's policies belong to.
    ///
    /// Resolved ONCE, here, rather than recomputed at each of the seventeen
    /// places that need it. A block id that is a function call in seventeen
    /// places is a block id that can disagree with itself the moment the
    /// function grows an argument — which is exactly what declared blocks do
    /// to it.
    pub block_id: String,
    pub product: BlockProduct,
    /// (contract index, face_amount, policy_id, annual_premium, premium_mode, issue_date)
    pub contracts: Vec<ContractRef>,
}

/// Reference to a contract within an affinity group.
pub(crate) struct ContractRef {
    pub policy_id: u64,
    pub face_amount: f64,
    pub annual_premium: f64,
    /// Per-policy payment mode; `None` falls back to the group product's
    /// `premium_mode` (the TOML `default_premium_mode`).
    pub premium_mode: Option<u32>,
    pub issue_date: String,
    pub loan_balance: f64,
    /// UL's accrued loan interest at the extract (`spec/ul-loans` REQ-202);
    /// whole life's is inside `loan`.
    pub loan_accrued_interest: f64,
    /// Minimum Monthly Premium for the basic no-lapse guarantee; `None`
    /// falls back to the product's rate table.
    pub minimum_monthly_premium: Option<f64>,
    /// ISWL's fund at the valuation date and its premium-offset election
    /// (`spec/iswl` REQ-304). Zero and `false` for every other product.
    pub fund_value: f64,
    pub premium_offset: bool,
    /// Par WL's per-policy data (`spec/par-wl` D-13); `None` otherwise.
    pub par_wl: Option<crate::contracts::ParWlInforce>,
    /// The opening whole-life loan and its terms (`spec/policy-loans`
    /// REQ-503), resolved by [`opening_loan`]: `None` when the product offers
    /// no loans. UL's loan is `loan_balance`, read by the UL setup.
    pub loan: Option<PolicyLoan>,
    /// A fixed annuity's in-force columns (`spec/fixed-annuity` D-7); `None`
    /// otherwise.
    pub fixed_annuity: Option<crate::contracts::FixedAnnuityInforce>,
    /// A variable annuity's in-force guarantee bases from `inforce_va` (DB
    /// source); `None` for CSV or non-VA rows.
    pub va_inforce: Option<crate::contracts::VaInforceDetail>,
    /// Optional RILA mid-term in-force detail (audit items C5/C7).
    pub rila_inforce: Option<crate::contracts::RilaInforceDetail>,
    /// Optional initial `inforce` fraction read from CSV when present (`#451`).
    pub inforce: Option<f64>,
}

/// Order two affinity groups: largest first, then by key.
///
/// A free function so the property can be tested without building a
/// `UniversalLifeProduct`. The only thing that matters about it is that it is a
/// TOTAL order — see `build_affinity_groups` for what a partial one cost.
fn group_order(a: (usize, &AffinityKey), b: (usize, &AffinityKey)) -> std::cmp::Ordering {
    b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1))
}

/// Which block each product belongs to.
///
/// Built once from the run's `[[blocks]]`, and the only place that answers the
/// question. A product no block claims gets a block of its own — which is what
/// every product has had since phase 1b, so an empty composition means today's
/// behaviour exactly.
#[derive(Debug)]
pub(crate) struct BlockComposition {
    by_product: HashMap<String, String>,
}

impl BlockComposition {
    /// Validate a declared composition against the products the run will
    /// actually build.
    ///
    /// Two things are refused, both loudly:
    ///
    /// - A PRODUCT IN TWO BLOCKS. Its policies would be split across two asset
    ///   portfolios with no rule for which, and the answer would depend on map
    ///   ordering — the defect class that cost 3,020 of 3,050 block-months
    ///   once already.
    /// - A BLOCK NAMING A PRODUCT THE RUN DOES NOT HAVE. Almost always a typo,
    ///   and the failure mode without this check is silence: the block simply
    ///   holds fewer products than its author believes, and the assets it was
    ///   meant to pool never pool.
    ///
    /// A block id colliding with an undeclared product's name is refused for
    /// the same reason as the first: two different things would answer to one
    /// block id.
    pub fn resolve(
        declared: &[rips::engine::BlockComposition],
        known_products: &HashSet<String>,
    ) -> anyhow::Result<Self> {
        let mut by_product: HashMap<String, String> = HashMap::new();
        let mut claimed_by: HashMap<&str, &str> = HashMap::new();

        for block in declared {
            if block.products.is_empty() {
                return Err(anyhow::anyhow!(
                    "block '{}' names no products; remove it or name at least one",
                    block.id
                ));
            }
            for product in &block.products {
                if !known_products.contains(product) {
                    let mut known: Vec<&str> = known_products.iter().map(String::as_str).collect();
                    known.sort_unstable();
                    return Err(anyhow::anyhow!(
                        "block '{}' names product '{product}', which this run does not build. \
                         Products in this run: {}",
                        block.id,
                        known.join(", ")
                    ));
                }
                if let Some(other) = claimed_by.get(product.as_str()) {
                    return Err(anyhow::anyhow!(
                        "product '{product}' is claimed by both block '{other}' and block '{}'; \
                         a product belongs to exactly one block",
                        block.id
                    ));
                }
                claimed_by.insert(product.as_str(), block.id.as_str());
                by_product.insert(product.clone(), block.id.clone());
            }
        }

        // A declared block id must not also be an undeclared product's own
        // block id, or two different things answer to one name.
        for product in known_products {
            if by_product.contains_key(product) {
                continue;
            }
            if let Some(owner) = declared.iter().find(|b| &b.id == product) {
                return Err(anyhow::anyhow!(
                    "block '{}' has the same name as product '{product}', which it does not \
                     contain; that product's own block would answer to the same id",
                    owner.id
                ));
            }
        }

        Ok(Self { by_product })
    }

    /// The block holding `product_id` — declared, or the product's own.
    pub fn block_for(&self, key: &AffinityKey) -> String {
        self.by_product
            .get(&key.product_id)
            .cloned()
            .unwrap_or_else(|| key.default_block_id())
    }
}

/// The run's declared blocks, from the JSON run config or from a TOML file.
///
/// Both surfaces exist because a block composition is two different things
/// depending on who is asking. A one-off analysis states it inline; a standing
/// model keeps it in a file under version control and every run points at the
/// same one.
///
/// Setting BOTH is an error rather than a precedence rule. A silently-ignored
/// block definition is only noticed once the numbers are in a report, and
/// "which one wins" is a question nobody should have to remember the answer to.
/// Loaded block composition plus optional raw `blocks_file` bytes (`#849`).
pub(crate) type LoadedBlockComposition = (
    Vec<rips::engine::BlockComposition>,
    Option<(std::path::PathBuf, Vec<u8>)>,
);

/// Load block composition and return the exact `(resolved_path, raw_bytes)`
/// read when `blocks_file` is configured so replay capture pins those exact
/// bytes without a second open (`#849`).
pub(crate) fn load_block_composition_with_bytes(
    run_config: &rips::engine::RunConfig,
    data_dir: &std::path::Path,
) -> anyhow::Result<LoadedBlockComposition> {
    match (&run_config.blocks.is_empty(), &run_config.blocks_file) {
        (false, Some(path)) => Err(anyhow::anyhow!(
            "both `blocks` and `blocks_file` ({path}) are set; use one. Inline for a \
             composition belonging to this run, the file for one shared across runs"
        )),
        (true, None) => Ok((Vec::new(), None)),
        (false, None) => Ok((run_config.blocks.clone(), None)),
        (true, Some(path)) => {
            let resolved = crate::util::resolve_relative(data_dir, path);
            let raw_bytes = std::fs::read(&resolved)
                .map_err(|e| anyhow::anyhow!("reading blocks_file {}: {e}", resolved.display()))?;
            let text = std::str::from_utf8(&raw_bytes).map_err(|e| {
                anyhow::anyhow!("blocks_file {} is not valid UTF-8: {e}", resolved.display())
            })?;
            let parsed: rips::engine::BlockCompositionFile = toml::from_str(text)
                .map_err(|e| anyhow::anyhow!("parsing blocks_file {}: {e}", resolved.display()))?;
            Ok((parsed.blocks, Some((resolved, raw_bytes))))
        }
    }
}

/// What a `[products.<CODE>]` section of a fixed kind declares: the product
/// mechanics, and the bases it resolves against — `best_estimate` for the
/// outer loop, `statutory` for its reserve (spec fixed-products-in-blocks
/// DEC-6). The same two things a UL product's TOML declares, from the file
/// that is already the declaration of what a fixed product is.
#[derive(Debug, Clone)]
pub(crate) struct FixedProductDecl {
    pub template: FixedProductTemplate,
    pub valuation_bases: Vec<ValuationBasisConfig>,
    pub valuation_rules: Vec<ValuationRuleDecl>,
}

/// What a `[products.<CODE>]` section of kind `iswl` declares (`spec/iswl`
/// D-7): the template and the bases it resolves against — `best_estimate`
/// for the outer loop, `statutory` for its CRVM reserve.
#[derive(Debug, Clone)]
pub(crate) struct IswlProductDecl {
    pub template: IswlTemplate,
    pub valuation_bases: Vec<ValuationBasisConfig>,
    pub valuation_rules: Vec<ValuationRuleDecl>,
}

/// What a `[products.<CODE>]` section of kind `par_wl` declares
/// (`spec/par-wl` D-13): the template and its bases — `statutory`,
/// `dividend`, `guaranteed`, `valuation`, and optionally `best_estimate` for
/// the outer loop.
#[derive(Debug, Clone)]
pub(crate) struct ParWlProductDecl {
    pub template: ParWlTemplate,
    pub valuation_bases: Vec<ValuationBasisConfig>,
    pub valuation_rules: Vec<ValuationRuleDecl>,
}

/// What a `[products.<CODE>]` section of kind `variable_annuity` or
/// `fixed_annuity` declares (`spec/variable-annuity` D-4, `spec/fixed-annuity`
/// D-7): the template and the bases it resolves against — `best_estimate` for
/// the outer loop; no reserve basis in either spec.
#[derive(Debug, Clone)]
pub(crate) struct DeferredAnnuityDecl {
    pub template: DeferredAnnuityTemplate,
    pub valuation_bases: Vec<ValuationBasisConfig>,
    pub valuation_rules: Vec<ValuationRuleDecl>,
}

/// A policy's opening whole-life loan (`spec/policy-loans` REQ-502, REQ-503,
/// REQ-105), or `None` when its product offers none.
///
/// - The terms are the product's, or the row's wholesale: the rate, and for
///   ISWL the loaned fund spread. A row stating some and not all is refused.
/// - The opening balance is all principal (Q-1), with the accrued interest
///   beside it; new business opens with a zero loan.
/// - A loan, or loan terms, on a whole-life product that offers no loans is
///   refused, naming the policy. So are the loan terms on any other product.
///   UL's loan (`loan_balance`, `loan_accrued_interest`) is checked by
///   [`check_ul_loan`] and opened by [`ul_opening_loan`].
pub(crate) fn opening_loan(
    c: &Contract,
    decl: Option<&ProductDeclaration>,
) -> anyhow::Result<Option<PolicyLoan>> {
    let id = c.policy_id;
    let product = &c.product_id;
    // The product's terms, and for ISWL the guarantee the spread floors at.
    let (offered, guarantee, whole_life_family) = match decl {
        Some(ProductDeclaration::Iswl(d)) => {
            (d.template.loan, Some(d.template.guaranteed_rate), true)
        }
        Some(ProductDeclaration::ParWl(d)) => (d.template.loan, None, true),
        Some(ProductDeclaration::Fixed(d)) => match &d.template {
            FixedProductTemplate::WholeLife { loan, .. } => (*loan, None, true),
            FixedProductTemplate::Term { .. } => (None, None, true),
        },
        Some(ProductDeclaration::UniversalLife(_) | ProductDeclaration::DeferredAnnuity(_))
        | None => (None, None, false),
    };
    let states_terms = c.loan_rate.is_some() || c.loaned_fund_spread.is_some();
    let Some(offered) = offered else {
        if whole_life_family
            && (c.loan_balance != 0.0 || c.loan_accrued_interest != 0.0 || states_terms)
        {
            return Err(anyhow::anyhow!(
                "policy {id}: carries a loan or loan terms but product '{product}' offers no \
                 loans (it declares no loan_rate)"
            ));
        }
        if !whole_life_family && states_terms {
            return Err(anyhow::anyhow!(
                "policy {id}: loan_rate / loaned_fund_spread are set but product '{product}' \
                 is not a whole-life product that offers loans"
            ));
        }
        return Ok(None);
    };
    let bad = |e: actuarial_math::error::ActuarialError| anyhow::anyhow!("policy {id}: {e}");
    let terms = match (guarantee, c.loan_rate, c.loaned_fund_spread) {
        (_, None, None) => offered,
        (None, Some(rate), None) => LoanTerms::new(rate).map_err(bad)?,
        (Some(g), Some(rate), Some(spread)) => LoanTerms::new(rate)
            .and_then(|t| t.with_loaned_fund_spread(spread, g))
            .map_err(bad)?,
        _ => {
            return Err(anyhow::anyhow!(
                "policy {id}: states some of its loan terms and not all; product \
                 '{product}' takes {} or none",
                if guarantee.is_some() {
                    "loan_rate and loaned_fund_spread"
                } else {
                    "loan_rate alone"
                }
            ));
        }
    };
    if c.loan_balance < 0.0 || c.loan_accrued_interest < 0.0 {
        return Err(anyhow::anyhow!(
            "policy {id}: loan_balance and loan_accrued_interest must not be negative"
        ));
    }
    Ok(Some(PolicyLoan {
        terms,
        loan: Loan {
            principal: c.loan_balance,
            capitalised: 0.0,
            accrued: c.loan_accrued_interest,
        },
    }))
}

/// A UL row's loan columns (`spec/ul-loans` REQ-202, REQ-204), checked at the
/// load. A UL loan is `loan_balance` (the capitalised balance) and
/// `loan_accrued_interest`; its terms are the product's `[policy_loan]`, so a
/// loan on a product without one is refused, as are negative values. A product
/// that is neither UL nor whole life carries no accrued loan interest.
pub(crate) fn check_ul_loan(
    c: &Contract,
    ul: Option<&ProductConfigFile>,
    whole_life_family: bool,
) -> anyhow::Result<()> {
    if whole_life_family {
        return Ok(());
    }
    let (id, product) = (c.policy_id, &c.product_id);
    let carries = c.loan_balance != 0.0 || c.loan_accrued_interest != 0.0;
    match ul {
        Some(cfg) => {
            if c.loan_balance < 0.0 || c.loan_accrued_interest < 0.0 {
                return Err(anyhow::anyhow!(
                    "policy {id}: loan_balance and loan_accrued_interest must not be negative"
                ));
            }
            if carries && cfg.policy_loan.is_none() {
                return Err(anyhow::anyhow!(
                    "policy {id}: carries a UL loan but product '{product}' has no \
                     [policy_loan] section"
                ));
            }
            Ok(())
        }
        None if c.loan_accrued_interest != 0.0 => Err(anyhow::anyhow!(
            "policy {id}: loan_accrued_interest is set but product '{product}' is not a \
             whole-life product that offers loans, nor a UL product"
        )),
        None => Ok(()),
    }
}

/// A UL policy's opening loan (`spec/ul-loans` D-8): every policy of a product
/// with `[policy_loan]` holds one from its first month, so new business can
/// borrow (defect 4, REQ-201). The extract's balance and accrued interest open
/// it (REQ-202), and the loaned AV is the loan capped at the account value
/// (REQ-203). `None` for a product without loans, as before.
pub(crate) fn ul_opening_loan(
    cref: &ContractRef,
    ul: &flexible_engine::UniversalLifeProduct,
    account_value: f64,
) -> Option<flexible_engine::LoanState> {
    ul.loan_spec.as_ref()?;
    let owed = cref.loan_balance + cref.loan_accrued_interest;
    Some(flexible_engine::LoanState {
        loan_balance: cref.loan_balance,
        accrued_interest: cref.loan_accrued_interest,
        loaned_av: owed.min(account_value.max(0.0)),
        overloan: false,
    })
}

/// A policy's opening `ContractState`: ISWL's fund and election from the
/// inforce row (`spec/iswl` REQ-304; new business opens at zero), par WL's
/// layers, and the whole-life loan where the product offers one
/// (`spec/policy-loans` D-7). Exhaustive over every [`BlockProduct`] variant
/// (`spec/alm-extension-boundaries` REQ-103).
pub(crate) fn opening_contract(product: &BlockProduct, cref: &ContractRef) -> ContractState {
    match product {
        BlockProduct::Iswl(_) => ContractState::Iswl {
            fund: Fund {
                value: cref.fund_value,
            },
            charge_excess_total: 0.0,
            offset_elected: cref.premium_offset,
            loan: cref.loan,
        },
        // Par WL's layers and its declared dividend from the inforce row
        // (`spec/par-wl` REQ-504, D-6). `build_affinity_groups` has already
        // refused a par WL row with no election.
        BlockProduct::ParWl(_) => {
            let p = cref.par_wl.unwrap_or_default();
            let mut state = ParWlState {
                pua_face: p.pua_face,
                oyt_amount: p.oyt_amount,
                year: p.declared,
                ..ParWlState::default()
            };
            state.accumulate.value = p.div_accumulation;
            state.premium_reduction.value = p.div_pr_deposit;
            ContractState::ParWl {
                state,
                election: p.election,
                loan: cref.loan,
            }
        }
        BlockProduct::Fixed(_) => match cref.loan {
            Some(loan) => ContractState::WholeLife { loan },
            None => ContractState::None,
        },
        BlockProduct::UniversalLife(_) | BlockProduct::DeferredAnnuity(_) => ContractState::None,
    }
}

// ── Builder ──────────────────────────────────────────────────────

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
pub(crate) fn build_affinity_groups(
    contracts: &[Contract],
    product_configs: &HashMap<String, ProductConfigFile>,
    fixed_products: &HashMap<String, FixedProductDecl>,
    annuity_products: &HashMap<String, DeferredAnnuityDecl>,
    iswl_products: &HashMap<String, IswlProductDecl>,
    par_wl_products: &HashMap<String, ParWlProductDecl>,
    registry: &RateTableRegistry,
    composition: &BlockComposition,
) -> anyhow::Result<Vec<AffinityGroup>> {
    let catalog = ProductCatalog::try_from_maps(
        product_configs,
        fixed_products,
        annuity_products,
        iswl_products,
        par_wl_products,
    )?;
    build_affinity_groups_with_cohorts(contracts, &catalog, registry, composition, None)
}

impl ProductCatalog {
    pub(crate) fn validate_contract_columns(
        &self,
        c: &Contract,
    ) -> anyhow::Result<(Option<DeathBenefitOption>, Option<PolicyLoan>)> {
        use ProductDeclaration as D;
        let (id, pid) = (c.policy_id, c.product_id.as_str());
        let decl = self.declarations.get(pid);
        let ul_cfg = decl.and_then(D::as_ul);
        let db_option = match (c.db_option, ul_cfg) {
            (None, _) => None,
            (Some(db), Some(cfg)) => (db != cfg.constraints.default_db_option).then_some(db),
            (Some(_), None) => {
                anyhow::bail!(
                    "policy {id}: db_option is set but product '{pid}' is not a UL product"
                )
            }
        };
        if !matches!(decl, Some(D::Iswl(_))) && (c.fund_value != 0.0 || c.premium_offset) {
            anyhow::bail!(
                "policy {id}: fund_value / premium_offset are set but product '{pid}' is not an ISWL product"
            );
        }
        match (matches!(decl, Some(D::ParWl(_))), &c.par_wl) {
            (false, Some(_)) => {
                anyhow::bail!(
                    "policy {id}: par WL columns are set but product '{pid}' is not a par WL product"
                )
            }
            (true, None) => anyhow::bail!(
                "policy {id}: par WL product '{pid}' states no dividend election \
                 (div_cash, div_premium_reduction, div_accumulate, div_pua, div_oyt)"
            ),
            (true, Some(p)) => p
                .election
                .check()
                .map_err(|e| anyhow::anyhow!("policy {id}: {e}"))?,
            (false, None) => {}
        }
        let is_fa = matches!(decl, Some(D::DeferredAnnuity(d)) if d.template.as_fixed().is_some());
        if c.fixed_annuity.is_some() && !is_fa {
            anyhow::bail!(
                "policy {id}: fixed-annuity columns are set but product '{pid}' is not a fixed annuity"
            );
        }
        let wl = matches!(decl, Some(D::Fixed(_) | D::Iswl(_) | D::ParWl(_)));
        let loan = opening_loan(c, decl)?;
        check_ul_loan(c, ul_cfg, wl)?;
        Ok((db_option, loan))
    }
}

pub(crate) fn build_affinity_groups_with_cohorts(
    contracts: &[Contract],
    catalog: &ProductCatalog,
    registry: &RateTableRegistry,
    composition: &BlockComposition,
    policy_cohorts: Option<&HashMap<u64, String>>,
) -> anyhow::Result<Vec<AffinityGroup>> {
    // A BTreeMap, NOT a HashMap. Rust seeds `RandomState` per process, so
    // iteration order here differed between two runs of the same config.
    //
    // The total-order sort at the end of this function is what makes the
    // RETURNED order deterministic. This map matters for everything that
    // happens in between: products are built, and skipped-product warnings are
    // emitted, while iterating it. Those should not depend on a hash seed
    // either, and an ordered map is cheaper than remembering not to care.
    // Borrowed tuple key has the exact same lexicographic Ord as AffinityKey
    // (product_id, issue_age, gender, risk_class, db_option, valuation_cohort),
    // avoiding String clones per contract while preserving deterministic BTreeMap order.
    type BorrowedAffinityKey<'a> = (
        &'a str,
        u32,
        &'a str,
        &'a str,
        Option<DeathBenefitOption>,
        Option<&'a str>,
    );
    let mut groups_borrowed: BTreeMap<BorrowedAffinityKey<'_>, Vec<ContractRef>> = BTreeMap::new();

    for c in contracts {
        let (db_option, loan) = catalog.validate_contract_columns(c)?;
        let cohort = policy_cohorts
            .and_then(|m| m.get(&c.policy_id))
            .map(String::as_str);
        let key: BorrowedAffinityKey<'_> = (
            c.product_id.as_str(),
            c.issue_age,
            c.gender.as_str(),
            c.risk_class.as_str(),
            db_option,
            cohort,
        );
        groups_borrowed.entry(key).or_default().push(ContractRef {
            policy_id: c.policy_id,
            face_amount: c.face_amount,
            annual_premium: c.annual_premium,
            premium_mode: c.premium_mode,
            issue_date: c.issue_date.clone(),
            loan_balance: c.loan_balance,
            loan_accrued_interest: c.loan_accrued_interest,
            minimum_monthly_premium: c.minimum_monthly_premium,
            fund_value: c.fund_value,
            premium_offset: c.premium_offset,
            par_wl: c.par_wl,
            loan,
            fixed_annuity: c.fixed_annuity.clone(),
            va_inforce: c.va_inforce,
            rila_inforce: c.rila_inforce,
            inforce: c.inforce,
        });
    }

    // Filter to groups whose product config is loaded; skip others with a warning
    let groups_with_config: Vec<_> = groups_borrowed
        .into_iter()
        .filter_map(
            |(
                (product_id, issue_age, gender, risk_class, db_option, valuation_cohort),
                members,
            )| {
                if catalog.declarations.contains_key(product_id) {
                    Some((
                        AffinityKey {
                            product_id: product_id.to_string(),
                            issue_age,
                            gender: gender.to_string(),
                            risk_class: risk_class.to_string(),
                            db_option,
                            valuation_cohort: valuation_cohort.map(str::to_string),
                        },
                        members,
                    ))
                } else {
                    tracing::warn!(
                        product_id = %product_id,
                        contracts = members.len(),
                        "skipping contracts — no product config loaded",
                    );
                    None
                }
            },
        )
        .collect();

    let result: Vec<AffinityGroup> = groups_with_config
        .into_iter()
        .map(|(key, members)| {
            let vkey = key.valuation_config_key();
            let decl = catalog
                .declarations
                .get(&key.product_id)
                .expect("filtered to loaded products");
            let product = decl.build_block_product(
                &key,
                &members,
                registry,
                catalog.effective_ul_configs.get(&vkey),
            )?;
            Ok(AffinityGroup {
                block_id: composition.block_for(&key),
                key,
                product,
                contracts: members,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    finish_sorted_groups(result)
}

impl ProductDeclaration {
    pub(crate) fn build_block_product(
        &self,
        key: &AffinityKey,
        members: &[ContractRef],
        registry: &RateTableRegistry,
        effective_ul: Option<&ProductConfigFile>,
    ) -> anyhow::Result<BlockProduct> {
        let base_cfg = match self {
            Self::Fixed(decl) => {
                if let Some(c) = members.iter().find(|c| c.annual_premium <= 0.0) {
                    return Err(anyhow::anyhow!(
                        "policy {} of fixed product '{}' states no annual_premium; a fixed \
                         product's premium is contractual and cannot be derived",
                        c.policy_id,
                        key.product_id
                    ));
                }
                return Ok(BlockProduct::Fixed(FixedBlockProduct {
                    product_code: key.product_id.clone(),
                    issue_age: key.issue_age,
                    template: decl.template.clone(),
                    characteristics: HashMap::from([
                        ("Gender".into(), key.gender.clone()),
                        ("Risk_Class".into(), key.risk_class.clone()),
                    ]),
                    loan_utilization: 0.0,
                }));
            }
            Self::Iswl(decl) => {
                if let Some(c) = members.iter().find(|c| c.annual_premium <= 0.0) {
                    return Err(anyhow::anyhow!(
                        "policy {} of ISWL product '{}' states no annual_premium; its premium \
                         is contractual and cannot be derived",
                        c.policy_id,
                        key.product_id
                    ));
                }
                let cell = decl
                    .template
                    .cell(
                        &key.product_id,
                        key.issue_age,
                        &[
                            ("Gender", key.gender.as_str()),
                            ("Risk_Class", key.risk_class.as_str()),
                        ],
                        registry,
                        None,
                    )
                    .map_err(|e| anyhow::anyhow!("ISWL product '{}': {e}", key.product_id))?;
                return Ok(BlockProduct::Iswl(IswlBlockProduct {
                    product_code: key.product_id.clone(),
                    issue_age: key.issue_age,
                    template: decl.template.clone(),
                    cell,
                    characteristics: HashMap::from([
                        ("Gender".into(), key.gender.clone()),
                        ("Risk_Class".into(), key.risk_class.clone()),
                    ]),
                    loan_utilization: 0.0,
                }));
            }
            Self::ParWl(decl) => {
                if let Some(c) = members.iter().find(|c| c.annual_premium <= 0.0) {
                    return Err(anyhow::anyhow!(
                        "policy {} of par WL product '{}' states no annual_premium; its premium \
                         is contractual and cannot be derived",
                        c.policy_id,
                        key.product_id
                    ));
                }
                return Ok(BlockProduct::ParWl(ParWlBlockProduct {
                    product_code: key.product_id.clone(),
                    issue_age: key.issue_age,
                    template: decl.template.clone(),
                    characteristics: HashMap::from([
                        ("Gender".into(), key.gender.clone()),
                        ("Risk_Class".into(), key.risk_class.clone()),
                    ]),
                    loan_utilization: 0.0,
                }));
            }
            Self::DeferredAnnuity(decl) => {
                if let Some(c) = members
                    .iter()
                    .find(|c| c.annual_premium <= 0.0 && c.va_inforce.is_none())
                {
                    return Err(anyhow::anyhow!(
                        "policy {} of {} '{}' states no consideration (annual_premium); the \
                         single premium opens the account and cannot be derived",
                        c.policy_id,
                        decl.template.label(),
                        key.product_id
                    ));
                }
                return Ok(BlockProduct::DeferredAnnuity(
                    DeferredAnnuityBlockProduct::new(
                        key.product_id.clone(),
                        key.issue_age,
                        decl.template.clone(),
                        HashMap::from([
                            ("Gender".into(), key.gender.clone()),
                            ("Risk_Class".into(), key.risk_class.clone()),
                        ]),
                    ),
                ));
            }
            Self::UniversalLife(cfg) => cfg,
        };
        let rep = &members[0];
        let product = effective_ul
            .unwrap_or(base_cfg.as_ref())
            .build_with_registry(
                PolicyInputs {
                    issue_age: key.issue_age,
                    face_amount: rep.face_amount,
                    target_premium: rep.face_amount / 100.0,
                    db_option: key.db_option,
                    premium_mode: None,
                    characteristics: HashMap::from([
                        ("Gender".into(), key.gender.clone()),
                        ("Risk_Class".into(), key.risk_class.clone()),
                    ]),
                },
                registry,
            )
            .map_err(|e| anyhow::anyhow!("Failed to build product for {:?}: {}", key, e))?;
        Ok(BlockProduct::UniversalLife(product))
    }
}

fn finish_sorted_groups(mut result: Vec<AffinityGroup>) -> anyhow::Result<Vec<AffinityGroup>> {
    // Largest groups first (the point of affinity grouping), THEN by key.
    //
    // The tie-break is the fix, not decoration. `sort_by_key` is stable, and
    // contract count is nowhere near a unique key — in
    // `data/inforce/policies.csv` most of the 122 groups hold a single
    // contract, so almost every pair is tied. Stable sort preserved their
    // incoming order, which came from a `HashMap` and therefore from a
    // per-process hash seed. The result: block order differed between two runs
    // of the same config, `projection.rs` summed `total_av` ACROSS blocks in
    // that order, float addition is not associative, and every block got a
    // different portfolio weight before a single month was projected. Two
    // identical runs disagreed on 3,020 of 3,050 block-month results.
    //
    // Ordering by the key after the count makes this a TOTAL order, so the
    // returned sequence is a function of the contracts alone.
    result.sort_by(|a, b| group_order((a.contracts.len(), &a.key), (b.contracts.len(), &b.key)));
    refuse_mixed_loan_blocks(&result)?;
    Ok(result)
}

/// Whether the product is a whole-life family that offers loans
/// (`spec/policy-loans` REQ-502).
fn offers_whole_life_loans(product: &BlockProduct) -> bool {
    match product {
        BlockProduct::Fixed(f) => matches!(
            f.template,
            FixedProductTemplate::WholeLife { loan: Some(_), .. }
        ),
        BlockProduct::Iswl(i) => i.template.loan.is_some(),
        BlockProduct::ParWl(p) => p.template.loan.is_some(),
        BlockProduct::UniversalLife(_) | BlockProduct::DeferredAnnuity(_) => false,
    }
}

/// Refuse a block holding both UL and a whole-life product that offers
/// loans (`spec/policy-loans` D-9, DQ-7). The loan memo is a block total and
/// posts to one product section's account, so the mix would post UL's and the
/// whole-life loans together to whichever section the block resolves.
fn refuse_mixed_loan_blocks(groups: &[AffinityGroup]) -> anyhow::Result<()> {
    let mut ul: HashSet<&str> = HashSet::new();
    let mut whole_life: HashMap<&str, &str> = HashMap::new();
    for g in groups {
        if g.product.as_universal_life().is_some() {
            ul.insert(&g.block_id);
        } else if offers_whole_life_loans(&g.product) {
            whole_life.insert(&g.block_id, &g.key.product_id);
        }
    }
    let mut mixed: Vec<(&str, &str)> = whole_life
        .into_iter()
        .filter(|(block, _)| ul.contains(block))
        .collect();
    mixed.sort();
    match mixed.first() {
        None => Ok(()),
        Some((block, product)) => Err(anyhow::anyhow!(
            "block '{block}' holds UL and the whole-life product '{product}', which offers \
             loans; the block's loan memo cannot post to both (spec/policy-loans DQ-7). Put \
             them in separate blocks"
        )),
    }
}

#[cfg(test)]
mod ordering_tests {
    use super::*;

    fn key(product: &str, age: u32, gender: &str, risk: &str) -> AffinityKey {
        AffinityKey {
            product_id: product.to_string(),
            issue_age: age,
            gender: gender.to_string(),
            risk_class: risk.to_string(),
            db_option: None,
            valuation_cohort: None,
        }
    }

    /// The whole property, stated as a test: sorting is a function of CONTENT,
    /// not of the order the groups happened to arrive in.
    ///
    /// This is the regression guard for a defect that cost two identical runs
    /// 3,020 of 3,050 differing block-month results. `sort_by_key` is stable
    /// and contract count is nowhere near unique — most real groups hold one
    /// contract — so ties kept the incoming order, which came from a `HashMap`
    /// and therefore from a per-process hash seed.
    ///
    /// Every group below has ONE contract, so the count decides nothing and the
    /// tie-break decides everything. Without it this test fails: the two input
    /// orders come out different.
    #[test]
    fn group_order_is_total_so_input_order_cannot_survive() {
        let keys = [
            key("ul_standard", 45, "M", "NS"),
            key("gul_lifetime", 30, "F", "PF"),
            key("iul_accumulation", 62, "M", "SM"),
            key("ul_standard", 30, "F", "NS"),
            key("vul_custom", 51, "F", "SM"),
        ];

        let mut forward: Vec<&AffinityKey> = keys.iter().collect();
        let mut reversed: Vec<&AffinityKey> = keys.iter().rev().collect();

        forward.sort_by(|a, b| group_order((1, a), (1, b)));
        reversed.sort_by(|a, b| group_order((1, a), (1, b)));

        assert_eq!(
            forward, reversed,
            "two orderings of the same groups must sort identically"
        );
    }

    /// Bigger groups still come first — the reason the sort exists at all.
    /// The tie-break must not have quietly become the primary key.
    #[test]
    fn larger_groups_come_first() {
        let small = key("aaa_sorts_first", 20, "F", "NS");
        let large = key("zzz_sorts_last", 70, "M", "SM");

        let mut v = [(1usize, &small), (9usize, &large)];
        v.sort_by(|a, b| group_order((a.0, a.1), (b.0, b.1)));

        assert_eq!(v[0].0, 9, "the 9-contract group leads despite its key");
    }

    /// Ties are broken by the key's own field order: product, age, gender,
    /// risk class. Pinned because `AffinityKey`'s derived `Ord` follows
    /// declaration order, so reordering the struct's fields silently reorders
    /// every run's blocks.
    #[test]
    fn ties_break_on_product_then_age() {
        let mut v = [
            key("ul_standard", 50, "M", "NS"),
            key("ul_standard", 30, "M", "NS"),
            key("gul_lifetime", 99, "M", "NS"),
        ];
        v.sort_by(|a, b| group_order((1, a), (1, b)));

        assert_eq!(v[0].product_id, "gul_lifetime");
        assert_eq!(v[1].issue_age, 30);
        assert_eq!(v[2].issue_age, 50);
    }
}

/// Block composition — which products share an asset portfolio (issue #101).
#[cfg(test)]
mod composition_tests {
    use super::*;
    use rips::engine::BlockComposition as Declared;

    fn key(product: &str) -> AffinityKey {
        AffinityKey {
            product_id: product.to_string(),
            issue_age: 45,
            gender: "M".to_string(),
            risk_class: "NS".to_string(),
            db_option: None,
            valuation_cohort: None,
        }
    }

    fn known(products: &[&str]) -> HashSet<String> {
        products.iter().map(|p| p.to_string()).collect()
    }

    fn declared(id: &str, products: &[&str]) -> Declared {
        Declared {
            id: id.to_string(),
            products: products.iter().map(|p| p.to_string()).collect(),
        }
    }

    /// Declaring nothing leaves every product in a block of its own — the
    /// behaviour since phase 1b. This is what makes the feature additive: a run
    /// that says nothing about blocks gets exactly the run it got yesterday.
    #[test]
    fn an_empty_composition_gives_every_product_its_own_block() {
        let c = BlockComposition::resolve(&[], &known(&["ul_standard", "gul_lifetime"])).unwrap();
        assert_eq!(c.block_for(&key("ul_standard")), "ul_standard");
        assert_eq!(c.block_for(&key("gul_lifetime")), "gul_lifetime");
    }

    /// Declared products answer to the block; undeclared ones still answer to
    /// themselves. Partial composition is the normal case, not an edge one.
    #[test]
    fn declared_products_share_a_block_and_the_rest_do_not() {
        let c = BlockComposition::resolve(
            &[declared(
                "retail_life",
                &["ul_standard", "iul_accumulation"],
            )],
            &known(&["ul_standard", "iul_accumulation", "vul_custom"]),
        )
        .unwrap();

        assert_eq!(c.block_for(&key("ul_standard")), "retail_life");
        assert_eq!(c.block_for(&key("iul_accumulation")), "retail_life");
        assert_eq!(c.block_for(&key("vul_custom")), "vul_custom");
    }

    /// A product in two blocks is refused. Its policies would be split across
    /// two asset portfolios with no rule saying which, and the answer would
    /// come down to map ordering — the defect class that cost 3,020 of 3,050
    /// block-months once already.
    #[test]
    fn a_product_in_two_blocks_is_refused() {
        let err = BlockComposition::resolve(
            &[
                declared("retail_life", &["ul_standard"]),
                declared("guaranteed", &["ul_standard"]),
            ],
            &known(&["ul_standard"]),
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.to_string().contains("ul_standard"),
            "names the product: {err}"
        );
        assert!(
            err.to_string().contains("retail_life") && err.to_string().contains("guaranteed"),
            "names both: {err}"
        );
    }

    /// A block naming a product the run does not build is refused, and the
    /// message lists what IS available.
    ///
    /// Almost always a typo. Without the check the failure is silence: the
    /// block holds fewer products than its author believes, and the assets it
    /// was meant to pool never pool.
    #[test]
    fn a_block_naming_an_unknown_product_is_refused() {
        let err = BlockComposition::resolve(
            &[declared("retail_life", &["ul_standrad"])],
            &known(&["ul_standard", "vul_custom"]),
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.to_string().contains("ul_standrad"),
            "names the typo: {err}"
        );
        assert!(
            err.to_string().contains("ul_standard"),
            "lists what is available: {err}"
        );
    }

    /// A block named after a product it does not contain is refused: that
    /// product's own block would answer to the same id.
    #[test]
    fn a_block_colliding_with_an_undeclared_products_name_is_refused() {
        let err = BlockComposition::resolve(
            &[declared("vul_custom", &["ul_standard"])],
            &known(&["ul_standard", "vul_custom"]),
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.to_string().contains("vul_custom"),
            "names the collision: {err}"
        );
    }

    /// An empty block is refused rather than ignored. It declares an intent
    /// that nothing carries out.
    #[test]
    fn an_empty_block_is_refused() {
        let err =
            BlockComposition::resolve(&[declared("retail_life", &[])], &known(&["ul_standard"]))
                .unwrap_err()
                .to_string();
        assert!(err.to_string().contains("retail_life"));
    }
}

#[cfg(test)]
mod fixed_tests {
    //! The fixed branch of `build_affinity_groups` — issue #133, spec
    //! `fixed-products-in-blocks` REQ-101/103 (T-204).

    use super::*;

    fn contract(policy_id: u64, product: &str, premium: f64) -> Contract {
        Contract {
            policy_id,
            product_id: product.to_string(),
            gender: "M".to_string(),
            risk_class: "NS".to_string(),
            issue_age: 40,
            face_amount: 100_000.0,
            annual_premium: premium,
            premium_mode: Some(1),
            issue_date: "2026-01-01".to_string(),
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

    fn term() -> HashMap<String, FixedProductDecl> {
        HashMap::from([(
            "TERM_20".to_string(),
            FixedProductDecl {
                template: FixedProductTemplate::Term {
                    term_years: 20,
                    premium_term: None,
                    is_decreasing: false,
                },
                valuation_bases: Vec::new(),
                valuation_rules: Vec::new(),
            },
        )])
    }

    fn composition() -> BlockComposition {
        BlockComposition::resolve(&[], &HashSet::from(["TERM_20".to_string()])).unwrap()
    }

    #[test]
    fn a_fixed_product_groups_from_its_template_with_no_ul_toml() {
        let contracts = [contract(1, "TERM_20", 600.0), contract(2, "TERM_20", 900.0)];
        let groups = build_affinity_groups(
            &contracts,
            &HashMap::new(),
            &term(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &RateTableRegistry::new(),
            &composition(),
        )
        .unwrap();
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert_eq!(
            g.block_id, "TERM_20",
            "a fixed product's block is its own, like any product's"
        );
        assert!(
            matches!(&g.product, BlockProduct::Fixed(f) if f.product_code == "TERM_20" && f.issue_age == 40),
            "the product is the template plus the cell"
        );
        assert_eq!(g.product.characteristics()["Gender"], "M");
        assert_eq!(g.product.characteristics()["Risk_Class"], "NS");
        assert!(!g.product.credits_interest());
        assert_eq!(g.contracts.len(), 2);
    }

    fn va() -> HashMap<String, DeferredAnnuityDecl> {
        let section: actuarial_math::product::mappings::ProductSection = toml::from_str(
            r#"
kind = "variable_annuity"
[params]
me_rate = 0.012
surrender_charge = [0.07, 0.06]
[[params.investment_option]]
class = "Equity"
expense = 0.0065
return = 0.08
[params.allocation]
Equity = 1.0
"#,
        )
        .unwrap();
        let template =
            actuarial_math::annuity::VaProductTemplate::from_section("VA_GROWTH", &section)
                .unwrap()
                .unwrap();
        HashMap::from([(
            "VA_GROWTH".to_string(),
            DeferredAnnuityDecl {
                template: DeferredAnnuityTemplate::Variable(Box::new(template)),
                valuation_bases: vec![],
                valuation_rules: vec![],
            },
        )])
    }

    /// `spec/fixed-annuity` D-7: a fixed annuity's columns on a row whose
    /// product is not one are refused, naming the policy.
    #[test]
    fn fixed_annuity_columns_on_another_product_are_refused() {
        let mut c = contract(4, "VA_GROWTH", 100_000.0);
        c.fixed_annuity = Some(crate::contracts::FixedAnnuityInforce {
            admin_mgsv: Some(1.0),
            ..Default::default()
        });
        let composition =
            BlockComposition::resolve(&[], &HashSet::from(["VA_GROWTH".to_string()])).unwrap();
        let err = match build_affinity_groups(
            &[c],
            &HashMap::new(),
            &HashMap::new(),
            &va(),
            &HashMap::new(),
            &HashMap::new(),
            &RateTableRegistry::new(),
            &composition,
        ) {
            Err(e) => e,
            Ok(_) => panic!("FA columns on a VA must be refused"),
        };
        assert!(
            err.to_string().contains("policy 4") && err.to_string().contains("not a fixed annuity"),
            "{err}"
        );
    }

    /// spec/variable-annuity D-4: a VA groups from its mapping section with
    /// no UL TOML, and a contract without a consideration is refused by name.
    #[test]
    fn a_variable_annuity_groups_from_its_template() {
        let contracts = [
            contract(1, "VA_GROWTH", 100_000.0),
            contract(2, "VA_GROWTH", 50_000.0),
        ];
        let composition =
            BlockComposition::resolve(&[], &HashSet::from(["VA_GROWTH".to_string()])).unwrap();
        let groups = build_affinity_groups(
            &contracts,
            &HashMap::new(),
            &HashMap::new(),
            &va(),
            &HashMap::new(),
            &HashMap::new(),
            &RateTableRegistry::new(),
            &composition,
        )
        .unwrap();
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert!(
            matches!(&g.product, BlockProduct::DeferredAnnuity(v) if v.product_code == "VA_GROWTH" && v.issue_age == 40),
            "{:?}",
            g.product
        );
        assert_eq!(g.contracts.len(), 2);

        let err = match build_affinity_groups(
            &[contract(3, "VA_GROWTH", 0.0)],
            &HashMap::new(),
            &HashMap::new(),
            &va(),
            &HashMap::new(),
            &HashMap::new(),
            &RateTableRegistry::new(),
            &composition,
        ) {
            Err(e) => e,
            Ok(_) => panic!("a VA with no consideration must be refused"),
        };
        assert!(
            err.to_string().contains("policy 3") && err.to_string().contains("VA_GROWTH"),
            "{err}"
        );
    }

    fn iswl() -> (HashMap<String, IswlProductDecl>, RateTableRegistry) {
        use actuarial_math::common::rate_table::RateTableBuilder;
        let section: actuarial_math::product::mappings::ProductSection = toml::from_str(
            r#"
kind = "iswl"
[params]
premium_years = 100
cash_value_factors = [0.0, 0.02]
guaranteed_rate = 0.03
coi_rates = "iswl_coi"
coi_rate_basis = "monthly"
coi_mode = "monthly"
load_design = "net_premium"
net_premium_per_unit = "iswl_npu"
"#,
        )
        .unwrap();
        let template = IswlTemplate::from_section("ISWL", &section)
            .unwrap()
            .unwrap();
        let mut registry = RateTableRegistry::new();
        registry.add_table(
            RateTableBuilder::new("iswl_coi")
                .add_dimension("Issue_Age", 40, 40)
                .add_dimension("Policy_Year", 1, 80)
                .build(vec![0.1; 80])
                .unwrap(),
        );
        registry.add_table(
            RateTableBuilder::new("iswl_npu")
                .add_dimension("Issue_Age", 40, 40)
                .build(vec![14.0])
                .unwrap(),
        );
        (
            HashMap::from([(
                "ISWL".to_string(),
                IswlProductDecl {
                    template,
                    valuation_bases: vec![],
                    valuation_rules: vec![],
                },
            )]),
            registry,
        )
    }

    /// spec/iswl D-7, REQ-304: an ISWL group resolves its cell's rates once,
    /// and each policy opens with its own fund and election.
    #[test]
    fn an_iswl_product_groups_with_its_cell_and_each_policy_its_fund() {
        let (decls, registry) = iswl();
        let mut elected = contract(1, "ISWL", 2_000.0);
        elected.fund_value = 3_250.0;
        elected.premium_offset = true;
        let contracts = [elected, contract(2, "ISWL", 2_000.0)];
        let composition =
            BlockComposition::resolve(&[], &HashSet::from(["ISWL".to_string()])).unwrap();
        let groups = build_affinity_groups(
            &contracts,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &decls,
            &HashMap::new(),
            &registry,
            &composition,
        )
        .unwrap();
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        let BlockProduct::Iswl(p) = &g.product else {
            panic!("{:?}", g.product)
        };
        assert_eq!((p.product_code.as_str(), p.issue_age), ("ISWL", 40));
        assert_eq!(p.cell.coi_rates_monthly_per_1000.len(), 80);
        assert_eq!(p.cell.net_premium_per_unit, 14.0);

        let opening: Vec<ContractState> = g
            .contracts
            .iter()
            .map(|c| opening_contract(&g.product, c))
            .collect();
        let by_id = |id: u64| {
            let i = g.contracts.iter().position(|c| c.policy_id == id).unwrap();
            opening[i].clone()
        };
        assert_eq!(
            by_id(1),
            ContractState::Iswl {
                fund: Fund { value: 3_250.0 },
                charge_excess_total: 0.0,
                offset_elected: true,
                loan: None,
            }
        );
        assert_eq!(
            by_id(2),
            ContractState::Iswl {
                fund: Fund { value: 0.0 },
                charge_excess_total: 0.0,
                offset_elected: false,
                loan: None,
            },
            "new business opens at zero"
        );
    }

    #[test]
    fn iswl_refuses_a_missing_premium_and_another_product_refuses_its_columns() {
        let (decls, registry) = iswl();
        let composition = BlockComposition::resolve(
            &[],
            &HashSet::from(["ISWL".to_string(), "TERM_20".to_string()]),
        )
        .unwrap();
        let err = match build_affinity_groups(
            &[contract(5, "ISWL", 0.0)],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &decls,
            &HashMap::new(),
            &registry,
            &composition,
        ) {
            Err(e) => e,
            Ok(_) => panic!("an ISWL policy with no premium must be refused"),
        };
        assert!(
            err.to_string().contains("policy 5") && err.to_string().contains("ISWL"),
            "{err}"
        );

        let mut term_with_fund = contract(6, "TERM_20", 650.0);
        term_with_fund.fund_value = 10.0;
        let err = match build_affinity_groups(
            &[term_with_fund],
            &HashMap::new(),
            &term(),
            &HashMap::new(),
            &decls,
            &HashMap::new(),
            &registry,
            &composition,
        ) {
            Err(e) => e,
            Ok(_) => panic!("a fund on a term policy must be refused"),
        };
        assert!(
            err.to_string().contains("policy 6") && err.to_string().contains("not an ISWL product"),
            "{err}"
        );

        // A COI table short of the limiting age fails at the cell, naming it.
        let mut short = RateTableRegistry::new();
        short.add_table(
            actuarial_math::common::rate_table::RateTableBuilder::new("iswl_coi")
                .add_dimension("Issue_Age", 40, 40)
                .add_dimension("Policy_Year", 1, 30)
                .build(vec![0.1; 30])
                .unwrap(),
        );
        let err = match build_affinity_groups(
            &[contract(8, "ISWL", 2_000.0)],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &decls,
            &HashMap::new(),
            &short,
            &composition,
        ) {
            Err(e) => e,
            Ok(_) => panic!("a short COI table must be refused"),
        };
        assert!(
            err.to_string().contains("issue age 40 policy year 31"),
            "{err}"
        );
    }

    #[test]
    fn a_fixed_contract_stating_no_premium_is_refused_by_name() {
        let contracts = [contract(7, "TERM_20", 0.0)];
        let err = match build_affinity_groups(
            &contracts,
            &HashMap::new(),
            &term(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &RateTableRegistry::new(),
            &composition(),
        ) {
            Err(e) => e,
            Ok(_) => panic!("a zero premium must be refused"),
        };
        assert!(
            err.to_string().contains("policy 7") && err.to_string().contains("annual_premium"),
            "{err}"
        );
    }

    #[test]
    fn a_product_in_neither_map_is_skipped_as_before() {
        let contracts = [contract(1, "NOT_A_PRODUCT", 600.0)];
        let groups = build_affinity_groups(
            &contracts,
            &HashMap::new(),
            &term(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &RateTableRegistry::new(),
            &BlockComposition::resolve(&[], &HashSet::new()).unwrap(),
        )
        .unwrap();
        assert!(groups.is_empty());
    }

    fn par_wl() -> HashMap<String, ParWlProductDecl> {
        HashMap::from([(
            "PAR".to_string(),
            ParWlProductDecl {
                template: ParWlTemplate {
                    premium_years: 100,
                    cash_value_factors: vec![0.0, 0.02],
                    minimum_accumulation_rate: 0.03,
                    loan: None,
                },
                valuation_bases: vec![],
                valuation_rules: vec![],
            },
        )])
    }

    fn par_wl_contract(
        policy_id: u64,
        election: actuarial_math::policy_month::par_wl::Election,
    ) -> Contract {
        let mut c = contract(policy_id, "PAR", 2_000.0);
        c.par_wl = Some(crate::contracts::ParWlInforce {
            election,
            pua_face: 800.0,
            div_accumulation: 120.0,
            ..Default::default()
        });
        c
    }

    fn build_par(contracts: &[Contract]) -> anyhow::Result<Vec<AffinityGroup>> {
        let composition = BlockComposition::resolve(
            &[],
            &HashSet::from(["PAR".to_string(), "TERM_20".to_string()]),
        )
        .unwrap();
        build_affinity_groups(
            contracts,
            &HashMap::new(),
            &term(),
            &HashMap::new(),
            &HashMap::new(),
            &par_wl(),
            &RateTableRegistry::new(),
            &composition,
        )
    }

    /// `spec/par-wl` T-203: a par WL row opens with its layers and election;
    /// a par WL row with no election, a bad election, or par WL columns on
    /// another product, is refused by policy.
    #[test]
    fn par_wl_opens_its_layers_and_refuses_what_it_cannot_default() {
        use actuarial_math::policy_month::par_wl::Election;
        let pua = Election {
            pua: 1.0,
            ..Election::default()
        };
        let groups = build_par(&[par_wl_contract(1, pua)]).unwrap();
        let g = &groups[0];
        assert!(matches!(g.product, BlockProduct::ParWl(_)));
        assert!(!g.product.credits_interest());
        let ContractState::ParWl {
            state, election, ..
        } = opening_contract(&g.product, &g.contracts[0])
        else {
            panic!("a par WL policy opens par WL state");
        };
        assert_eq!((state.pua_face, state.accumulate.value), (800.0, 120.0));
        assert_eq!(election, pua);

        let mut none = contract(2, "PAR", 2_000.0);
        none.par_wl = None;
        let err = build_par(&[none]).err().unwrap();
        assert!(
            err.to_string().contains("policy 2")
                && err.to_string().contains("no dividend election"),
            "{err}"
        );

        let bad = Election {
            pua: 0.6,
            cash: 0.6,
            ..Election::default()
        };
        let err = build_par(&[par_wl_contract(3, bad)]).err().unwrap();
        assert!(
            err.to_string().contains("policy 3") && err.to_string().contains("sum to"),
            "{err}"
        );

        let mut term_row = par_wl_contract(4, pua);
        term_row.product_id = "TERM_20".into();
        let err = build_par(&[term_row]).err().unwrap();
        assert!(
            err.to_string().contains("policy 4")
                && err.to_string().contains("not a par WL product"),
            "{err}"
        );
    }

    // ── Whole-life policy loans (spec/policy-loans T-203) ─────────────────

    fn loan_terms(rate: f64) -> LoanTerms {
        LoanTerms::new(rate).unwrap()
    }

    fn wl_with_loans() -> HashMap<String, FixedProductDecl> {
        let mut m = term();
        m.insert(
            "WL".to_string(),
            FixedProductDecl {
                template: FixedProductTemplate::WholeLife {
                    premium_years: 20,
                    cash_value_factors: Some(vec![0.0, 0.02, 0.04]),
                    loan: Some(loan_terms(0.08)),
                },
                valuation_bases: Vec::new(),
                valuation_rules: Vec::new(),
            },
        );
        m.insert(
            "WL_NOLOAN".to_string(),
            FixedProductDecl {
                template: FixedProductTemplate::WholeLife {
                    premium_years: 20,
                    cash_value_factors: Some(vec![0.0, 0.02, 0.04]),
                    loan: None,
                },
                valuation_bases: Vec::new(),
                valuation_rules: Vec::new(),
            },
        );
        m
    }

    fn build_loans(contracts: &[Contract]) -> anyhow::Result<Vec<AffinityGroup>> {
        let (iswl_products, registry) = iswl_with_loans();
        let mut par = par_wl();
        par.get_mut("PAR").unwrap().template.loan = Some(loan_terms(0.07));
        let composition = BlockComposition::resolve(
            &[],
            &HashSet::from([
                "WL".to_string(),
                "WL_NOLOAN".to_string(),
                "TERM_20".to_string(),
                "ISWL".to_string(),
                "PAR".to_string(),
            ]),
        )
        .unwrap();
        build_affinity_groups(
            contracts,
            &HashMap::new(),
            &wl_with_loans(),
            &HashMap::new(),
            &iswl_products,
            &par,
            &registry,
            &composition,
        )
    }

    fn iswl_with_loans() -> (HashMap<String, IswlProductDecl>, RateTableRegistry) {
        let (mut products, registry) = iswl();
        products.get_mut("ISWL").unwrap().template.loan = Some(
            loan_terms(0.06)
                .with_loaned_fund_spread(0.02, 0.03)
                .unwrap(),
        );
        (products, registry)
    }

    fn opening_of(groups: &[AffinityGroup], id: u64) -> ContractState {
        let g = groups
            .iter()
            .find(|g| g.contracts.iter().any(|c| c.policy_id == id))
            .unwrap();
        let c = g.contracts.iter().find(|c| c.policy_id == id).unwrap();
        opening_contract(&g.product, c)
    }

    /// T-203 (REQ-503, Q-1): a row with a loan on a product that offers
    /// loans opens with it, all principal, the accrued interest beside it;
    /// new business opens with a zero loan; a product without `loan_rate`
    /// opens as it did.
    #[test]
    fn a_whole_life_row_opens_with_its_loan() {
        let mut loaned = contract(1, "WL", 1_800.0);
        loaned.loan_balance = 3_000.0;
        loaned.loan_accrued_interest = 45.0;
        let fresh = contract(2, "WL", 1_800.0);
        let plain = contract(3, "WL_NOLOAN", 1_800.0);
        let groups = build_loans(&[loaned, fresh, plain]).unwrap();
        assert_eq!(
            opening_of(&groups, 1),
            ContractState::WholeLife {
                loan: PolicyLoan {
                    terms: loan_terms(0.08),
                    loan: Loan {
                        principal: 3_000.0,
                        capitalised: 0.0,
                        accrued: 45.0,
                    },
                },
            }
        );
        assert_eq!(
            opening_of(&groups, 2),
            ContractState::WholeLife {
                loan: PolicyLoan {
                    terms: loan_terms(0.08),
                    loan: Loan::default(),
                },
            }
        );
        assert_eq!(opening_of(&groups, 3), ContractState::None);
    }

    /// T-203 (REQ-105): the policy's terms, stated in full, replace the
    /// product's; stated in part, the row is refused naming the policy.
    #[test]
    fn a_policys_own_terms_replace_the_products_wholesale() {
        let mut own = contract(1, "WL", 1_800.0);
        own.loan_rate = Some(0.05);
        let mut iswl_own = contract(2, "ISWL", 2_400.0);
        iswl_own.loan_rate = Some(0.07);
        iswl_own.loaned_fund_spread = Some(0.01);
        iswl_own.loan_balance = 500.0;
        let groups = build_loans(&[own, iswl_own]).unwrap();
        let ContractState::WholeLife { loan } = opening_of(&groups, 1) else {
            panic!("a whole-life loan arm");
        };
        assert_eq!(loan.terms, loan_terms(0.05));
        let ContractState::Iswl { loan, .. } = opening_of(&groups, 2) else {
            panic!("an ISWL arm");
        };
        assert_eq!(
            loan.unwrap().terms,
            loan_terms(0.07)
                .with_loaned_fund_spread(0.01, 0.03)
                .unwrap()
        );
        assert_eq!(loan.unwrap().loan.principal, 500.0);

        let mut part = contract(3, "ISWL", 2_400.0);
        part.loan_rate = Some(0.07);
        let err = build_loans(&[part]).err().unwrap();
        assert!(
            err.to_string().contains("policy 3")
                && err.to_string().contains("some of its loan terms"),
            "{err}"
        );
        let mut spread_on_wl = contract(4, "WL", 1_800.0);
        spread_on_wl.loan_rate = Some(0.05);
        spread_on_wl.loaned_fund_spread = Some(0.01);
        let err = build_loans(&[spread_on_wl]).err().unwrap();
        assert!(
            err.to_string().contains("policy 4")
                && err.to_string().contains("some of its loan terms"),
            "{err}"
        );
        let mut bad = contract(5, "PAR", 2_000.0);
        bad.par_wl = Some(crate::contracts::ParWlInforce {
            election: actuarial_math::policy_month::par_wl::Election {
                cash: 1.0,
                ..Default::default()
            },
            ..Default::default()
        });
        bad.loan_rate = Some(1.5);
        let err = build_loans(&[bad]).err().unwrap();
        assert!(err.to_string().contains("policy 5"), "{err}");
    }

    /// T-203 (REQ-502): a loan on a product that offers none fails naming
    /// the policy — a whole-life product without `loan_rate`, and a term
    /// product. The whole-life loan columns on UL or a VA are refused too.
    #[test]
    fn a_loan_on_a_product_that_offers_none_is_refused() {
        for (id, product) in [(1, "WL_NOLOAN"), (2, "TERM_20")] {
            let mut c = contract(id, product, 1_800.0);
            c.loan_balance = 1_000.0;
            let err = build_loans(&[c]).err().unwrap();
            assert!(
                err.to_string().contains(&format!("policy {id}"))
                    && err.to_string().contains("offers no loans"),
                "{err}"
            );
            let mut c = contract(id, product, 1_800.0);
            c.loan_rate = Some(0.05);
            let err = build_loans(&[c]).err().unwrap();
            assert!(err.to_string().contains("offers no loans"), "{err}");
        }
        // A product in no whole-life map, as UL or a VA is.
        let mut c = contract(9, "UL_X", 1_000.0);
        c.loan_accrued_interest = 10.0;
        let err = build_loans(&[c]).err().unwrap();
        assert!(
            err.to_string().contains("policy 9")
                && err.to_string().contains("not a whole-life product"),
            "{err}"
        );
    }
}

#[cfg(test)]
mod db_option_tests {
    //! The death-benefit option is a contract form: a non-default option
    //! groups separately and its group product carries it (actuary decision
    //! 2026-09-28 — the inforce carries db_option for every UL contract).

    use super::*;

    fn contract(policy_id: u64, db_option: Option<DeathBenefitOption>) -> Contract {
        Contract {
            policy_id,
            product_id: "iul_accumulation".to_string(),
            gender: "M".to_string(),
            risk_class: "NS".to_string(),
            issue_age: 45,
            face_amount: 250_000.0,
            annual_premium: 3_000.0,
            premium_mode: Some(1),
            issue_date: "2026-01-01".to_string(),
            loan_balance: 0.0,
            audit: false,
            db_option,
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

    fn iul_config() -> HashMap<String, ProductConfigFile> {
        const IUL_ACCUMULATION_TOML: &str = r#"
cycle_steps = [
    "EnforceTaxLimits",
    "ApplyPremium",
    "DeductExpenseCharges",
    "CreditInterest",
    "CalculateDeathBenefit",
    "CalculateNAAR",
    "DeductCOI",
    "ApplyMortality",
    "ApplyLapse",
    "CalculateSurrenderValue",
    "RecordEndOfPeriod",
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
allocation = 0.60

[[indexed_crediting.strategies]]
name = "sp500_par75"
index = "SP500"
term_months = 24
cap = 1.0e9
participation = 0.75
floor = 0.0
allocation = 0.40

[[charges]]
name = "policy_fee"
amount = 150.0
frequency = "Annual"
basis = "Flat"

[[charges]]
name = "premium_load"
amount = 0.06
guaranteed_amount = 0.08
frequency = "PerPremium"
basis = "PercentOfPremium"

[[charges]]
name = "unit_load"
amount = 0.30
guaranteed_amount = 0.45
frequency = "Monthly"
basis = "PerThousand"

[[charges]]
name = "asset_admin_fee"
amount = 0.000417
guaranteed_amount = 0.000625
frequency = "Monthly"
basis = "PercentOfAV"

[surrender_schedule]
is_percentage = true
charges = [0.10, 0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01, 0.01]

[[rate_table_mappings]]
role = "coi"
table = "coi"

[[valuation_bases]]
name = "best_estimate"
method = "best_estimate_pv_continue_current"
assumption_set = "iul_synthetic_best_estimate"

[[valuation_bases]]
name = "guaranteed_gpv"
method = "gpv_guaranteed_continue_premiums_floored"
assumption_set = "iul_synthetic_guaranteed_gpv"
"#;
        let lib = flexible_engine::valuation_method::ValuationMethodLibrary::from_directory(
            std::path::Path::new("data/valuation-methods"),
        )
        .expect("engine-keep valuation-methods library loads");
        let mut cfg: ProductConfigFile =
            toml::from_str(IUL_ACCUMULATION_TOML).expect("synthetic IUL TOML parses");
        cfg.hydrate_with_library(&lib)
            .expect("synthetic IUL hydrates against engine-keep library");
        HashMap::from([("iul_accumulation".to_string(), cfg)])
    }

    fn synthetic_rate_registry() -> RateTableRegistry {
        static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = DIR.get_or_init(|| {
            let tmp = tempfile::tempdir().unwrap();
            let coi_dir = tmp.path().join("coi");
            std::fs::create_dir_all(&coi_dir).unwrap();
            std::fs::write(
                coi_dir.join("set.toml"),
                "name = \"coi\"\n\
                 categorical = [\"Gender\", \"Risk_Class\"]\n\
                 [[table]]\n\
                 file = \"table.csv\"\n\
                 Gender = [\"M\", \"F\"]\n\
                 Risk_Class = [\"SPF\", \"PF\", \"NS\", \"PSM\", \"SM\"]\n",
            )
            .unwrap();
            let mut csv = String::from("Issue_Age,Policy_Year,Rate\n");
            for age in 20..=85u32 {
                let max_yr = 121u32.saturating_sub(age).max(1);
                for yr in 1..=max_yr {
                    let x = (age + yr - 1) as f64;
                    let q = (0.0003 + 0.00012 * (0.096 * (x - 20.0)).exp()).min(1.0);
                    let rate = (1000.0 * 1.15 * q).min(500.0);
                    csv.push_str(&format!("{age},{yr},{rate:.6}\n"));
                }
            }
            std::fs::write(coi_dir.join("table.csv"), csv).unwrap();
            let corr_dir = tmp.path().join("corridor");
            std::fs::create_dir_all(&corr_dir).unwrap();
            std::fs::copy(
                "data/tables/corridor/corridor_factors.csv",
                corr_dir.join("corridor_factors.csv"),
            )
            .unwrap();
            tmp
        });
        RateTableRegistry::from_directory(dir.path()).unwrap()
    }

    #[test]
    fn a_non_default_db_option_groups_separately_and_its_product_carries_it() {
        let configs = iul_config();
        let default = configs["iul_accumulation"].constraints.default_db_option;
        assert_eq!(
            default,
            DeathBenefitOption::LevelA,
            "iul_accumulation is level-face"
        );
        let registry = synthetic_rate_registry();
        let composition =
            BlockComposition::resolve(&[], &HashSet::from(["iul_accumulation".to_string()]))
                .unwrap();
        let contracts = [
            contract(1, None),
            contract(2, Some(DeathBenefitOption::LevelA)),
            contract(3, Some(DeathBenefitOption::IncreasingB)),
        ];
        let groups = build_affinity_groups(
            &contracts,
            &configs,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &registry,
            &composition,
        )
        .unwrap();
        assert_eq!(
            groups.len(),
            2,
            "blank and an explicit default share a group"
        );
        let by_option = |db: Option<DeathBenefitOption>| {
            groups
                .iter()
                .find(|g| g.key.db_option == db)
                .expect("group present")
        };
        let level = by_option(None);
        let increasing = by_option(Some(DeathBenefitOption::IncreasingB));
        assert_eq!(level.contracts.len(), 2);
        assert_eq!(increasing.contracts.len(), 1);
        let option_of = |g: &AffinityGroup| match &g.product {
            BlockProduct::UniversalLife(p) => p.db_option,
            _ => panic!("a UL group product"),
        };
        assert_eq!(option_of(level), DeathBenefitOption::LevelA);
        assert_eq!(option_of(increasing), DeathBenefitOption::IncreasingB);
        // The default keeps the historical product key; the other is marked.
        assert_eq!(level.key.product_key(), "iul_accumulation_M_NS_age45");
        assert_eq!(
            increasing.key.product_key(),
            "iul_accumulation_M_NS_age45_IncreasingB"
        );
        // One block: the option splits products, never asset portfolios.
        assert_eq!(level.block_id, increasing.block_id);
    }

    #[test]
    fn a_db_option_on_a_non_ul_product_is_an_error() {
        let fixed = HashMap::from([(
            "TERM_20".to_string(),
            FixedProductDecl {
                template: FixedProductTemplate::Term {
                    term_years: 20,
                    premium_term: None,
                    is_decreasing: false,
                },
                valuation_bases: Vec::new(),
                valuation_rules: Vec::new(),
            },
        )]);
        let mut c = contract(1, Some(DeathBenefitOption::LevelA));
        c.product_id = "TERM_20".to_string();
        let err = match build_affinity_groups(
            &[c],
            &HashMap::new(),
            &fixed,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &RateTableRegistry::new(),
            &BlockComposition::resolve(&[], &HashSet::from(["TERM_20".to_string()])).unwrap(),
        ) {
            Err(e) => e,
            Ok(_) => panic!("must refuse a db_option on a term product"),
        };
        assert!(err.to_string().contains("not a UL product"), "{err}");
    }

    /// `spec/policy-loans` T-210 (DQ-7): a block holding UL and a whole-life
    /// product that offers loans is refused, naming the block; the same
    /// products in separate blocks load, as does the mix when the
    /// whole-life product offers no loans.
    #[test]
    fn a_block_mixing_ul_and_whole_life_loans_is_refused() {
        let configs = iul_config();
        let registry = synthetic_rate_registry();
        let par = |loan: Option<LoanTerms>| {
            HashMap::from([(
                "PAR".to_string(),
                ParWlProductDecl {
                    template: ParWlTemplate {
                        premium_years: 100,
                        cash_value_factors: vec![0.0, 0.02],
                        minimum_accumulation_rate: 0.03,
                        loan,
                    },
                    valuation_bases: vec![],
                    valuation_rules: vec![],
                },
            )])
        };
        let mut par_row = contract(2, None);
        par_row.product_id = "PAR".to_string();
        par_row.annual_premium = 2_000.0;
        par_row.par_wl = Some(crate::contracts::ParWlInforce {
            election: actuarial_math::policy_month::par_wl::Election {
                cash: 1.0,
                ..Default::default()
            },
            ..Default::default()
        });
        let contracts = [contract(1, None), par_row];
        let known = HashSet::from(["iul_accumulation".to_string(), "PAR".to_string()]);
        let together = BlockComposition::resolve(
            &[rips::engine::BlockComposition {
                id: "mixed".to_string(),
                products: vec!["iul_accumulation".to_string(), "PAR".to_string()],
            }],
            &known,
        )
        .unwrap();
        let apart = BlockComposition::resolve(&[], &known).unwrap();
        let build = |composition: &BlockComposition, loan: Option<LoanTerms>| {
            build_affinity_groups(
                &contracts,
                &configs,
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                &par(loan),
                &registry,
                composition,
            )
        };
        let loans = Some(LoanTerms::new(0.07).unwrap());
        let err = build(&together, loans).err().unwrap();
        assert!(
            err.to_string().contains("block 'mixed'") && err.to_string().contains("PAR"),
            "{err}"
        );
        assert!(build(&apart, loans).is_ok());
        assert!(build(&together, None).is_ok());
    }

    /// `spec/ul-loans` REQ-202, REQ-204: a UL row's loan columns, on the
    /// shipped `iul_accumulation` with and without a `[policy_loan]` section.
    #[test]
    fn a_ul_rows_loan_is_checked_against_its_product() {
        let mut configs = iul_config();
        let registry = synthetic_rate_registry();
        let composition =
            BlockComposition::resolve(&[], &HashSet::from(["iul_accumulation".to_string()]))
                .unwrap();
        let build = |configs: &HashMap<String, ProductConfigFile>, c: Contract| {
            build_affinity_groups(
                &[c],
                configs,
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                &registry,
                &composition,
            )
        };
        let loaned = |balance: f64, accrued: f64| {
            let mut c = contract(7, None);
            c.loan_balance = balance;
            c.loan_accrued_interest = accrued;
            c
        };

        // No [policy_loan]: a loan is refused, naming the policy and product.
        configs.get_mut("iul_accumulation").unwrap().policy_loan = None;
        let err = build(&configs, loaned(1_000.0, 0.0)).err().unwrap();
        assert!(
            err.to_string().contains("policy 7")
                && err.to_string().contains("iul_accumulation")
                && err.to_string().contains("[policy_loan]"),
            "{err}"
        );
        assert!(
            build(&configs, loaned(0.0, 0.0)).is_ok(),
            "no loan, no section needed"
        );

        // With one, and the step that maintains it (REQ-205): the balance and
        // the accrued interest open the loan.
        {
            use flexible_engine::product_config::CycleStepName;
            let steps = configs
                .get_mut("iul_accumulation")
                .unwrap()
                .cycle_steps
                .as_mut()
                .expect("iul_accumulation states its cycle");
            let credit = steps
                .iter()
                .position(|s| matches!(s, CycleStepName::CreditInterest))
                .unwrap();
            steps.insert(credit + 1, CycleStepName::MaintainPolicyLoan);
        }
        configs.get_mut("iul_accumulation").unwrap().policy_loan =
            Some(flexible_engine::product_config::PolicyLoanConfig {
                loan_interest_rate: 0.06,
                loan_credited_rate: 0.04,
                interest_convention: Default::default(),
                preferred_loan_after_year: 0,
                preferred_loan_interest_rate: 0.0,
                preferred_loan_credited_rate: 0.0,
            });
        let groups = build(&configs, loaned(1_000.0, 45.0)).unwrap();
        let cref = &groups[0].contracts[0];
        assert_eq!(
            (cref.loan_balance, cref.loan_accrued_interest),
            (1_000.0, 45.0)
        );

        // Negative values, and the whole-life loan terms, are refused.
        let err = build(&configs, loaned(-1.0, 0.0)).err().unwrap();
        assert!(
            err.to_string().contains("policy 7") && err.to_string().contains("negative"),
            "{err}"
        );
        let mut termed = loaned(1_000.0, 0.0);
        termed.loan_rate = Some(0.05);
        let err = build(&configs, termed).err().unwrap();
        assert!(
            err.to_string().contains("policy 7") && err.to_string().contains("loan_rate"),
            "{err}"
        );
    }

    /// Defect 4 and REQ-201 … REQ-203: every policy of a loan product opens
    /// with a loan state, a new one at zero, so it can borrow; the loaned AV
    /// is the loan capped at the AV. A product without loans opens none.
    #[test]
    fn defect_4_new_business_opens_a_loan_it_can_borrow_on() {
        let cref = |balance: f64, accrued: f64| ContractRef {
            policy_id: 1,
            face_amount: 100_000.0,
            annual_premium: 1_200.0,
            premium_mode: Some(12),
            issue_date: "2026-01-01".to_string(),
            loan_balance: balance,
            loan_accrued_interest: accrued,
            minimum_monthly_premium: None,
            fund_value: 0.0,
            premium_offset: false,
            par_wl: None,
            loan: None,
            fixed_annuity: None,
            va_inforce: None,
            rila_inforce: None,
            inforce: None,
        };
        let mut ul = flexible_engine::UniversalLifeProduct::new("UL", 45, 100_000.0, 1_200.0);
        assert!(
            ul_opening_loan(&cref(0.0, 0.0), &ul, 0.0).is_none(),
            "no loans offered"
        );

        ul.loan_spec = Some(flexible_engine::PolicyLoanSpec {
            loan_interest_rate_monthly: 0.005,
            loan_credited_rate_monthly: 0.003,
            interest_convention: Default::default(),
            preferred_loan_after_year: 0,
            preferred_interest_rate_monthly: 0.0,
            preferred_credited_rate_monthly: 0.0,
        });
        let new = ul_opening_loan(&cref(0.0, 0.0), &ul, 0.0).expect("new business holds one");
        assert_eq!(new.owed(), 0.0);

        let inforce = ul_opening_loan(&cref(1_900.0, 100.0), &ul, 5_000.0).unwrap();
        assert_eq!(
            (inforce.loan_balance, inforce.accrued_interest),
            (1_900.0, 100.0)
        );
        assert_eq!(inforce.loaned_av, 2_000.0);
        let capped = ul_opening_loan(&cref(1_900.0, 100.0), &ul, 1_500.0).unwrap();
        assert_eq!(capped.loaned_av, 1_500.0, "capped at the AV");
    }
}
