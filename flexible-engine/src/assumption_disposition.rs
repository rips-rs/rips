//! Contextual assumption disposition and pre-march table/curve coverage resolver
//! (`spec/assumption-disposition/`, `#628` Track 2B, `#635` ASM-01..03).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use actuarial_math::common::{
    AssumptionBasisRole, AssumptionDisposition, AssumptionPrecedenceTier, AssumptionProductFamily,
    AssumptionScenarioScope, AssumptionValueRef, EffectiveAssumptionRecord, RateTableRegistry,
    TableCoverageAudit, TableCoverageStatus,
};
use actuarial_math::interest::{DiscountSource, SpotCurve};
use chrono::NaiveDate;

use crate::assumption_bundle::{AssumptionBundle, InflationMode, PremiumFundingPattern};
use crate::discount_spec::DiscountSpec;
use crate::earned_rate_spec::EarnedRateSpec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductAssumptionCapabilities {
    pub family: AssumptionProductFamily,
    pub basis_role: AssumptionBasisRole,
    pub has_indexed_crediting: bool,
    pub offers_policy_loans: bool,
    pub allows_elective_withdrawals: bool,
    pub is_formula_only_reserve: bool,
    pub requires_earned_rate: bool,
    pub company_expense_included: bool,
    pub is_par_dividend_basis: bool,
    pub is_guaranteed_floor_projection: bool,
}

impl ProductAssumptionCapabilities {
    pub fn outer_loop(family: AssumptionProductFamily) -> Self {
        Self {
            family,
            basis_role: AssumptionBasisRole::OuterLoop,
            has_indexed_crediting: false,
            offers_policy_loans: false,
            allows_elective_withdrawals: family == AssumptionProductFamily::DeferredAnnuity,
            is_formula_only_reserve: false,
            requires_earned_rate: true,
            company_expense_included: true,
            is_par_dividend_basis: false,
            is_guaranteed_floor_projection: false,
        }
    }

    pub fn valuation_basis(family: AssumptionProductFamily, basis: impl Into<String>) -> Self {
        Self {
            basis_role: AssumptionBasisRole::ValuationBasis(basis.into()),
            requires_earned_rate: false,
            ..Self::outer_loop(family)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AssumptionOverlayContext {
    pub credited_rate_override: Option<f64>,
    pub explicit_credited_rate_strategy: Option<String>,
    pub default_credited_rate_strategy: Option<String>,
    pub mortality_multiplier: Option<f64>,
    pub lapse_scale: Option<f64>,
    pub uses_outer_scenario_equity: bool,
    pub projection_lapse_prevention: Option<bool>,
    pub projection_premium_strategy: Option<String>,
    pub projection_withdrawal_rate: Option<f64>,
    pub projection_loan_utilization_rate: Option<f64>,
}

pub struct BundleResolutionInput<'a> {
    pub product_id: &'a str,
    pub block_ids: &'a [String],
    pub effective_date: NaiveDate,
    pub bundle: &'a AssumptionBundle,
    pub bundle_hash: Option<&'a str>,
    pub bundle_tier: AssumptionPrecedenceTier,
    pub capabilities: &'a ProductAssumptionCapabilities,
    pub overlays: &'a AssumptionOverlayContext,
}

fn units_for(key: &str) -> &'static str {
    match key {
        "discount" | "earned_rate" | "inflation" => "annual_rate",
        "mortality" => "annual_qx_table",
        "behavior.lapse.base" => "annual_lapse_table",
        "behavior.lapse.shock" => "multiplier",
        "behavior.lapse.dynamic" => "formula",
        "expenses" | "commissions" => "currency_usd",
        "dividend" => "annual_rate_spread",
        "index_returns" => "index_return_series",
        k if k.ends_with("utilization") || k.ends_with("_rate") => "proportion_0_to_1",
        k if k.contains("lapse_prevention") => "boolean",
        _ => "spec",
    }
}

struct Ledger<'a> {
    inp: &'a BundleResolutionInput<'a>,
    date: String,
    out: Vec<EffectiveAssumptionRecord>,
}

impl<'a> Ledger<'a> {
    fn new(inp: &'a BundleResolutionInput<'a>) -> Self {
        Self {
            inp,
            date: inp.effective_date.to_string(),
            out: Vec::new(),
        }
    }

    fn vref(src: String, val: String, hash: Option<&str>, key: &str) -> AssumptionValueRef {
        AssumptionValueRef {
            source: src,
            value_or_ref: val,
            version_or_hash: hash.map(str::to_string),
            units: units_for(key).into(),
        }
    }

    fn bref(&self, key: &str, val: impl Into<String>) -> AssumptionValueRef {
        Self::vref(
            format!("bundle:{}#{key}", self.inp.bundle.bundle_id),
            val.into(),
            self.inp.bundle_hash,
            key,
        )
    }

    fn push(
        &mut self,
        key: &str,
        req: Option<AssumptionValueRef>,
        eff: AssumptionValueRef,
        tier: AssumptionPrecedenceTier,
        disp: AssumptionDisposition,
        note: Option<String>,
    ) -> &mut Self {
        let winning_source = eff.source.clone();
        self.out.push(EffectiveAssumptionRecord {
            product_id: self.inp.product_id.into(),
            block_ids: self.inp.block_ids.to_vec(),
            basis_role: self.inp.capabilities.basis_role.clone(),
            effective_date: self.date.clone(),
            scenario_scope: AssumptionScenarioScope::Deterministic,
            input_key: key.into(),
            requested: req,
            effective: eff,
            precedence_tier: tier,
            winning_source,
            disposition: disp,
            explanation: note,
        });
        self
    }

