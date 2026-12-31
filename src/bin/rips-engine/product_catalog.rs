//! Unified product-family catalog and exhaustive integration hooks (`#628` Track 3B,
//! `spec/alm-extension-boundaries` `REQ-101..104`).

use std::collections::{BTreeMap, HashMap};

use actuarial_math::common::{AssumptionProductFamily, ValuationRuleDecl};
use actuarial_math::fixed::FixedProductTemplate;
use flexible_engine::assumption_disposition::ProductAssumptionCapabilities;
use flexible_engine::product_config::{ProductConfigFile, ValuationBasisConfig};

use crate::affinity::{DeferredAnnuityDecl, FixedProductDecl, IswlProductDecl, ParWlProductDecl};

/// Exhaustive compile-time product-family declaration (`REQ-102`).
#[derive(Debug, Clone)]
pub(crate) enum ProductDeclaration {
    UniversalLife(Box<ProductConfigFile>),
    Fixed(FixedProductDecl),
    DeferredAnnuity(DeferredAnnuityDecl),
    Iswl(IswlProductDecl),
    ParWl(ParWlProductDecl),
}

impl ProductDeclaration {
    pub(crate) fn as_ul(&self) -> Option<&ProductConfigFile> {
        match self {
            Self::UniversalLife(cfg) => Some(cfg),
            Self::Fixed(_) | Self::DeferredAnnuity(_) | Self::Iswl(_) | Self::ParWl(_) => None,
        }
    }

    pub(crate) fn accounting_product_code(&self, product_id: &str) -> Option<String> {
        match self {
            Self::UniversalLife(cfg) => cfg.product.product_code.clone(),
            Self::Fixed(_) | Self::DeferredAnnuity(_) | Self::Iswl(_) | Self::ParWl(_) => {
                Some(product_id.to_string())
            }
        }
    }

    pub(crate) fn valuation_bases(&self) -> &[ValuationBasisConfig] {
        match self {
            Self::UniversalLife(c) => &c.valuation_bases,
            Self::Fixed(d) => &d.valuation_bases,
            Self::DeferredAnnuity(d) => &d.valuation_bases,
            Self::Iswl(d) => &d.valuation_bases,
            Self::ParWl(d) => &d.valuation_bases,
        }
    }

    pub(crate) fn set_valuation_bases(&mut self, bases: Vec<ValuationBasisConfig>) {
        match self {
            Self::UniversalLife(c) => c.valuation_bases = bases,
            Self::Fixed(d) => d.valuation_bases = bases,
            Self::DeferredAnnuity(d) => d.valuation_bases = bases,
            Self::Iswl(d) => d.valuation_bases = bases,
            Self::ParWl(d) => d.valuation_bases = bases,
        }
    }

    pub(crate) fn valuation_rules(&self) -> &[ValuationRuleDecl] {
        match self {
            Self::UniversalLife(c) => &c.valuation_rules,
            Self::Fixed(d) => &d.valuation_rules,
            Self::DeferredAnnuity(d) => &d.valuation_rules,
            Self::Iswl(d) => &d.valuation_rules,
            Self::ParWl(d) => &d.valuation_rules,
        }
    }