    fn path(&mut self, is_path: bool) {
        if is_path && let Some(last) = self.out.last_mut() {
            last.scenario_scope = AssumptionScenarioScope::PerScenarioPath;
        }
    }

    fn app(&mut self, key: &str, val: impl Into<String>) -> &mut Self {
        let r = self.bref(key, val);
        self.push(
            key,
            Some(r.clone()),
            r,
            self.inp.bundle_tier,
            AssumptionDisposition::Applied,
            None,
        )
    }

    fn app_sys(
        &mut self,
        key: &str,
        src: &str,
        val: impl Into<String>,
        tier: AssumptionPrecedenceTier,
    ) -> &mut Self {
        let r = Self::vref(src.into(), val.into(), None, key);
        self.push(
            key,
            Some(r.clone()),
            r,
            tier,
            AssumptionDisposition::Applied,
            None,
        )
    }

    fn ovr(
        &mut self,
        key: &str,
        req: impl Into<String>,
        src: &str,
        eff: impl Into<String>,
        tier: AssumptionPrecedenceTier,
    ) -> &mut Self {
        let (r, ev) = (self.bref(key, req), eff.into());
        let note = format!(
            "requested {} ({}) overridden by {src} ({ev})",
            r.source, r.value_or_ref
        );
        self.push(
            key,
            Some(r),
            Self::vref(src.into(), ev, None, key),
            tier,
            AssumptionDisposition::Overridden,
            Some(note),
        )
    }

    fn inapp(&mut self, key: &str, req: impl Into<String>, note: &str) -> &mut Self {
        let r = self.bref(key, req);
        self.push(
            key,
            Some(r),
            Self::vref("contextual_capability".into(), "unused".into(), None, key),
            self.inp.bundle_tier,
            AssumptionDisposition::Inapplicable,
            Some(note.into()),
        )
    }

    fn unsup(&mut self, key: &str, req: impl Into<String>, note: &str) -> &mut Self {
        let r = self.bref(key, req);
        self.push(
            key,
            Some(r),
            Self::vref("engine#unimplemented".into(), "ignored".into(), None, key),
            self.inp.bundle_tier,
            AssumptionDisposition::Unsupported,
            Some(note.into()),
        )
    }

    fn def(&mut self, key: &str, val: &str, tier: AssumptionPrecedenceTier) -> &mut Self {
        let src = format!("default#{key}");
        let note = format!("omitted — default {val} applied from {src}");
        self.push(
            key,
            None,
            Self::vref(src, val.into(), None, key),
            tier,
            AssumptionDisposition::Defaulted,
            Some(note),
        )
    }
}