    pub(crate) fn default_method_label(&self, basis_name: &str) -> &'static str {
        if basis_name == "best_estimate" {
            return "outer_projection";
        }
        match self {
            Self::UniversalLife(_) => "formula_schedule",
            Self::Fixed(_) => "net_level_premium",
            Self::DeferredAnnuity(_) => "deferred_annuity_projection",
            Self::Iswl(_) => "iswl_crvm",
            Self::ParWl(_) if basis_name == "dividend" => "contribution_dividend",
            Self::ParWl(_) => "par_wl_net_level",
        }
    }

    pub(crate) fn outer_assumption_capabilities(&self) -> ProductAssumptionCapabilities {
        use AssumptionProductFamily as F;
        let mk = |f, idx, loans, wd| {
            let mut c = ProductAssumptionCapabilities::outer_loop(f);
            c.has_indexed_crediting = idx;
            c.offers_policy_loans = loans;
            c.allows_elective_withdrawals = wd;
            c
        };
        match self {
            Self::UniversalLife(c) => mk(
                F::UniversalLife,
                c.indexed_crediting.is_some(),
                false,
                false,
            ),
            Self::Fixed(d) => {
                let l = matches!(
                    d.template,
                    FixedProductTemplate::WholeLife { loan: Some(_), .. }
                );
                mk(F::Fixed, false, l, false)
            }
            Self::DeferredAnnuity(d) => mk(
                F::DeferredAnnuity,
                false,
                false,
                d.template.as_variable().is_some(),
            ),
            Self::Iswl(d) => mk(F::Iswl, false, d.template.loan.is_some(), false),
            Self::ParWl(d) => mk(F::ParWl, false, d.template.loan.is_some(), false),
        }
    }

    pub(crate) fn non_ul_audited_reserve_bases(&self) -> &'static [&'static str] {
        match self {
            Self::UniversalLife(_) | Self::DeferredAnnuity(_) => &[],
            Self::Fixed(_) | Self::Iswl(_) => &["statutory"],
            Self::ParWl(_) => &["statutory", "guaranteed", "valuation", "dividend"],
        }
    }

    pub(crate) fn db_contract_kind(&self) -> Option<&'static str> {
        match self {
            Self::Iswl(_) => Some("iswl"),
            Self::ParWl(_) => Some("par_wl"),
            Self::DeferredAnnuity(d) if d.template.as_fixed().is_some() => Some("fixed_annuity"),
            Self::UniversalLife(_) | Self::Fixed(_) | Self::DeferredAnnuity(_) => None,
        }
    }
}

/// Deterministic run-scoped product catalog across all 5 product families (`REQ-101`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ProductCatalog {
    pub declarations: BTreeMap<String, ProductDeclaration>,
    pub effective_ul_configs: HashMap<String, ProductConfigFile>,
    pub cohort_ul_configs: HashMap<String, ProductConfigFile>,
    pub cohort_non_ul_bases: HashMap<String, Vec<ValuationBasisConfig>>,
}

impl ProductCatalog {
    pub(crate) fn insert_unique(
        &mut self,
        pid: String,
        decl: ProductDeclaration,
    ) -> anyhow::Result<()> {
        if self.declarations.contains_key(&pid) {
            anyhow::bail!("duplicate product_id '{pid}' in ProductCatalog");
        }
        if let ProductDeclaration::UniversalLife(ref cfg) = decl {
            self.effective_ul_configs
                .insert(pid.clone(), (**cfg).clone());
        }
        self.declarations.insert(pid, decl);
        Ok(())
    }

    pub(crate) fn bases_for_key(&self, pid: &str, vkey: &str) -> &[ValuationBasisConfig] {
        if let Some(b) = self.cohort_non_ul_bases.get(vkey) {
            return b.as_slice();
        }
        if let Some(c) = self.effective_ul_configs.get(vkey) {
            return c.valuation_bases.as_slice();
        }
        self.declarations
            .get(pid)
            .map_or(&[], ProductDeclaration::valuation_bases)
    }

    pub(crate) fn phase_summary(&self) -> String {
        let (mut fixed, mut ann, mut iswl, mut par) = (0usize, 0usize, 0usize, 0usize);
        for d in self.declarations.values() {
            match d {
                ProductDeclaration::UniversalLife(_) => {}
                ProductDeclaration::Fixed(_) => fixed += 1,
                ProductDeclaration::DeferredAnnuity(_) => ann += 1,
                ProductDeclaration::Iswl(_) => iswl += 1,
                ProductDeclaration::ParWl(_) => par += 1,
            }
        }
        let mut parts = vec![format!("{fixed} fixed")];
        for (n, s) in [(ann, "deferred annuity"), (iswl, "ISWL"), (par, "par WL")] {
            if n > 0 {
                parts.push(format!("{n} {s}"));
            }
        }
        format!(
            "Loaded {} product configs ({})",
            self.declarations.len(),
            parts.join(", ")
        )
    }