pub fn resolve_bundle_dispositions(
    input: &BundleResolutionInput<'_>,
) -> Result<Vec<EffectiveAssumptionRecord>, String> {
    use AssumptionPrecedenceTier::{
        EngineDefault as EngDef, OuterScenarioPath as ScenTier,
        ProductContractualTerm as ContractTier, ProjectionAssumptionsOverlay as ProjTier,
        RunConfigOverride as RunTier,
    };

    let (caps, ov, bundle) = (input.capabilities, input.overlays, input.bundle);
    let is_outer = matches!(caps.basis_role, AssumptionBasisRole::OuterLoop);
    if is_outer
        && ov.credited_rate_override.is_some()
        && ov.explicit_credited_rate_strategy.is_some()
    {
        return Err(format!(
            "product '{}': conflicting RunConfig credited-rate overrides",
            input.product_id
        ));
    }

    let mut lb = Ledger::new(input);
    let d_path = matches!(
        bundle.discount,
        DiscountSpec::DeriveFromYield { .. }
            | DiscountSpec::ScenarioBlend { .. }
            | DiscountSpec::ScenarioComposite { .. }
            | DiscountSpec::ModulatedPath { .. }
            | DiscountSpec::NamedComposite { .. }
    );
    let dl = bundle.discount.mode_label();
    if is_outer {
        if let Some(cr) = ov.credited_rate_override {
            lb.ovr(
                "discount",
                dl,
                "run_config#credited_rate_override",
                format!("{cr}"),
                RunTier,
            )
            .path(d_path);
            lb.app_sys(
                "credited_rate_control",
                "run_config#credited_rate_override",
                format!("{cr}"),
                RunTier,
            );
        } else if let Some(st) = &ov.explicit_credited_rate_strategy {
            let src = format!("run_config#credited_rate_strategies.{}", input.product_id);
            lb.ovr("discount", dl, &src, st.clone(), RunTier)
                .path(d_path);
            lb.app_sys("credited_rate_control", &src, st.clone(), RunTier)
                .path(true);
        } else {
            lb.app("discount", dl).path(d_path);
            let ds = ov
                .default_credited_rate_strategy
                .as_deref()
                .unwrap_or("prior_month_earned");
            lb.def("credited_rate_control", ds, EngDef).path(true);
        }
    } else {
        lb.app("discount", dl).path(d_path);
    }

    if let Some(er) = &bundle.earned_rate {
        let ep = matches!(
            er,
            EarnedRateSpec::Naer { .. } | EarnedRateSpec::ScenarioBlend { .. }
        );
        if caps.requires_earned_rate {
            lb.app("earned_rate", er.mode_label()).path(ep);
        } else {
            lb.inapp(
                "earned_rate",
                er.mode_label(),
                "recipe does not consume [earned_rate]",
            )
            .path(ep);
        }
    } else if caps.requires_earned_rate {
        lb.def("earned_rate", "from_assets", EngDef).path(true);
    }

    let mut mv = bundle.mortality.table.clone();
    if !bundle.mortality.adjustments.is_empty() {
        mv.push_str(&format!(" (+{} adj)", bundle.mortality.adjustments.len()));
    }
    if let Some(imp) = &bundle.mortality.improvement {
        mv.push_str(&format!(" [imp:{}/{}]", imp.scale, imp.base_year));
    }
    if bundle
        .mortality
        .x_factor
        .as_ref()
        .and_then(|x| x.to_adjustment_config())
        .is_some()
    {
        mv.push_str(" [x_factor]");
    }
    if let Some(m) = ov.mortality_multiplier
        && is_outer
        && (m - 1.0).abs() > f64::EPSILON
    {
        lb.ovr(
            "mortality",
            mv.clone(),
            "run_config#mortality_multiplier",
            format!("{mv} × {m}"),
            RunTier,
        );
    } else {
        lb.app("mortality", mv);
    }

    if let Some(b) = &bundle.behavior.lapse.base {
        let mut lv = b.table.clone();
        if !b.adjustments.is_empty() {
            lv.push_str(&format!(" (+{} adj)", b.adjustments.len()));
        }
        if caps.is_formula_only_reserve {
            lb.inapp(
                "behavior.lapse.base",
                lv,
                "formula-only reserve excludes voluntary lapse",
            );
        } else if let Some(s) = ov.lapse_scale
            && is_outer
            && (s - 1.0).abs() > f64::EPSILON
        {
            lb.ovr(
                "behavior.lapse.base",
                lv.clone(),
                "run_config#lapse_scale",
                format!("{lv} × {s}"),
                RunTier,
            );
        } else {
            lb.app("behavior.lapse.base", lv);
        }
    } else if !caps.is_formula_only_reserve {
        lb.def("behavior.lapse.base", "0.0", EngDef);
    }
    if let Some(s) = &bundle.behavior.lapse.shock {
        lb.unsup(
            "behavior.lapse.shock",
            format!("yr={}×{}", s.policy_year, s.multiplier),
            "lapse shock is unimplemented",
        );
    }
    if let Some(d) = &bundle.behavior.lapse.dynamic {
        lb.unsup(
            "behavior.lapse.dynamic",
            format!("{}:{}", d.kind, d.formula),
            "dynamic lapse formula is unimplemented",
        )
        .path(true);
    }

    if let Some(pf) = &bundle.behavior.premium_funding {
        if !matches!(pf.pattern, PremiumFundingPattern::Scheduled) || pf.persistency.is_some() {
            let pt = pf.persistency.as_ref().map_or("none", |p| p.table.as_str());
            lb.unsup(
                "behavior.premium_funding",
                format!("{:?}/{pt}", pf.pattern),
                "bundle premium_funding is schema-only",
            );
        }
        if pf.lapse_prevention_top_up {
            lb.unsup(
                "behavior.premium_funding.lapse_prevention_top_up",
                "true",
                "bundle lapse_prevention_top_up is unread",
            );
        }
    }
    if is_outer && caps.family == AssumptionProductFamily::UniversalLife {
        if let Some(lp) = ov.projection_lapse_prevention {
            lb.app_sys(
                "projection_assumptions.lapse_prevention",
                "projection_assumptions#lapse_prevention",
                format!("{lp}"),
                ProjTier,
            );
        }
        if let Some(ps) = &ov.projection_premium_strategy {
            lb.app_sys(
                "projection_assumptions.premium_strategy",
                "projection_assumptions#premium_strategy",
                ps.clone(),
                ProjTier,
            );
        }
        if let Some(wr) = ov.projection_withdrawal_rate {
            lb.app_sys(
                "projection_assumptions.withdrawal_rate",
                "projection_assumptions#withdrawal_rate",
                format!("{wr}"),
                ProjTier,
            );
        }
        if let Some(lr) = ov.projection_loan_utilization_rate {
            lb.app_sys(
                "projection_assumptions.loan_utilization_rate",
                "projection_assumptions#loan_utilization_rate",
                format!("{lr}"),
                ProjTier,
            );
        }
    }

    if let Some(w) = &bundle.behavior.withdrawals {
        if caps.allows_elective_withdrawals && !caps.is_formula_only_reserve {
            lb.app(
                "behavior.withdrawals.utilization",
                format!("{}", w.utilization),
            );
        } else {
            lb.inapp(
                "behavior.withdrawals.utilization",
                format!("{}", w.utilization),
                "deferred annuities only",
            );
        }
        if let Some(a) = &w.amount {
            lb.unsup(
                "behavior.withdrawals.amount",
                format!("{:?}({})", a.kind, a.value),
                "withdrawals.amount is unread",
            );
        }
        if let Some(age) = w.start_age {
            lb.unsup(
                "behavior.withdrawals.start_age",
                format!("{age}"),
                "withdrawals.start_age is unread",
            );
        }
    } else if caps.allows_elective_withdrawals && !caps.is_formula_only_reserve {
        lb.def("behavior.withdrawals.utilization", "0.0", EngDef);
    }

    if let Some(l) = &bundle.behavior.loans {
        if caps.offers_policy_loans && !caps.is_formula_only_reserve {
            lb.app("behavior.loans.utilization", format!("{}", l.utilization));
        } else {
            lb.inapp(
                "behavior.loans.utilization",
                format!("{}", l.utilization),
                "loan-enabled whole-life only",
            );
        }
        if let Some(sz) = &l.sizing {
            lb.unsup(
                "behavior.loans.sizing",
                format!("{:?}({})", sz.kind, sz.value),
                "loans.sizing is unread",
            );
        }
        if let Some(rep) = l.repayment {
            lb.unsup(
                "behavior.loans.repayment",
                format!("{rep:?}"),
                "loans.repayment is unread",
            );
        }
    } else if caps.offers_policy_loans && !caps.is_formula_only_reserve {
        lb.def("behavior.loans.utilization", "0.0", EngDef);
    }

    let has_exp = !bundle.expenses.categories.is_empty();
    let exp_app = has_exp && !caps.is_formula_only_reserve && caps.company_expense_included;
    if has_exp {
        let ev = format!("{} categories", bundle.expenses.categories.len());
        if caps.is_formula_only_reserve {
            lb.inapp(
                "expenses",
                ev,
                "formula-only reserve uses prescribed allowance",
            );
        } else if !caps.company_expense_included {
            lb.ovr(
                "expenses",
                ev,
                "valuation_recipe#company_expense",
                "exclude",
                ContractTier,
            );
        } else {
            lb.app("expenses", ev);
        }
    } else if !caps.is_formula_only_reserve && caps.company_expense_included {
        lb.def("expenses", "0.00", EngDef);
    }

    let inf_path = matches!(bundle.inflation.mode, InflationMode::Scenario);
    let inf_v = format!(
        "{:?}({:?}/{:?})",
        bundle.inflation.mode, bundle.inflation.rate, bundle.inflation.real_rate
    );
    if exp_app {
        lb.app("inflation", inf_v).path(inf_path);
    } else {
        lb.inapp(
            "inflation",
            inf_v,
            "no active expense categories to inflate",
        )
        .path(inf_path);
    }

    if !bundle.commissions.categories.is_empty() {
        let cv = format!("{} categories", bundle.commissions.categories.len());
        if is_outer {
            lb.app("commissions", cv);
        } else {
            lb.inapp("commissions", cv, "outer-loop projections only");
        }
    } else if is_outer {
        lb.def("commissions", "0.00", EngDef);
    }

    if let Some(d) = &bundle.dividend {
        let dv = format!("{}/{}", d.interest_spread, d.accumulation_spread);
        if caps.is_par_dividend_basis {
            lb.app("dividend", dv);
        } else {
            lb.inapp("dividend", dv, "par WL dividend basis only");
        }
    }

    if let Some(cr) = &bundle.credited_rate {
        lb.unsup(
            "credited_rate",
            format!("{:?}", cr.strategy),
            "bundle [credited_rate] is schema-only",
        );
    }

    let iul_cur = caps.family == AssumptionProductFamily::UniversalLife
        && caps.has_indexed_crediting
        && !caps.is_guaranteed_floor_projection;
    if !bundle.index_returns.is_empty() {
        let names = bundle
            .index_returns
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        if iul_cur {
            if ov.uses_outer_scenario_equity {
                lb.ovr(
                    "index_returns",
                    names,
                    "outer_scenario_path#equity",
                    "scenario_equity",
                    ScenTier,
                )
                .path(true);
            } else {
                lb.app("index_returns", names);
            }
        } else {
            lb.inapp("index_returns", names, "IUL Current basis only");
        }
    } else if iul_cur && !ov.uses_outer_scenario_equity {
        lb.def("index_returns", "guaranteed_floor", ContractTier);
    }

    Ok(lb.out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CohortCellBounds {
    pub characteristics: BTreeMap<String, String>,
    pub issue_age: u32,
    pub min_policy_year: u32,
    pub max_policy_year: u32,
    pub min_calendar_year: Option<u32>,
    pub max_calendar_year: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CohortCoverageBounds {
    pub lookup_dates: Vec<NaiveDate>,
    pub cells: Vec<CohortCellBounds>,
    pub discount_horizon_months: u32,
}

pub struct TableCoverageInput<'a> {
    pub product_id: &'a str,
    pub capabilities: &'a ProductAssumptionCapabilities,
    pub bundle: &'a AssumptionBundle,
    pub rate_tables: &'a RateTableRegistry,
    pub table_hashes: &'a BTreeMap<String, String>,
    pub preloaded_spot_curve: Option<&'a SpotCurve>,
    pub cohort: &'a CohortCoverageBounds,
}

impl TableCoverageInput<'_> {
    fn build(
        &self,
        key: &str,
        id: &str,
        req: String,
        avail: String,
        res: Result<TableCoverageStatus, String>,
    ) -> TableCoverageAudit {
        let table_hash = self.table_hashes.get(id).cloned().or_else(|| {
            self.table_hashes
                .iter()
                .find(|(k, _)| k.ends_with(&format!("/{id}.csv")) || k.contains(&format!("/{id}/")))
                .map(|(_, v)| v.clone())
        });
        let coverage = res.unwrap_or_else(|detail| TableCoverageStatus::CoverageGap { detail });
        TableCoverageAudit {
            product_id: self.product_id.into(),
            basis_role: self.capabilities.basis_role.clone(),
            input_key: key.into(),
            table_or_curve_id: id.into(),
            table_hash,
            required_domain: req,
            available_domain: avail,
            coverage,
        }
    }
}

const MORTALITY_OMEGA_AGE: u32 = 120;

pub fn audit_bundle_table_coverage(inp: &TableCoverageInput<'_>) -> Vec<TableCoverageAudit> {
    let mut out = Vec::new();
    let (bundle, caps, cohort) = (inp.bundle, inp.capabilities, inp.cohort);

    if !cohort.lookup_dates.is_empty() {
        let (d0, d1) = (
            *cohort.lookup_dates.iter().min().unwrap(),
            *cohort.lookup_dates.iter().max().unwrap(),
        );
        let avail = bundle.effective_end.map_or_else(
            || format!("{}..=open", bundle.effective_start),
            |e| format!("{}..={e}", bundle.effective_start),
        );
        let bad: Vec<String> = cohort
            .lookup_dates
            .iter()
            .filter(|&&d| !bundle.covers(d))
            .map(NaiveDate::to_string)
            .collect();
        let res = if bad.is_empty() {
            Ok(TableCoverageStatus::ExactCoverage)
        } else {
            Err(format!("window ({avail}) excludes: {}", bad.join(", ")))
        };
        out.push(inp.build(
            "bundle_effective_window",
            &bundle.bundle_id,
            format!("{d0}..={d1}"),
            avail,
            res,
        ));
    }
    if !cohort.cells.is_empty() {
        out.push(audit_mortality(inp));
        if let Some(imp) = &bundle.mortality.improvement {
            out.push(audit_improvement(inp, imp));
        }
    }
    if let Some(b) = &bundle.behavior.lapse.base
        && !caps.is_formula_only_reserve
        && !cohort.cells.is_empty()
    {
        out.push(audit_lapse(inp, &b.table));
    }
    let inline = match bundle.discount.as_constant_discount_source() {
        Some(DiscountSource::Curve(c)) => Some(c),
        _ => None,
    };
    if let Some(c) = inp.preloaded_spot_curve.or(inline.as_ref())
        && cohort.discount_horizon_months > 0
    {
        out.push(audit_curve(inp, c));
    }
    out
}

fn audit_mortality(inp: &TableCoverageInput<'_>) -> TableCoverageAudit {
    let tid = &inp.bundle.mortality.table;
    let min_ia = inp.cohort.cells.iter().map(|c| c.issue_age).min().unwrap();
    let max_ia = inp.cohort.cells.iter().map(|c| c.issue_age).max().unwrap();
    let max_att = inp
        .cohort
        .cells
        .iter()
        .map(|c| c.issue_age + c.max_policy_year.saturating_sub(1))
        .max()
        .unwrap();
    let req = format!("issue_age {min_ia}..={max_ia}, attained_age ..={max_att}");
    let mut avail = BTreeSet::new();
    let res = (|| -> Result<TableCoverageStatus, String> {
        inp.rate_tables
            .get_set(tid)
            .ok_or_else(|| format!("mortality table '{tid}' not found"))?;
        let mut clamp = None;
        for cell in &inp.cohort.cells {
            let chars: HashMap<_, _> = cell
                .characteristics
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let rt = inp
                .rate_tables
                .resolve_with_characteristics(tid, &chars)
                .map_err(|e| e.to_string())?;
            let dims = rt.dimensions();
            if dims.len() != 2 {
                return Err(format!("expected 2 dimensions, got {}", dims.len()));
            }
            let (ad, dd) = (&dims[0], &dims[1]);
            avail.insert(format!(
                "issue_age {}..={}, duration {}..={}",
                ad.min, ad.max, dd.min, dd.max
            ));
            if let Some(bad) = rt
                .rates()
                .iter()
                .copied()
                .find(|r| !r.is_finite() || !(0.0..=1.0).contains(r))
            {
                return Err(format!("rate {bad} outside [0.0, 1.0]"));
            }
            if cell.issue_age < ad.min || cell.issue_age > ad.max || cell.min_policy_year < dd.min {
                return Err(format!(
                    "issue_age {} / min_py {} out of bounds",
                    cell.issue_age, cell.min_policy_year
                ));
            }
            let (last_dur, tq) = (dd.min..=dd.max)
                .rev()
                .find_map(|d| {
                    rt.get(&[cell.issue_age, d])
                        .filter(|&r| r > 0.0)
                        .map(|r| (d, r))
                })
                .ok_or_else(|| format!("no positive rates for issue_age {}", cell.issue_age))?;
            let (st_att, rq_att) = (
                cell.issue_age + last_dur - 1,
                cell.issue_age + cell.max_policy_year.saturating_sub(1),
            );
            if cell.max_policy_year > last_dur || rq_att > MORTALITY_OMEGA_AGE {
                if st_att >= MORTALITY_OMEGA_AGE || (tq - 1.0).abs() <= 1e-12 {
                    clamp = Some(TableCoverageStatus::ApprovedTailClamp {
                        axis: "attained_age".into(),
                        table_max: i64::from(st_att.min(MORTALITY_OMEGA_AGE)),
                        required_max: i64::from(rq_att),
                        rule: "omega_age_120_five_year_linear_grade_to_certainty".into(),
                    });
                } else {
                    return Err(format!(
                        "table '{tid}' for issue_age {} stops at age {st_att} (q={tq}) < required age {rq_att}",
                        cell.issue_age
                    ));
                }
            }
        }
        Ok(clamp.unwrap_or(TableCoverageStatus::ExactCoverage))
    })();
    let av = if avail.is_empty() {
        "missing".into()
    } else {
        avail.into_iter().collect::<Vec<_>>().join("; ")
    };
    inp.build("mortality", tid, req, av, res)
}

fn audit_improvement(
    inp: &TableCoverageInput<'_>,
    imp: &crate::valuation_assumptions::ImprovementConfig,
) -> TableCoverageAudit {
    let sid = &imp.scale;
    let min_att = inp.cohort.cells.iter().map(|c| c.issue_age).min().unwrap();
    let max_att = inp
        .cohort
        .cells
        .iter()
        .map(|c| c.issue_age + c.max_policy_year.saturating_sub(1))
        .max()
        .unwrap();
    let req = format!(
        "attained_age {min_att}..={max_att}, base_year={}",
        imp.base_year
    );
    let mut avail = String::from("missing");
    let res = (|| -> Result<TableCoverageStatus, String> {
        let mut clamp = None;
        for cell in &inp.cohort.cells {
            let chars: HashMap<_, _> = cell
                .characteristics
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let st = inp
                .rate_tables
                .resolve_with_characteristics(sid, &chars)
                .map_err(|e| e.to_string())?;
            let dims = st.dimensions();
            let ad = dims
                .first()
                .filter(|d| d.name == "Age")
                .ok_or_else(|| "missing 'Age' dimension".to_string())?;
            avail = format!("age {}..={}", ad.min, ad.max);
            if dims.len() == 2 {
                let yd = &dims[1];
                avail.push_str(&format!(", year {}..={}", yd.min, yd.max));
                if yd.name != "Year" || imp.base_year < yd.min || imp.base_year > yd.max {
                    return Err(format!(
                        "base_year {} outside {}..={}",
                        imp.base_year, yd.min, yd.max
                    ));
                }
                if let Some(max_cy) = cell.max_calendar_year
                    && max_cy > yd.max
                {
                    clamp = Some(TableCoverageStatus::ApprovedTailClamp {
                        axis: "calendar_year".into(),
                        table_max: i64::from(yd.max),
                        required_max: i64::from(max_cy),
                        rule: "published_scale_terminal_year_boundary_hold".into(),
                    });
                }
            }
            let cell_att = cell.issue_age + cell.max_policy_year.saturating_sub(1);
            if cell_att > ad.max {
                clamp = Some(TableCoverageStatus::ApprovedTailClamp {
                    axis: "attained_age".into(),
                    table_max: i64::from(ad.max),
                    required_max: i64::from(cell_att),
                    rule: "published_scale_terminal_age_boundary_hold".into(),
                });
            }
        }
        Ok(clamp.unwrap_or(TableCoverageStatus::ExactCoverage))
    })();
    inp.build("mortality.improvement", sid, req, avail, res)
}

fn audit_lapse(inp: &TableCoverageInput<'_>, tid: &str) -> TableCoverageAudit {
    let min_ia = inp.cohort.cells.iter().map(|c| c.issue_age).min().unwrap();
    let max_ia = inp.cohort.cells.iter().map(|c| c.issue_age).max().unwrap();
    let min_py = inp
        .cohort
        .cells
        .iter()
        .map(|c| c.min_policy_year)
        .min()
        .unwrap();
    let max_py = inp
        .cohort
        .cells
        .iter()
        .map(|c| c.max_policy_year)
        .max()
        .unwrap();
    let req = format!("issue_age {min_ia}..={max_ia}, policy_year {min_py}..={max_py}");
    let mut avail = String::from("missing");
    let res = (|| -> Result<TableCoverageStatus, String> {
        let rt = inp
            .rate_tables
            .resolve_single(tid)
            .map_err(|e| e.to_string())?;
        let dims = rt.dimensions();
        if dims.len() != 2 {
            return Err(format!("expected 2 dimensions, got {}", dims.len()));
        }
        let (ad, pd) = (&dims[0], &dims[1]);
        avail = format!(
            "issue_age {}..={}, policy_year {}..={}",
            ad.min, ad.max, pd.min, pd.max
        );
        if let Some(bad) = rt
            .rates()
            .iter()
            .copied()
            .find(|r| !r.is_finite() || !(0.0..=1000.0).contains(r))
        {
            return Err(format!("invalid per-thousand rate {bad}"));
        }
        if min_ia < ad.min || max_ia > ad.max || min_py < pd.min {
            return Err(format!("cohort ({req}) outside ({avail})"));
        }
        if max_py <= pd.max {
            Ok(TableCoverageStatus::ExactCoverage)
        } else {
            Ok(TableCoverageStatus::ApprovedTailClamp {
                axis: "policy_year".into(),
                table_max: i64::from(pd.max),
                required_max: i64::from(max_py),
                rule: "post_schedule_zero_lapse_beyond_max_policy_year".into(),
            })
        }
    })();
    inp.build("behavior.lapse.base", tid, req, avail, res)
}

fn audit_curve(inp: &TableCoverageInput<'_>, curve: &SpotCurve) -> TableCoverageAudit {
    let req_max = inp.cohort.discount_horizon_months;
    let (req, cid, nodes) = (
        format!("tenor_months 1..={req_max}"),
        inp.bundle.discount.mode_label(),
        curve.nodes(),
    );
    let mut avail = String::from("empty_curve");
    let res = (|| -> Result<TableCoverageStatus, String> {
        let &(t_min, _) = nodes
            .first()
            .ok_or_else(|| "spot curve has zero nodes".to_string())?;
        let &(t_max, _) = nodes.last().unwrap();
        avail = format!("tenor_months {t_min}..={t_max} ({} nodes)", nodes.len());
        if nodes.iter().any(|&(_, r)| !r.is_finite()) {
            return Err("spot curve contains non-finite rate".into());
        }
        if req_max > t_max || t_min > 12 {
            return Err(format!("curve ({avail}) does not bracket 1..={req_max}mo"));
        }
        let tenors: BTreeSet<u32> = nodes.iter().map(|&(t, _)| t).collect();
        if (1..=req_max).all(|m| tenors.contains(&m)) {
            Ok(TableCoverageStatus::ExactCoverage)
        } else {
            Ok(TableCoverageStatus::ApprovedInterpolation {
                method: "log_linear_df".into(),
                interior_range: format!("{t_min}..={t_max}mo"),
            })
        }
    })();
    inp.build("discount", &cid, req, avail, res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assumption_bundle::section_statuses;
    use actuarial_math::common::{AssumptionDispositionReport, RateTableBuilder};

    fn rec<'a>(recs: &'a [EffectiveAssumptionRecord], key: &str) -> &'a EffectiveAssumptionRecord {
        recs.iter()
            .find(|r| r.input_key == key)
            .unwrap_or_else(|| panic!("missing '{key}'"))
    }

    #[test]
    fn acceptance_1_unsupported_sections_and_lapse_prevention_false_credit_guard() {
        let bundle = AssumptionBundle::from_toml(
            "bundle_id = \"bad_ul\"\neffective_start = \"2025-01-01\"\n[discount]\nrate = 0.045\n[inflation]\nmode = \"Flat\"\nrate = 0.02\n[mortality]\ntable = \"2024_cso\"\n[behavior.lapse.base]\ntable = \"lapse_base\"\n[behavior.lapse.shock]\npolicy_year = 11\nmultiplier = 2.5\n[behavior.lapse.dynamic]\ntype = \"itm\"\nformula = \"max(0, x)\"\n[behavior.premium_funding]\npattern = \"PayToTarget\"\npersistency = { table = \"p\" }\nlapse_prevention_top_up = true\n[credited_rate]\nstrategy = \"SpreadOffEarned\"\nspread = 0.01\n",
        ).unwrap();
        let caps =
            ProductAssumptionCapabilities::outer_loop(AssumptionProductFamily::UniversalLife);
        let ov = AssumptionOverlayContext {
            projection_lapse_prevention: Some(true),
            ..Default::default()
        };
        let recs = resolve_bundle_dispositions(&BundleResolutionInput {
            product_id: "ul_standard",
            block_ids: &["BLK_UL".into()],
            effective_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            bundle: &bundle,
            bundle_hash: Some("sha256:abc"),
            bundle_tier: AssumptionPrecedenceTier::ProductDefaultBundle,
            capabilities: &caps,
            overlays: &ov,
        })
        .unwrap();
        for k in [
            "behavior.lapse.shock",
            "behavior.lapse.dynamic",
            "behavior.premium_funding",
            "behavior.premium_funding.lapse_prevention_top_up",
            "credited_rate",
        ] {
            assert_eq!(
                rec(&recs, k).disposition,
                AssumptionDisposition::Unsupported,
                "{k}"
            );
        }
        assert_eq!(
            rec(&recs, "projection_assumptions.lapse_prevention").disposition,
            AssumptionDisposition::Applied
        );
        let rep = AssumptionDispositionReport {
            records: recs,
            table_coverage: vec![],
            runtime_substitutions: vec![],
            reconciled_post_march: false,
        };
        rep.verify_single_dispositions().unwrap();
        assert!(rep.has_preflight_blockers() && rep.unsupported_records().len() == 5);
    }

    #[test]
    fn acceptance_2_contextual_loans_expenses_defaults_and_competing_credited_rates() {
        let bundle = AssumptionBundle::from_toml(
            "bundle_id = \"wl_loan_test\"\neffective_start = \"2025-01-01\"\n[discount]\nrate = 0.04\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n[mortality]\ntable = \"2024_cso\"\n[behavior.loans]\nutilization = 0.25\nsizing = { kind = \"PercentOfAV\", value = 0.10 }\n",
        ).unwrap();
        let (date, def_ov) = (
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            AssumptionOverlayContext::default(),
        );
        let run = |pid, caps: &ProductAssumptionCapabilities, ov: &AssumptionOverlayContext| {
            resolve_bundle_dispositions(&BundleResolutionInput {
                product_id: pid,
                block_ids: &[],
                effective_date: date,
                bundle: &bundle,
                bundle_hash: None,
                bundle_tier: AssumptionPrecedenceTier::ProductDefaultBundle,
                capabilities: caps,
                overlays: ov,
            })
        };
        let term_caps = ProductAssumptionCapabilities::outer_loop(AssumptionProductFamily::Fixed);
        let term = run("TERM_20", &term_caps, &def_ov).unwrap();
        assert_eq!(
            rec(&term, "behavior.loans.utilization").disposition,
            AssumptionDisposition::Inapplicable
        );
        assert_eq!(
            rec(&term, "behavior.loans.sizing").disposition,
            AssumptionDisposition::Unsupported
        );
        let exp = rec(&term, "expenses");
        assert_eq!(
            (exp.disposition, exp.effective.value_or_ref.as_str()),
            (AssumptionDisposition::Defaulted, "0.00")
        );
        assert!(exp.explanation.is_some());

        let wl = run(
            "WL_20PAY_LOAN",
            &ProductAssumptionCapabilities {
                offers_policy_loans: true,
                ..term_caps
            },
            &def_ov,
        )
        .unwrap();
        assert_eq!(
            rec(&wl, "behavior.loans.utilization").disposition,
            AssumptionDisposition::Applied
        );
        assert_eq!(
            rec(&wl, "behavior.loans.sizing").disposition,
            AssumptionDisposition::Unsupported
        );

        let ul_caps =
            ProductAssumptionCapabilities::outer_loop(AssumptionProductFamily::UniversalLife);
        assert!(
            run(
                "ul_standard",
                &ul_caps,
                &AssumptionOverlayContext {
                    credited_rate_override: Some(0.05),
                    explicit_credited_rate_strategy: Some("portfolio".into()),
                    ..Default::default()
                }
            )
            .is_err()
        );
        let ov = run(
            "ul_standard",
            &ul_caps,
            &AssumptionOverlayContext {
                credited_rate_override: Some(0.0525),
                mortality_multiplier: Some(1.15),
                ..Default::default()
            },
        )
        .unwrap();
        let disc = rec(&ov, "discount");
        assert_eq!(disc.disposition, AssumptionDisposition::Overridden);
        assert!(
            disc.explanation
                .as_deref()
                .is_some_and(|e| e.contains("overridden by run_config#credited_rate_override"))
        );
        assert_eq!(
            rec(&ov, "credited_rate_control").disposition,
            AssumptionDisposition::Applied
        );
        assert_eq!(
            rec(&ov, "mortality").disposition,
            AssumptionDisposition::Overridden
        );
    }

    #[test]
    fn table_coverage_catches_truncated_mortality_and_distinguishes_interpolation_and_clamp() {
        let mut reg = RateTableRegistry::new();
        reg.add_table(
            RateTableBuilder::new("mort_trunc_85")
                .add_dimension("Issue_Age", 35, 35)
                .add_dimension("Duration", 1, 51)
                .build_with_fill(0.08)
                .unwrap(),
        );
        reg.add_table(
            RateTableBuilder::new("mort_full_121")
                .add_dimension("Issue_Age", 35, 35)
                .add_dimension("Duration", 1, 87)
                .build_with_fill(0.02)
                .unwrap(),
        );
        reg.add_table(
            RateTableBuilder::new("lapse_30yr")
                .add_dimension("Issue_Age", 18, 80)
                .add_dimension("Policy_Year", 1, 30)
                .build_with_fill(50.0)
                .unwrap(),
        );

        let trunc = AssumptionBundle::from_toml(
            "bundle_id = \"cov_trunc\"\neffective_start = \"2025-01-01\"\neffective_end = \"2025-12-31\"\n[discount]\nmode = \"constant_curve\"\ncurve = [[12, 0.04], [60, 0.045]]\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n[mortality]\ntable = \"mort_trunc_85\"\n[behavior.lapse.base]\ntable = \"lapse_30yr\"\n",
        ).unwrap();
        let cohort = CohortCoverageBounds {
            lookup_dates: vec![NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()],
            cells: vec![CohortCellBounds {
                characteristics: BTreeMap::new(),
                issue_age: 35,
                min_policy_year: 1,
                max_policy_year: 56,
                min_calendar_year: None,
                max_calendar_year: None,
            }],
            discount_horizon_months: 120,
        };
        let caps = ProductAssumptionCapabilities::valuation_basis(
            AssumptionProductFamily::UniversalLife,
            "vm20_dr",
        );
        let gaps = audit_bundle_table_coverage(&TableCoverageInput {
            product_id: "ul_standard",
            capabilities: &caps,
            bundle: &trunc,
            rate_tables: &reg,
            table_hashes: &BTreeMap::new(),
            preloaded_spot_curve: None,
            cohort: &cohort,
        });
        for k in ["bundle_effective_window", "mortality", "discount"] {
            assert!(
                gaps.iter()
                    .find(|a| a.input_key == k)
                    .unwrap()
                    .coverage
                    .is_gap(),
                "{k}"
            );
        }
        assert!(matches!(
            gaps.iter()
                .find(|a| a.input_key == "behavior.lapse.base")
                .unwrap()
                .coverage,
            TableCoverageStatus::ApprovedTailClamp {
                table_max: 30,
                required_max: 56,
                ..
            }
        ));

        let ok_b = AssumptionBundle::from_toml(
            "bundle_id = \"cov_ok\"\neffective_start = \"2025-01-01\"\n[discount]\nmode = \"constant_curve\"\ncurve = [[12, 0.04], [120, 0.045], [360, 0.048]]\n[inflation]\nmode = \"Flat\"\nrate = 0.0\n[mortality]\ntable = \"mort_full_121\"\n[behavior.lapse.base]\ntable = \"lapse_30yr\"\n",
        ).unwrap();
        let ok = audit_bundle_table_coverage(&TableCoverageInput {
            product_id: "ul_standard",
            capabilities: &caps,
            bundle: &ok_b,
            rate_tables: &reg,
            table_hashes: &BTreeMap::new(),
            preloaded_spot_curve: None,
            cohort: &cohort,
        });
        assert!(ok.iter().all(|a| !a.coverage.is_gap()));
        assert_eq!(
            ok.iter()
                .find(|a| a.input_key == "mortality")
                .unwrap()
                .coverage,
            TableCoverageStatus::ExactCoverage
        );
        assert!(matches!(
            ok.iter()
                .find(|a| a.input_key == "discount")
                .unwrap()
                .coverage,
            TableCoverageStatus::ApprovedInterpolation { .. }
        ));
    }

    #[test]
    fn all_shipped_bound_bundles_resolve_zero_unsupported_and_agree_with_section_statuses() {
        let (date, caps, ov) = (
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            ProductAssumptionCapabilities::outer_loop(AssumptionProductFamily::UniversalLife),
            AssumptionOverlayContext::default(),
        );
        let mut checked = 0usize;
        for dir in [
            crate::test_fixtures::starter_data_dir().join("assumptions/use-cases"),
            crate::test_fixtures::assumptions_dir().join("use-cases"),
        ] {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                    continue;
                }
                let bundle = AssumptionBundle::from_file(&path).unwrap();
                let statuses = section_statuses(&bundle);
                let recs = resolve_bundle_dispositions(&BundleResolutionInput {
                    product_id: "probe",
                    block_ids: &[],
                    effective_date: date,
                    bundle: &bundle,
                    bundle_hash: None,
                    bundle_tier: AssumptionPrecedenceTier::ProductDefaultBundle,
                    capabilities: &caps,
                    overlays: &ov,
                })
                .unwrap();
                let unsup: Vec<&str> = recs
                    .iter()
                    .filter(|r| r.disposition == AssumptionDisposition::Unsupported)
                    .map(|r| r.input_key.as_str())
                    .collect();
                for top_sec in [
                    "behavior.lapse.shock",
                    "behavior.lapse.dynamic",
                    "credited_rate",
                ] {
                    let chip_unconsumed = statuses[top_sec].stated && !statuses[top_sec].consumed;
                    assert_eq!(
                        chip_unconsumed,
                        unsup.contains(&top_sec),
                        "{}:{top_sec}",
                        bundle.bundle_id
                    );
                }
                assert_eq!(
                    unsup.is_empty(),
                    bundle.bundle_id != "pricing_2025Q1",
                    "{}: {unsup:?}",
                    bundle.bundle_id
                );
                checked += 1;
            }
        }
        assert!(checked >= 13, "expected at least 13 bundles, got {checked}");
    }
}