    #[cfg(test)]
    pub(crate) fn try_from_maps(
        ul: &HashMap<String, ProductConfigFile>,
        fixed: &HashMap<String, FixedProductDecl>,
        ann: &HashMap<String, DeferredAnnuityDecl>,
        iswl: &HashMap<String, IswlProductDecl>,
        par: &HashMap<String, ParWlProductDecl>,
    ) -> anyhow::Result<Self> {
        let mut cat = Self::default();
        macro_rules! ins {
            ($m:expr, $w:expr) => {
                for (k, v) in $m {
                    cat.insert_unique(k.clone(), $w(v.clone()))?;
                }
            };
        }
        ins!(ul, |v| ProductDeclaration::UniversalLife(Box::new(v)));
        ins!(fixed, ProductDeclaration::Fixed);
        ins!(ann, ProductDeclaration::DeferredAnnuity);
        ins!(iswl, ProductDeclaration::Iswl);
        ins!(par, ProductDeclaration::ParWl);
        Ok(cat)
    }
}

#[cfg(test)]
mod tests {
    use actuarial_math::common::RateTableRegistry;
    use actuarial_math::policy_month::par_wl::Election;
    use chrono::NaiveDate;
    use insurance_core::alm::{BlockProduct, ContractState};
    use rips::engine::RunConfig;

    use crate::affinity::{BlockComposition, build_affinity_groups_with_cohorts, opening_contract};
    use crate::alm_setup::load_run_products;
    use crate::contracts::{ParWlInforce, load_contracts};

    #[test]
    fn duplicate_product_id_and_family_hooks_are_enforced_exhaustively() {
        let fixture = tempfile::tempdir().unwrap();
        let cfg_dir = fixture.path().join("config");
        let data_buf = fixture.path().join("data");
        let prod_dir = data_buf.join("products");
        let meth_dir = data_buf.join("valuation-methods");
        for d in [&cfg_dir, &prod_dir, &meth_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::copy(
            "data/valuation-methods/library.toml",
            meth_dir.join("library.toml"),
        )
        .unwrap();
        std::fs::write(
            prod_dir.join("ul_standard.toml"),
            r#"
corridor_factors_table = "corridor_factors"
[product]
product_id = "UL_Synthetic_Standard"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04
[constraints]
issue_age = [20, 80]
face_amount = [25_000.0, 5_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12
[[charges]]
name = "policy_fee"
amount = 60.0
frequency = "Annual"
basis = "Flat"
[[rate_table_mappings]]
role = "coi"
table = "coi"
"#,
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join("product_mappings.toml"),
            r#"
[defaults]
[products.TERM_20]
kind = "term_life"
inforce_types = ["TermLife"]
[products.TERM_20.params]
term_years = 20
[products.TERM_20.accounts]
cash = "00110100"
[products.MYGA_US_S]
kind = "fixed_annuity"
inforce_types = ["FixedAnnuity"]
[products.MYGA_US_S.params]
declared_rate = 0.0445
gmir = 0.0025
guarantee_years = 5
nonforfeiture_rate = 0.028
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05]
free_withdrawal_pct = 0.10
[products.MYGA_US_S.accounts]
cash = "00110100"
[products.PAR_WL_DEMO]
kind = "par_wl"
inforce_types = []
[products.PAR_WL_DEMO.params]
premium_years = 100
cash_value_factors = [0.0, 0.025, 0.05]
minimum_accumulation_rate = 0.03
[products.PAR_WL_DEMO.accounts]
cash = "00110100"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "best_estimate"
assumption_set = "starter_ul_best_estimate"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "statutory"
assumption_set = "starter_fixed_statutory"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "guaranteed"
assumption_set = "starter_fixed_statutory"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "valuation"
assumption_set = "starter_fixed_statutory"
[[products.PAR_WL_DEMO.valuation_bases]]
name = "dividend"
assumption_set = "starter_ul_best_estimate"
[products.UL_BASIC]
kind = "universal_life"
inforce_types = ["UniversalLife"]
[products.UL_BASIC.accounts]
cash = "00110100"
"#,
        )
        .unwrap();
        let data = data_buf.as_path();
        let lib = flexible_engine::valuation_method::load_method_library_for(data).unwrap();
        let base_cfg = RunConfig {
            projection_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            products: vec![
                "ul_standard".into(),
                "TERM_20".into(),
                "MYGA_US_S".into(),
                "PAR_WL_DEMO".into(),
            ],
            ..Default::default()
        };
        let mut cat = load_run_products(&base_cfg, &[], data, &lib).unwrap();
        let keys: Vec<&str> = cat.declarations.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec!["MYGA_US_S", "PAR_WL_DEMO", "TERM_20", "ul_standard"]
        );
        assert!(
            cat.insert_unique("TERM_20".into(), cat.declarations["TERM_20"].clone())
                .is_err()
        );
        assert_eq!(
            cat.declarations["TERM_20"].default_method_label("statutory"),
            "net_level_premium"
        );
        assert_eq!(
            cat.declarations["PAR_WL_DEMO"].default_method_label("dividend"),
            "contribution_dividend"
        );
        assert_eq!(
            cat.declarations["MYGA_US_S"].db_contract_kind(),
            Some("fixed_annuity")
        );
        assert_eq!(
            cat.declarations["ul_standard"].accounting_product_code("ul_standard"),
            Some("UL_BASIC".into())
        );

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("products")).unwrap();
        std::fs::copy(
            data.join("products/ul_standard.toml"),
            tmp.path().join("products/DUP.toml"),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("m.toml"),
            "[defaults]\n[products.DUP]\nkind = \"term_life\"\ninforce_types = []\n\
             [products.DUP.params]\nterm_years = 10\n[products.DUP.accounts]\ncash = \"00110100\"\n",
        )
        .unwrap();
        let dup_cfg = RunConfig {
            products: vec!["DUP".into()],
            product_mappings: Some("m.toml".into()),
            ..base_cfg
        };
        let err = load_run_products(&dup_cfg, &[], tmp.path(), &lib).unwrap_err();
        assert!(err.to_string().contains("duplicate product_id 'DUP'"));

        let csv = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            csv.path(),
            "policy_id,product_id,gender,risk_class,issue_age,face_amount,annual_premium,issue_date\n\
             42,PAR_WL_DEMO,M,NS,40,100000,1500,2026-01-01\n\
             43,MYGA_US_S,M,NS,40,100000,1500,2026-01-01\n",
        )
        .unwrap();
        let mut rows = load_contracts(csv.path()).unwrap();
        assert!(cat.validate_contract_columns(&rows[0]).is_err());
        let election = Election {
            cash: 1.0,
            ..Default::default()
        };
        rows[0].par_wl = Some(ParWlInforce {
            election,
            ..Default::default()
        });
        assert!(cat.validate_contract_columns(&rows[0]).is_ok());

        let comp =
            BlockComposition::resolve(&[], &["PAR_WL_DEMO".into(), "MYGA_US_S".into()].into())
                .unwrap();
        let groups =
            build_affinity_groups_with_cohorts(&rows, &cat, &RateTableRegistry::new(), &comp, None)
                .unwrap();
        let cref = &groups[0].contracts[0];
        let ul = BlockProduct::UniversalLife(flexible_engine::UniversalLifeProduct::new(
            "UL", 40, 100_000.0, 1_500.0,
        ));
        let myga = groups
            .iter()
            .find(|g| g.key.product_id == "MYGA_US_S")
            .unwrap();
        assert_eq!(opening_contract(&ul, cref), ContractState::None);
        assert_eq!(opening_contract(&myga.product, cref), ContractState::None);
    }
}
