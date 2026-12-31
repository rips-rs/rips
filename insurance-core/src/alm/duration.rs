//! Liability duration accumulation, stochastic/effective/key-rate passes, and hedge-gap diagnostics.

use std::collections::HashMap;

use actuarial_math::interest::{DiscountSource, SpotCurveJacobian, bootstrap_par_to_spot_jacobian};
use actuarial_math::scenario::dirsa::{ScenarioView, ShockedScenario, TreasuryRateShock};
use chrono::NaiveDate;
use flexible_engine::duration_stats::{
    ConvergenceRule, EffectiveDurationConfig, KeyRateConfig, KeyRateMethod, RunningDuration,
    StochasticDurationOutcome, run_to_stop,
};
use flexible_engine::earned_rate_spec::EarnedRateSpec;
use flexible_engine::reserve_recipe::{
    FloorKind, ProjectionAnchor, ProjectionsSpec, SrDiscountRule, ValuationPremiumSpec,
};
use flexible_engine::{
    FlexibleAssumptions, InnerLoopConfig, InnerLoopValuation, UniversalLifeProduct,
    adjust_reserve_to_valuation_date,
};
use rayon::prelude::*;

use crate::diagnostics::{
    Diagnostic, DiagnosticCategory, DiagnosticCollector, DiagnosticContext, DurationSource,
    Severity,
};

use super::indexed_inner_loop::reserve_fn_is_standard_net_pv;
use super::inner_loop::{
    ScenarioSet, UlCellHorizonBounds, VulBlend, build_gpu_coi_discount_rate_monthly,
    build_policy_snapshot, extract_gpu_expense_charges, gpu_kernel_unsupported_reason,
    gpu_recipe_unsupported_reason, loan_utilization_rate_for_entry, resolve_derive_discount,
    resolve_derive_discount_from_econ, resolve_derive_discount_jacobian, scenario_assumptions_with,
    scenario_valuation_for, valuation_monthly_rate,
};
use super::{
    AlmOrchestrator, AssetModel, BlockState, DurationStatistic, MonthlyEconomicData,
    PolicyStateEntry, StochasticDurationConfig, fractional_month_offset, next_monthiversary_index,
};

// ── stochastic-liability-duration PR-2: the scenario-major duration pass ──

/// What the stochastic liability-duration pass needs from one block firing.
/// The scenario sets are the ones the reserve walk already hoisted
/// (`build_stochastic_scenario_sets`); the pass consumes a prefix of each and
/// never regenerates (REQ-203).
pub(super) struct DurationPassInputs<'i, 'a> {
    pub(super) policies: &'i [PolicyStateEntry],
    pub(super) inner_loop_configs: &'i HashMap<String, InnerLoopConfig<'a>>,
    pub(super) stochastic_scenarios: &'i HashMap<String, ScenarioSet>,
    pub(super) alm_month: u32,
    pub(super) valuation_date: NaiveDate,
    /// Walk the policies within a scenario on the Rayon pool. Scenarios stay
    /// sequential either way: the stop decision depends on the last one.
    pub(super) parallel: bool,
    /// The outer economy at this firing — the deterministic value's
    /// `derive_from_yield` curve (REQ-303).
    pub(super) econ: &'i MonthlyEconomicData,
    pub(super) block_id: &'i str,
    pub(super) collector: &'i DiagnosticCollector,
}

/// One in-force policy the pass projects, with the per-firing values the
/// reserve walk derives for it.
pub(super) struct DurationPassPolicy<'p, 'a> {
    entry: &'p PolicyStateEntry,
    product: &'p UniversalLifeProduct,
    valuation: &'p InnerLoopValuation<'a>,
    scenarios: &'p [actuarial_math::scenario::generator::GeneratedScenario],
    premium_per_payment: f64,
    payment_interval: u32,
    fractional_months: f64,
    vul_blend: Option<VulBlend>,
}

impl AlmOrchestrator {
    /// Opt the reserve firing into the stochastic liability-duration pass
    /// (the resolved `[reinvestment.dynamic.duration_targeting.stochastic]`
    /// block). Unset — the default — leaves every firing on the deterministic
    /// R6 value.
    pub fn with_stochastic_duration(mut self, config: StochasticDurationConfig) -> Self {
        self.stochastic_duration = Some(config);
        self
    }

    /// Setter form of [`with_stochastic_duration`](Self::with_stochastic_duration).
    pub fn set_stochastic_duration(&mut self, config: Option<StochasticDurationConfig>) {
        self.stochastic_duration = config;
    }

    /// stochastic-effective-duration PR-2: opt the duration pass into the
    /// par-shift effective leg. Diagnostic only — the value written back and
    /// the scenarios consumed are unchanged either way (NFR-401). No config
    /// path reaches this until PR-3.
    pub fn set_effective_duration(&mut self, config: Option<EffectiveDurationConfig>) {
        self.effective_duration = config;
    }

    /// Emit the both-gaps diagnostic for one firing (asset-effective-duration
    /// REQ-608a).
    ///
    /// One function called from **both** write-back sites — `run_block_month`
    /// and `run_block_inception`. The inception path is where a month-0 firing
    /// actually resolves its duration, so an emit on the monthly path alone
    /// reported `none` for every liability leg while the value was plainly
    /// being written elsewhere. Two seams in lockstep is a standing hazard in
    /// this file; the single-function rule is what keeps them honest.
    ///
    /// Gated on the liability effective block, whose shift size is what makes
    /// the asset and liability legs comparable, and on the model reporting
    /// durations at all — `SimpleAssetModel` does not.
    pub(super) fn emit_duration_gaps(
        &self,
        block: &BlockState,
        econ: &MonthlyEconomicData,
        asset_model: &dyn AssetModel,
        collector: &DiagnosticCollector,
        block_id: &str,
        measures: LiabilityDurationMeasures,
    ) {
        let (Some(cfg), Some(curve)) = (&self.effective_duration, econ.yield_curve.as_ref()) else {
            return;
        };
        // Nothing to compare against: a firing that resolved no liability
        // duration would emit asset legs and two `none` gaps, which is noise on
        // every non-firing month. The event exists to show the size of the
        // `statistic` choice, and that needs both sides.
        let va_krd_fallback: Vec<(u32, f64)> = if measures.key_rate.is_empty() {
            self.peek_va_krd_profile(block_id, econ.month)
        } else {
            Vec::new()
        };
        let liab_krd = if measures.key_rate.is_empty() {
            &va_krd_fallback
        } else {
            &measures.key_rate
        };
        if measures.macaulay.is_none() && measures.effective.is_none() && liab_krd.is_empty() {
            return;
        }
        let Some(report) =
            asset_model.duration_report(&block.asset_portfolio, curve, econ.month, cfg.dy())
        else {
            return;
        };
        let (hedge_gaps, unmatched) = pair_key_rate_gaps(liab_krd, &report.key_rate);
        collector.duration_gaps_resolved(
            block_id,
            econ.month,
            measures.macaulay,
            measures.effective,
            report.macaulay,
            report.effective,
            &report.key_rate,
            match self.duration_statistic {
                DurationStatistic::Effective => "effective",
                DurationStatistic::Macaulay => "macaulay",
            },
            &hedge_gaps,
            &unmatched,
        );
    }

    /// key-rate-duration: opt the firing into the per-tenor vector. Diagnostic
    /// only, and computed on one scenario per firing, so it costs projections
    /// and changes nothing else (NFR-502).
    pub fn set_key_rate(&mut self, config: Option<KeyRateConfig>) {
        self.features.set_key_rate(config);
    }

    /// asset-effective-duration REQ-606: choose which duration measure the
    /// firing writes back. The bond model reads the same setting for the asset
    /// leg, so the pair is always consistent.
    pub fn set_duration_statistic(&mut self, statistic: DurationStatistic) {
        self.duration_statistic = statistic;
    }

    /// The liability duration a block firing writes back (design §2.1, §2.7).
    ///
    /// Without the stochastic block, or with nothing eligible (no stochastic
    /// product firing a `best_estimate` basis), the deterministic walk's value
    /// passes through untouched — byte-identical (NFR-302). Otherwise:
    ///
    /// - the deterministic duration is computed when the walk produced none
    ///   (a stochastic run skips the deterministic branch — gap G-1; REQ-303);
    /// - before `from_month` the deterministic value is written; from it on,
    ///   the stochastic mean — still the mean when the pass ended
    ///   unconverged at `max_scenarios` (D-4), the deterministic value when
    ///   every scenario was skipped (REQ-304/305);
    /// - one `StochasticDurationResolved` diagnostic records both values,
    ///   the standard error, scenarios used, convergence, and which value
    ///   was written (REQ-307).
    ///
    /// Shared by both reserve seams so they cannot diverge (REQ-209).
    pub(super) fn resolve_block_liability_duration(
        &self,
        inputs: &DurationPassInputs<'_, '_>,
        deterministic: Option<f64>,
    ) -> (Option<f64>, LiabilityDurationMeasures) {
        // On every early return the value being written IS the Macaulay
        // liability duration — the deterministic walk's. Reporting `None` for
        // it would make the gap diagnostic read as "no liability measure" on
        // exactly the runs where there plainly is one.
        let deterministic_only = LiabilityDurationMeasures {
            macaulay: deterministic,
            effective: None,
            key_rate: Vec::new(),
            key_rate_envelope: None,
        };
        let mut excluded_products_all: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let total_inforce_policies = inputs
            .policies
            .iter()
            .filter(|e| e.state.is_inforce())
            .count();
        if self.stochastic_duration.is_some() || self.features.key_rate().is_some() {
            // F8: Surface an explicit warning whenever firing stochastic non-UL
            // policies (e.g. RILA / VA) carrying a `best_estimate` basis are
            // excluded from the UL-only stochastic duration / KRD pass rather
            // than silently dropping them.
            let mut excluded_non_ul_count = 0usize;
            let mut excluded_products: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            for entry in inputs.policies {
                if !entry.state.is_inforce() {
                    continue;
                }
                let is_ul = self
                    .products
                    .get(&entry.product_key)
                    .and_then(|p| p.as_universal_life())
                    .is_some();
                if !is_ul {
                    excluded_products_all.insert(entry.product_key.clone());
                }
                let Some(inner_config) = inputs.inner_loop_configs.get(&entry.product_key) else {
                    continue;
                };
                if inner_config.stochastic.is_none()
                    || !inner_config
                        .frequency
                        .should_fire_for(inputs.alm_month, entry.state.policy_month)
                {
                    continue;
                }
                if !inner_config
                    .valuations
                    .iter()
                    .any(|v| v.basis_name == BEST_ESTIMATE_BASIS)
                {
                    continue;
                }
                if !is_ul {
                    excluded_non_ul_count += 1;
                    excluded_products.insert(entry.product_key.as_str());
                }
            }
            if excluded_non_ul_count > 0 {
                let prods: Vec<&str> = excluded_products.into_iter().collect();
                inputs.collector.record(crate::diagnostics::Diagnostic {
                    severity: crate::diagnostics::Severity::Warning,
                    category: crate::diagnostics::DiagnosticCategory::EffectiveDurationSkipped,
                    context: crate::diagnostics::DiagnosticContext::alm(
                        inputs.block_id,
                        inputs.alm_month,
                    ),
                    message: format!(
                        "stochastic duration / KRD pass excluded {excluded_non_ul_count} non-UL \
                         stochastic policy(ies) in block '{}' (products: {}): only UniversalLife \
                         products are currently modeled by the duration pass (non_ul_duration_excluded)",
                        inputs.block_id,
                        prods.join(", "),
                    ),
                });
            }
        }
        // Decouple `self.key_rate` from `self.stochastic_duration`
        // (`spec/krd-reinvestment-optimizer` REQ-402): return early only when
        // neither is configured.
        if self.stochastic_duration.is_none() && self.features.key_rate().is_none() {
            return (deterministic, deterministic_only);
        }
        let policies = self.duration_pass_policies(inputs);
        if policies.is_empty() {
            return (deterministic, deterministic_only);
        }
        let (value, outcome, deterministic_resolved) =
            if let Some(config) = &self.stochastic_duration {
                let det =
                    deterministic.or_else(|| self.deterministic_block_duration(&policies, inputs));
                let outcome = (inputs.alm_month >= config.from_month)
                    .then(|| {
                        self.compute_stochastic_liability_duration_for_policies(
                            &policies,
                            inputs,
                            &config.rule(),
                            self.effective_duration.as_ref(),
                        )
                    })
                    .flatten();
                // REQ-606: under `Effective` the firing writes the par-shift mean, which
                // is the measure the tilt compares against an effective asset duration.
                let (value, written) = match &outcome {
                    Some(o) => {
                        let mean = match self.duration_statistic {
                            DurationStatistic::Effective => {
                                o.effective.as_ref().map_or(o.macaulay.mean, |e| e.mean)
                            }
                            DurationStatistic::Macaulay => o.macaulay.mean,
                        };
                        (Some(mean), DurationSource::Stochastic)
                    }
                    None => (det, DurationSource::Deterministic),
                };
                inputs.collector.stochastic_duration_resolved(
                    inputs.block_id,
                    inputs.alm_month,
                    det,
                    outcome.as_ref().map(|o| &o.macaulay),
                    written,
                );
                (value, outcome, det)
            } else {
                (deterministic, None, deterministic)
            };
        // key-rate-duration REQ-523 & spec/pathwise-ad-greeks REQ-302: the vector,
        // on its own event. Computed on one scenario per firing (D-1) using either
        // `AdSinglePass` or `BumpAndRevalue`.
        let mut liability_key_rate: Vec<(u32, f64)> = Vec::new();
        let mut key_rate_envelope: Option<crate::alm::reinvestment::PublishedLiabilityKrd> = None;
        if let Some(krd_cfg) = self.features.key_rate()
            && !policies.is_empty()
            && self.effective_leg_eligible(&policies, inputs)
            && let Some(resolved) =
                self.block_key_rate_durations_with_method(&policies, inputs, *krd_cfg)
        {
            let actual_method =
                if krd_cfg.method == KeyRateMethod::BumpAndRevalue || resolved.fell_back_to_bump {
                    KeyRateMethod::BumpAndRevalue
                } else {
                    KeyRateMethod::AdSinglePass
                };
            inputs.collector.key_rate_durations_resolved(
                inputs.block_id,
                inputs.alm_month,
                krd_cfg.shift_bp,
                &resolved.key_rate,
                outcome
                    .as_ref()
                    .and_then(|o| o.effective.as_ref())
                    .map(|e| e.mean),
                actual_method,
            );
            let source = match actual_method {
                KeyRateMethod::AdSinglePass => {
                    crate::alm::reinvestment::LiabilityKrdSource::UlAdSinglePass
                }
                KeyRateMethod::BumpAndRevalue => {
                    crate::alm::reinvestment::LiabilityKrdSource::UlBumpAndRevalue
                }
            };
            key_rate_envelope = Some(crate::alm::reinvestment::PublishedLiabilityKrd {
                as_of_month: inputs.alm_month,
                liability_pv: resolved.pv_base,
                key_rate: resolved.key_rate.clone(),
                source,
                covered_policies: policies.len().saturating_sub(resolved.dropped_policies),
                total_inforce_policies,
                excluded_products: excluded_products_all.into_iter().collect(),
            });
            liability_key_rate = resolved.key_rate;
        }

        // stochastic-effective-duration REQ-434: a second, separate event, so
        // the one above stays byte-stable on runs without the leg (REQ-435).
        if let Some(o) = &outcome
            && let (Some(effective), Some(cfg)) = (&o.effective, &self.effective_duration)
        {
            inputs.collector.par_shift_effective_duration_resolved(
                inputs.block_id,
                inputs.alm_month,
                cfg.par_shift_bp,
                effective,
                o.macaulay.mean,
            );
        }
        // REQ-608a: both measures travel out, not just the chosen one — a
        // diagnostic that could see only the choice could not show what the
        // other choice would have done.
        let measures = LiabilityDurationMeasures {
            macaulay: outcome
                .as_ref()
                .map(|o| o.macaulay.mean)
                .or(deterministic_resolved),
            effective: outcome
                .as_ref()
                .and_then(|o| o.effective.as_ref())
                .map(|e| e.mean),
            key_rate: liability_key_rate,
            key_rate_envelope,
        };
        (value, measures)
    }

    /// The deterministic best-estimate duration of the pass's policies — one
    /// projection each under the basis's own assumptions with duration
    /// accumulation on and the per-firing discount the reserve walk would
    /// resolve (REQ-303, design §2.5). Only reached in stochastic runs, where
    /// the walk's deterministic branch is skipped.
    fn deterministic_block_duration(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        inputs: &DurationPassInputs<'_, '_>,
    ) -> Option<f64> {
        // Precompute firing-invariant per-product discount curves once instead
        // of bootstrapping par-to-spot for every policy.
        let mut discount_by_product: HashMap<&str, Option<Option<DiscountSource>>> = HashMap::new();
        for p in policies {
            let key = p.entry.product_key.as_str();
            if discount_by_product.contains_key(key) {
                continue;
            }
            let a = &p.valuation.assumptions;
            let resolved = if let Some(map) = &a.discount_curves_per_step {
                map.get(&inputs.alm_month)
                    .map(|curve| Some(DiscountSource::Curve(curve.clone())))
            } else if let Some(params) = &a.discount_derive {
                resolve_derive_discount_from_econ(
                    params,
                    inputs.econ,
                    self.credit_spreads.as_ref(),
                    inputs.alm_month,
                )
                .ok()
                .map(Some)
            } else {
                Some(None)
            };
            discount_by_product.insert(key, resolved);
        }

        let inner_engine = self.inner_loop_engine();
        let eval = |p: &DurationPassPolicy<'_, '_>| -> Option<(f64, f64)> {
            let discount = discount_by_product
                .get(p.entry.product_key.as_str())?
                .as_ref()?;
            let mut assumptions = p.valuation.assumptions.clone();
            assumptions.accumulate_liability_duration = true;
            if let Some(ds) = discount {
                assumptions.discount_source = Some(ds.clone());
            }
            self.project_policy_duration_with_engine(&inner_engine, p, assumptions)
        };

        let pairs: Vec<Option<(f64, f64)>> = if inputs.parallel {
            policies.par_iter().map(eval).collect()
        } else {
            policies.iter().map(eval).collect()
        };

        let mut acc = LiabilityDurationAccumulator::default();
        for (pv, d) in pairs.into_iter().flatten() {
            acc.observe(BEST_ESTIMATE_BASIS, Some(d), pv);
        }
        acc.resolve()
    }

    /// The scenario-major convergence pass (design §2.2): for each hoisted
    /// scenario in generated order, project every eligible policy under it,
    /// PV-weight the per-policy `(pv, d)` pairs into the block duration
    /// `Σ pv·d / Σ pv`, fold it into the running mean and stop when `rule`
    /// says so. Scenarios are evaluated only as the rule pulls them, so an
    /// early stop saves the remaining scenarios' work (REQ-204); one in which
    /// no policy contributes is skipped and not counted (REQ-207). `None` when
    /// no policy is eligible or every scenario was skipped.
    #[cfg(test)]
    pub(super) fn compute_stochastic_liability_duration(
        &self,
        inputs: &DurationPassInputs<'_, '_>,
        rule: &ConvergenceRule,
        effective: Option<&EffectiveDurationConfig>,
    ) -> Option<DurationPassOutcome> {
        let policies = self.duration_pass_policies(inputs);
        self.compute_stochastic_liability_duration_for_policies(&policies, inputs, rule, effective)
    }

    fn compute_stochastic_liability_duration_for_policies(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        inputs: &DurationPassInputs<'_, '_>,
        rule: &ConvergenceRule,
        effective: Option<&EffectiveDurationConfig>,
    ) -> Option<DurationPassOutcome> {
        if policies.is_empty() {
            return None;
        }
        // Consume a prefix of the hoisted sets: never past the shortest one.
        let available = policies
            .iter()
            .map(|p| p.scenarios.len())
            .min()
            .unwrap_or(0);
        let budget = (rule.max_scenarios as usize).min(available);

        // The effective leg runs only when configured AND eligible; either way
        // the Macaulay arithmetic below is the same arithmetic it was before
        // this feature existed.
        let effective = effective.filter(|_| self.effective_leg_eligible(policies, inputs));

        let Some(eff_cfg) = effective else {
            let durations = (0..budget).filter_map(|s| {
                self.block_duration_under_scenario(policies, s, inputs.alm_month, inputs.parallel)
            });
            return run_to_stop(durations, rule).map(|macaulay| DurationPassOutcome {
                macaulay,
                effective: None,
            });
        };

        // Two running means, one stop (design §1.3). The loop mirrors
        // `run_to_stop` exactly — fold, then test, and `converged` is set only
        // on the clause that broke — because NFR-401 is the claim that turning
        // this leg on leaves the Macaulay answer bit-for-bit alone.
        let mut mac = RunningDuration::default();
        let mut eff = RunningDuration::default();
        let mut converged = false;
        for s in 0..budget {
            let stats = self.block_stats_under_scenario(
                policies,
                s,
                inputs.alm_month,
                inputs.parallel,
                Some(eff_cfg),
            );
            if let Some(e) = stats.effective {
                eff.fold(e);
            }
            let Some(d) = stats.macaulay else {
                continue;
            };
            mac.fold(d);
            if rule.should_stop(&mac) {
                converged = rule.converged(&mac);
                break;
            }
        }

        Some(DurationPassOutcome {
            macaulay: StochasticDurationOutcome {
                mean: mac.mean()?,
                standard_error: mac.standard_error(),
                scenarios_used: mac.count(),
                converged,
            },
            // Reported against the same tolerance but never consulted for the
            // stop: `converged = false` here means "this statistic had not
            // settled when the Macaulay rule ended the pass", which is what a
            // reader needs before trusting the mean (design §1.4).
            effective: eff.mean().map(|mean| StochasticDurationOutcome {
                mean,
                standard_error: eff.standard_error(),
                scenarios_used: eff.count(),
                converged: rule.converged(&eff),
            }),
        })
    }

    /// The key-rate duration vector for one firing (spec `key-rate-duration`
    /// REQ-511, design §2.1–§2.3).
    ///
    /// Runs on **one** scenario — the first of the hoisted set — rather than
    /// across the convergence pass (D-1). A hedging exposure profile is read at
    /// a point in time; paying `n*` × `2K+1` projections for a distribution
    /// nobody tilts on is not a trade worth making, and the cost is therefore
    /// flat in `max_scenarios`.
    ///
    /// `2K+1` projections per policy, not `3K`: the base leg is projected once
    /// and observed into every tenor whose shifted legs also projected. Shifted
    /// pairs are built once per (product key, tenor), never per policy — the
    /// same discipline `shifted_sets_for_scenario` applies for the parallel leg.
    pub(super) fn block_key_rate_durations(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        inputs: &DurationPassInputs<'_, '_>,
        shift_bp: f64,
    ) -> Option<KeyRateDurations> {
        let scenario_index = 0;
        // Tenors come from the scenario's own curve, not from config: a key
        // rate the curve does not carry cannot be shocked, and one it does
        // carry must be, or the vector has a hole the reconciliation absorbs
        // silently (D-2).
        let tenors: Vec<u32> = policies
            .first()
            .and_then(|p| p.scenarios.get(scenario_index))
            .and_then(|s| s.months.first())
            .map(|m| m.yield_curve.iter().map(|&(t, _)| t).collect())?;
        if tenors.is_empty() {
            return None;
        }

        // One shifted pair per (product key, tenor) for this firing.
        let mut pairs: HashMap<(&str, u32), _> = HashMap::new();
        for p in policies {
            let key = p.entry.product_key.as_str();
            for &tenor in &tenors {
                if pairs.contains_key(&(key, tenor)) {
                    continue;
                }
                if let Some(scenario) = p.scenarios.get(scenario_index) {
                    pairs.insert(
                        (key, tenor),
                        key_rate_shifted_pair(scenario, tenor, shift_bp),
                    );
                }
            }
        }

        // Precompute the base discount curve once per product key and each
        // (down, up) shifted discount curve once per (product_key, tenor) so
        // par-to-spot bootstrapping runs O(K × T) instead of O(P × T).
        type ResolvedDiscount = Option<Option<DiscountSource>>;
        #[derive(Clone, Copy)]
        enum BumpDropReason {
            MissingScenario,
            MissingBaseDiscount,
            BaseProjectionFailed,
            NonPositiveBasePv,
            ShiftedLegFailed,
        }
        type KrdPolicyResult = (usize, Vec<Option<(f64, f64, f64)>>, Option<BumpDropReason>);
        let mut base_discounts: HashMap<&str, ResolvedDiscount> = HashMap::new();
        let mut pair_discounts: HashMap<(&str, u32), (ResolvedDiscount, ResolvedDiscount)> =
            HashMap::new();
        for p in policies {
            let key = p.entry.product_key.as_str();
            if !base_discounts.contains_key(key)
                && let Some(scenario) = p.scenarios.get(scenario_index)
            {
                base_discounts.insert(
                    key,
                    self.per_scenario_discount(
                        p.valuation,
                        ScenarioView::Base(scenario),
                        inputs.alm_month,
                    )
                    .ok(),
                );
            }
            for &tenor in &tenors {
                if pair_discounts.contains_key(&(key, tenor)) {
                    continue;
                }
                if let Some((down, up)) = pairs.get(&(key, tenor)) {
                    let ds_down = self
                        .per_scenario_discount(p.valuation, down.as_view(), inputs.alm_month)
                        .ok();
                    let ds_up = self
                        .per_scenario_discount(p.valuation, up.as_view(), inputs.alm_month)
                        .ok();
                    pair_discounts.insert((key, tenor), (ds_down, ds_up));
                }
            }
        }

        let inner_engine = self.inner_loop_engine();
        let eval_krd = |p: &DurationPassPolicy<'_, '_>| -> KrdPolicyResult {
            let Some(scenario) = p.scenarios.get(scenario_index) else {
                return (0, Vec::new(), Some(BumpDropReason::MissingScenario));
            };
            let key = p.entry.product_key.as_str();
            let Some(base_ds) = base_discounts.get(key).and_then(Option::as_ref) else {
                return (1, Vec::new(), Some(BumpDropReason::MissingBaseDiscount));
            };
            let mut projs = 1usize;
            let Some((pv_base, _)) = self.project_under_scenario_with(
                &inner_engine,
                p,
                ScenarioView::Base(scenario),
                base_ds.as_ref(),
            ) else {
                return (
                    projs,
                    Vec::new(),
                    Some(BumpDropReason::BaseProjectionFailed),
                );
            };
            if !pv_base.is_finite() || pv_base <= 0.0 {
                return (projs, Vec::new(), Some(BumpDropReason::NonPositiveBasePv));
            }
            let mut obs = Vec::with_capacity(tenors.len());
            let mut any_leg_failed = false;
            for &tenor in &tenors {
                let Some((down, up)) = pairs.get(&(key, tenor)) else {
                    obs.push(None);
                    any_leg_failed = true;
                    continue;
                };
                projs += 2;
                let legs = pair_discounts
                    .get(&(key, tenor))
                    .and_then(|(ds_down, ds_up)| {
                        let ds_down = ds_down.as_ref()?;
                        let ds_up = ds_up.as_ref()?;
                        self.project_under_scenario_with(
                            &inner_engine,
                            p,
                            down.as_view(),
                            ds_down.as_ref(),
                        )
                        .zip(self.project_under_scenario_with(
                            &inner_engine,
                            p,
                            up.as_view(),
                            ds_up.as_ref(),
                        ))
                    });
                let valid = legs.and_then(|((pv_down, _), (pv_up, _))| {
                    (pv_down.is_finite() && pv_up.is_finite()).then_some((pv_base, pv_down, pv_up))
                });
                if valid.is_none() {
                    any_leg_failed = true;
                }
                obs.push(valid);
            }
            let drop_reason = any_leg_failed.then_some(BumpDropReason::ShiftedLegFailed);
            (projs, obs, drop_reason)
        };

        let per_policy: Vec<KrdPolicyResult> = if inputs.parallel {
            policies.par_iter().map(eval_krd).collect()
        } else {
            policies.iter().map(eval_krd).collect()
        };

        let mut out = KeyRateDurations::new(&tenors);
        let mut missing_scenario = 0usize;
        let mut missing_base_discount = 0usize;
        let mut base_projection_failed = 0usize;
        let mut non_positive_base_pv = 0usize;
        let mut shifted_leg_failed = 0usize;
        for (projs, obs, drop_reason) in per_policy {
            out.projections += projs;
            if let Some(reason) = drop_reason {
                match reason {
                    BumpDropReason::MissingScenario => missing_scenario += 1,
                    BumpDropReason::MissingBaseDiscount => missing_base_discount += 1,
                    BumpDropReason::BaseProjectionFailed => base_projection_failed += 1,
                    BumpDropReason::NonPositiveBasePv => non_positive_base_pv += 1,
                    BumpDropReason::ShiftedLegFailed => shifted_leg_failed += 1,
                }
            }
            for ((_, acc), leg) in out.tenors.iter_mut().zip(obs) {
                if let Some((pv_base, pv_down, pv_up)) = leg {
                    acc.observe(pv_base, pv_down, pv_up);
                }
            }
        }
        let dropped_total = missing_scenario
            + missing_base_discount
            + base_projection_failed
            + non_positive_base_pv
            + shifted_leg_failed;
        if dropped_total > 0 {
            let msg = format!(
                "krd_policies_dropped: BumpAndRevalue KRD on block '{}' dropped or partially \
                 omitted {dropped_total}/{} policy(ies) (missing_scenario={missing_scenario}, \
                 missing_base_discount={missing_base_discount}, \
                 base_projection_failed={base_projection_failed}, \
                 non_positive_base_pv={non_positive_base_pv}, \
                 shifted_leg_failed={shifted_leg_failed})",
                inputs.block_id,
                policies.len(),
            );
            tracing::warn!(
                block = %inputs.block_id,
                month = inputs.alm_month,
                dropped = dropped_total,
                total = policies.len(),
                "{msg}"
            );
            inputs.collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::EffectiveDurationSkipped,
                context: DiagnosticContext::alm(inputs.block_id, inputs.alm_month),
                message: msg,
            });
        }
        out.dropped_policies = dropped_total;
        Some(out)
    }

    /// Dispatch Key-Rate Durations under `cfg.method` (`BumpAndRevalue` vs
    /// `AdSinglePass`) (`spec/pathwise-ad-greeks` REQ-302, T-502/T-503).
    ///
    /// Under `AdSinglePass`:
    /// - Cash-flow-invariant UL blocks run **1** projection per policy using
    ///   [`SpotCurveJacobian`] (leaving `FlexibleProductEngine` untouched).
    /// - Curve-coupled UL blocks emit a `Warning` [`DiagnosticCategory::KernelFallback`]
    ///   (automatically folded into `RunManifest.degradation_counts` in both
    ///   `projection.rs` and `ScenarioSummary::from_alm_result`) and fall back
    ///   cleanly to `BumpAndRevalue`.
    pub(super) fn block_key_rate_durations_with_method(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        inputs: &DurationPassInputs<'_, '_>,
        cfg: KeyRateConfig,
    ) -> Option<AdKeyRateDurations> {
        if cfg.method == KeyRateMethod::BumpAndRevalue {
            let bump = self.block_key_rate_durations(policies, inputs, cfg.shift_bp)?;
            let pv_base = bump.tenors.first().map_or(0.0, |(_, acc)| acc.pv_base);
            let key_rate = bump.resolve(cfg.dy());
            if key_rate.is_empty() {
                return None;
            }
            return Some(AdKeyRateDurations {
                key_rate,
                pv_base,
                projections: bump.projections,
                dropped_policies: bump.dropped_policies,
                fell_back_to_bump: false,
            });
        }

        // Semantic parity gate: AD KRD differentiates prospective PV(-ncf)
        // against the scenario spot curve. When any policy's valuation uses a
        // non-linear recipe, NAER/sr_discount override, or custom `reserve_fn`,
        // fall back to `BumpAndRevalue` with a tracked warning rather than
        // silently differentiating a different quantity from the reserve.
        for p in policies {
            if let Some(reason) = ad_krd_reserve_mismatch_reason(p.valuation) {
                let msg = format!(
                    "AdSinglePass KRD falling back to BumpAndRevalue on block '{}' product '{}' \
                     ({reason}) (ad_krd_reserve_mismatch_fallback)",
                    inputs.block_id, p.entry.product_key
                );
                tracing::warn!(
                    block = %inputs.block_id,
                    month = inputs.alm_month,
                    product = %p.entry.product_key,
                    "{msg}"
                );
                inputs.collector.record(Diagnostic {
                    severity: Severity::Warning,
                    category: DiagnosticCategory::KernelFallback,
                    context: DiagnosticContext::alm(inputs.block_id, inputs.alm_month),
                    message: msg,
                });
                let bump = self.block_key_rate_durations(policies, inputs, cfg.shift_bp)?;
                let pv_base = bump.tenors.first().map_or(0.0, |(_, acc)| acc.pv_base);
                let key_rate = bump.resolve(cfg.dy());
                if key_rate.is_empty() {
                    return None;
                }
                return Some(AdKeyRateDurations {
                    key_rate,
                    pv_base,
                    projections: bump.projections,
                    dropped_policies: bump.dropped_policies,
                    fell_back_to_bump: true,
                });
            }
        }

        let scenario_index = 0;
        let mut curve_coupled: Option<(&str, &'static str)> = None;
        for p in policies {
            let Some(scenario) = p.scenarios.get(scenario_index) else {
                continue;
            };
            if let Some(reason) = has_curve_coupled_cash_flows(p, scenario) {
                curve_coupled = Some((p.entry.product_key.as_str(), reason));
                break;
            }
        }
        if let Some((product_key, reason)) = curve_coupled {
            // T-208: on SimplifiedKernel (`reserve_dispatcher.is_some()`), try chunked
            // `KernelId::UlStandardGreeks` curve-coupled AD KRD (`ceil(K / 3)` passes:
            // 2 GPU/CPU passes for 6 tenors vs. 13 bump-and-revalue passes) before
            // falling back to `BumpAndRevalue`. `FullEngine`-only blocks (`reserve_dispatcher
            // == None`) keep the tracked `BumpAndRevalue` fallback to preserve REQ-010.
            if let Some(ul_ad) = self.try_block_key_rate_durations_ul_curve_coupled_ad(
                policies,
                inputs,
                cfg,
                scenario_index,
            ) {
                return Some(ul_ad);
            }
            let msg = format!(
                "AdSinglePass KRD falling back to BumpAndRevalue on block '{}' product '{}' \
                 ({reason}) (ad_krd_curve_coupled_fallback)",
                inputs.block_id, product_key
            );
            tracing::warn!(
                block = %inputs.block_id,
                month = inputs.alm_month,
                product = %product_key,
                "{msg}"
            );
            inputs.collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::KernelFallback,
                context: DiagnosticContext::alm(inputs.block_id, inputs.alm_month),
                message: msg,
            });
            let bump = self.block_key_rate_durations(policies, inputs, cfg.shift_bp)?;
            let pv_base = bump.tenors.first().map_or(0.0, |(_, acc)| acc.pv_base);
            let key_rate = bump.resolve(cfg.dy());
            if key_rate.is_empty() {
                return None;
            }
            return Some(AdKeyRateDurations {
                key_rate,
                pv_base,
                projections: bump.projections,
                dropped_policies: bump.dropped_policies,
                fell_back_to_bump: true,
            });
        }

        self.block_key_rate_durations_ad(policies, inputs, cfg)
    }

    /// Curve-coupled UL forward-mode AD Key-Rate Durations via chunked
    /// `KernelId::UlStandardGreeks` (`spec/ad-chunking-and-ul-greeks` T-208):
    /// executes `ceil(K / 3)` GPU or CPU `Dual<f64, 3>` passes (`2` passes for 6
    /// tenors vs. `13` bump-and-revalue passes) and folds exact monthly cash-flow
    /// tangents with [`SpotCurveJacobian`] discount-factor tangents.
    ///
    /// Returns `None` if the block is not `UlStandard`-eligible or is running on
    /// `FullEngine` (`reserve_dispatcher.is_none()`), letting the caller emit the
    /// tracked `ad_krd_curve_coupled_fallback` warning and fall back to bump-and-revalue.
    fn try_block_key_rate_durations_ul_curve_coupled_ad(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        inputs: &DurationPassInputs<'_, '_>,
        cfg: KeyRateConfig,
        scenario_index: usize,
    ) -> Option<AdKeyRateDurations> {
        use actuarial_math::gpu::{
            GpuCellTableInput, KernelId, UlKrdDualNcfResult, UlPolicyInputF64,
            risk_free_key_rate_tent_weight, run_ul_krd_dual_ncf_cpu,
        };

        let dispatcher = self.reserve_dispatcher.as_ref()?;
        if policies.is_empty() {
            return None;
        }
        let first_m0 = policies[0].scenarios.get(scenario_index)?.months.first()?;
        let tenors: Vec<u32> = first_m0.yield_curve.iter().map(|&(t, _)| t).collect();
        if tenors.is_empty() {
            return None;
        }
        let r_ann = first_m0.risk_free_rate;
        let max_months = policies[0]
            .valuation
            .assumptions
            .max_months
            .unwrap_or(policies[0].scenarios[scenario_index].months.len() as u32);
        if max_months == 0 {
            return None;
        }

        // Verify all-or-nothing UlStandard curve-coupled KRD eligibility across the block.
        let mut by_product_key: Vec<(&str, Vec<&DurationPassPolicy<'_, '_>>)> = Vec::new();
        let mut key_to_idx: HashMap<&str, usize> = HashMap::new();
        for p in policies {
            let a = &p.valuation.assumptions;
            if p.product.indexed_crediting.is_some()
                || p.vul_blend.is_some()
                || a.earned_rate_spec.is_some()
                || a.projection_basis != flexible_engine::types::ProjectionBasis::Current
                || a.credited_rate_series.is_some()
                || a.expenses.is_some()
                || !a.commissions.is_empty()
                || p.valuation
                    .recipe
                    .as_ref()
                    .is_some_and(|r| r.nge_crediting.is_some())
                || ad_krd_reserve_mismatch_reason(p.valuation).is_some()
                || ul_curve_coupled_recipe_unsupported_reason(p.valuation).is_some()
                || gpu_kernel_unsupported_reason(p.product).is_some()
            {
                return None;
            }
            if let Some(il_cfg) = inputs.inner_loop_configs.get(&p.entry.product_key)
                && gpu_recipe_unsupported_reason(p.product, &p.entry.state, il_cfg).is_some()
            {
                return None;
            }
            let m0 = p.scenarios.get(scenario_index)?.months.first()?;
            if (m0.risk_free_rate - r_ann).abs() > 1e-12
                || m0.yield_curve.len() != tenors.len()
                || m0
                    .yield_curve
                    .iter()
                    .zip(&tenors)
                    .any(|(&(t, _), &t0)| t != t0)
            {
                return None;
            }
            let p_max = a
                .max_months
                .unwrap_or(p.scenarios[scenario_index].months.len() as u32);
            if p_max != max_months {
                return None;
            }
            let pkey = p.entry.product_key.as_str();
            if let Some(&idx) = key_to_idx.get(pkey) {
                by_product_key[idx].1.push(p);
            } else {
                key_to_idx.insert(pkey, by_product_key.len());
                by_product_key.push((pkey, vec![p]));
            }
        }

        // Precompute per-product SpotCurveJacobian and validate UL GPU tables.
        let r_cred_m = actuarial_math::common::det_math::compound_monthly_rate(r_ann);
        let dr_m_dr_ann =
            (1.0 / 12.0) * actuarial_math::common::det_math::pow(1.0 + r_ann, -11.0 / 12.0);
        let tenor_tangents: Vec<(u32, f64)> = tenors
            .iter()
            .map(|&t| {
                (
                    t,
                    dr_m_dr_ann * risk_free_key_rate_tent_weight(&first_m0.yield_curve, t),
                )
            })
            .collect();
        let proximity_eps = self
            .active_ul_greeks_config()
            .map_or(actuarial_math::gpu::DEFAULT_UL_PROXIMITY_EPS, |c| {
                c.proximity_eps
            });

        let mut total_pv = 0.0_f64;
        let mut total_dpv = vec![0.0_f64; tenors.len()];
        let mut total_projections = 0_usize;
        let mut any_jump_events = 0_u64;

        for (_pkey, group) in &by_product_key {
            let lead = group[0];
            let m0 = lead.scenarios.get(scenario_index)?.months.first()?;
            let derive_params = lead.valuation.assumptions.discount_derive.as_ref()?;
            let jac = resolve_derive_discount_jacobian(
                derive_params,
                &m0.yield_curve,
                self.credit_spreads.as_ref(),
                inputs.alm_month,
            )
            .ok()?;

            let mut bounds = UlCellHorizonBounds::default();
            for p in group {
                bounds.extend_with_policy(p.entry, p.product.maturity_age, max_months);
            }
            let (_ts_id, table_set) = self
                .get_or_build_gpu_table_set_for_kernel(
                    &[lead.entry],
                    &[bounds],
                    inputs.inner_loop_configs,
                    &lead.valuation.basis_name,
                    KernelId::UlStandardGreeks,
                    None,
                )
                .ok()?;

            let lead_exp =
                extract_gpu_expense_charges(Some(lead.product), lead.entry.state.policy_month);
            let cell = GpuCellTableInput {
                mortality_table: &table_set.mortality_table,
                aux: table_set.aux.as_refs(),
                coi_discount_rate_monthly: build_gpu_coi_discount_rate_monthly(Some(lead.product)),
                expense_rate_monthly: lead_exp.percent_of_av_monthly,
            };
            let cells = [cell];

            let mut canon_policies: Vec<UlPolicyInputF64> = Vec::with_capacity(group.len());
            for p in group {
                let loan_util = loan_utilization_rate_for_entry(
                    p.entry,
                    inputs.inner_loop_configs,
                    &p.valuation.basis_name,
                );
                let mut snap = build_policy_snapshot(
                    p.entry,
                    Some(p.product),
                    p.premium_per_payment,
                    p.payment_interval,
                    0,
                    0.0,
                    loan_util,
                );
                // Current-basis duration pass credits `m0.risk_free_rate` directly
                // without a `guaranteed_rate_monthly` floor (NAAR still discounts at
                // `cell.coi_discount_rate_monthly`).
                snap.input.guaranteed_rate_monthly = 0.0;
                snap.input.weight = adjust_reserve_to_valuation_date(
                    1.0,
                    valuation_monthly_rate(&p.valuation.assumptions, None),
                    p.fractional_months,
                ) * p.entry.state.inforce;
                canon_policies.push(snap.input);
            }

            let krd_res: UlKrdDualNcfResult = {
                #[cfg(feature = "gpu")]
                let ran_gpu =
                    if dispatcher.has_gpu() && actuarial_math::gpu::gpu_context_info().is_some() {
                        let gpu_policies: Vec<actuarial_math::gpu::GpuPolicyInput> = canon_policies
                            .iter()
                            .map(UlPolicyInputF64::to_gpu_f32)
                            .collect();
                        Some(actuarial_math::gpu::run_ul_krd_dual_ncf_gpu(
                            &gpu_policies,
                            &cells,
                            max_months,
                            1.0,
                            r_cred_m,
                            &tenor_tangents,
                            proximity_eps,
                        ))
                    } else {
                        None
                    };
                #[cfg(not(feature = "gpu"))]
                let ran_gpu: Option<Result<UlKrdDualNcfResult, String>> = {
                    let _ = dispatcher;
                    None
                };

                match ran_gpu {
                    Some(Ok(r)) => r,
                    Some(Err(e)) => {
                        tracing::warn!(
                            block = %inputs.block_id,
                            error = %e,
                            "UL curve-coupled KRD GPU chunk run failed; falling back to bump-and-revalue"
                        );
                        return None;
                    }
                    None => match run_ul_krd_dual_ncf_cpu(
                        &canon_policies,
                        &cells,
                        max_months,
                        1.0,
                        r_cred_m,
                        &tenor_tangents,
                        proximity_eps,
                    ) {
                        Ok(r) => r,
                        Err(e) => {
                            tracing::warn!(
                                block = %inputs.block_id,
                                error = %e,
                                "UL curve-coupled KRD CPU chunk run failed; falling back to bump-and-revalue"
                            );
                            return None;
                        }
                    },
                }
            };

            total_projections += group.len() * krd_res.chunk_count;
            any_jump_events = any_jump_events.saturating_add(krd_res.jump_events);
            if any_jump_events > 0 {
                break;
            }

            let mut d_df = vec![0.0_f64; tenors.len()];
            for m in 0..(max_months as usize) {
                let df = jac.discount_factor_and_partials_into(m as u32, &mut d_df);
                let cf = -krd_res.primal_ncf[m];
                total_pv += cf * df;
                for (k, dpv_k) in total_dpv.iter_mut().enumerate() {
                    let d_cf = -krd_res.d_ncf_by_tenor[k][m];
                    *dpv_k += d_cf * df + cf * d_df[k];
                }
            }
        }

        if any_jump_events > 0 {
            inputs.collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::KernelFallback,
                context: DiagnosticContext::alm(inputs.block_id, inputs.alm_month),
                message: format!(
                    "ul_ad_discontinuity_bump_fallback: curve-coupled UL KRD on block '{}' \
                     detected {any_jump_events} jump event(s); falling back to BumpAndRevalue",
                    inputs.block_id
                ),
            });
            let bump = self.block_key_rate_durations(policies, inputs, cfg.shift_bp)?;
            let pv_base = bump.tenors.first().map_or(0.0, |(_, acc)| acc.pv_base);
            let key_rate = bump.resolve(cfg.dy());
            if key_rate.is_empty() {
                return None;
            }
            return Some(AdKeyRateDurations {
                key_rate,
                pv_base,
                projections: bump.projections,
                dropped_policies: bump.dropped_policies,
                fell_back_to_bump: true,
            });
        }

        if !total_pv.is_finite() || total_pv <= 0.0 || total_dpv.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let inv_neg_pv = -1.0 / total_pv;
        let key_rate = tenors
            .into_iter()
            .zip(total_dpv)
            .map(|(t, dp)| (t, dp * inv_neg_pv))
            .collect();
        Some(AdKeyRateDurations {
            key_rate,
            pv_base: total_pv,
            projections: total_projections,
            dropped_policies: 0,
            fell_back_to_bump: false,
        })
    }

    /// Single-pass forward-mode AD Key-Rate Durations for cash-flow-invariant UL
    /// blocks using [`SpotCurveJacobian`] (`1` projection per policy vs `2K + 1`).
    ///
    /// Verifies per-policy that `PV(-ncf)` matches the valuation's reserve (same
    /// selection and `floor_at_zero` as [`Self::project_policy_duration_with_engine`])
    /// and that an active zero floor cannot bind on a `±shift_bp` leg; otherwise
    /// emits a `KernelFallback` warning and falls back to `BumpAndRevalue`.
    /// Any policies dropped (missing Jacobian, failed projection, non-positive PV)
    /// are surfaced via a `Warning` `EffectiveDurationSkipped` diagnostic.
    fn block_key_rate_durations_ad(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        inputs: &DurationPassInputs<'_, '_>,
        cfg: KeyRateConfig,
    ) -> Option<AdKeyRateDurations> {
        let scenario_index = 0;
        let tenors: Vec<u32> = policies
            .first()
            .and_then(|p| p.scenarios.get(scenario_index))
            .and_then(|s| s.months.first())
            .map(|m| m.yield_curve.iter().map(|&(t, _)| t).collect())?;
        if tenors.is_empty() {
            return None;
        }

        let mut jacobians: HashMap<&str, Option<SpotCurveJacobian>> = HashMap::new();
        for p in policies {
            let key = p.entry.product_key.as_str();
            if jacobians.contains_key(key) {
                continue;
            }
            let jac = p
                .scenarios
                .get(scenario_index)
                .and_then(|s| s.months.first())
                .and_then(|m0| {
                    let params = p.valuation.assumptions.discount_derive.as_ref()?;
                    resolve_derive_discount_jacobian(
                        params,
                        &m0.yield_curve,
                        self.credit_spreads.as_ref(),
                        inputs.alm_month,
                    )
                    .ok()
                });
            jacobians.insert(key, jac);
        }

        #[derive(Clone, Copy)]
        enum AdDropReason {
            MissingScenario,
            MissingJacobian,
            ProjectionFailed,
            MissingDuration,
            MissingNetCashFlows,
            NonPositiveOrNonFinitePv,
        }
        enum AdFallbackReason {
            ReserveMismatch {
                product_key: String,
                pv_ncf: f64,
                reserve_pv: f64,
            },
            ZeroFloorBinding {
                product_key: String,
                pv_base: f64,
            },
        }
        enum AdPolicyOutcome {
            Contributed(f64, Vec<f64>),
            Dropped(AdDropReason),
            NeedsBumpFallback(AdFallbackReason),
        }

        let dy = cfg.dy();
        let inner_engine = self.inner_loop_engine();
        let eval_policy = |p: &DurationPassPolicy<'_, '_>| -> (usize, AdPolicyOutcome) {
            let Some(scenario) = p.scenarios.get(scenario_index) else {
                return (0, AdPolicyOutcome::Dropped(AdDropReason::MissingScenario));
            };
            let key = p.entry.product_key.as_str();
            let Some(jac) = jacobians.get(key).and_then(Option::as_ref) else {
                return (0, AdPolicyOutcome::Dropped(AdDropReason::MissingJacobian));
            };
            let mut assumptions = scenario_assumptions_with(
                p.product,
                p.valuation,
                ScenarioView::Base(scenario),
                p.vul_blend.as_ref(),
            );
            assumptions.accumulate_liability_duration = true;
            assumptions.emit_net_cash_flows = true;
            assumptions.discount_source = Some(DiscountSource::Curve(jac.spot_curve().clone()));
            let valuation = scenario_valuation_for(assumptions, p.valuation);
            let Ok(inner_result) = inner_engine.project_inner_loop_with_face_amount_recipe_aware(
                &p.entry.state,
                p.product,
                &valuation,
                p.premium_per_payment,
                p.payment_interval,
                p.entry.overrides.face_amount,
                self.at_issue_solve_injection(
                    &inner_engine,
                    &p.entry.product_key,
                    p.product,
                    &valuation,
                    p.premium_per_payment,
                    p.payment_interval,
                    p.entry.overrides.face_amount,
                    p.entry.state.issue_year,
                    true,
                )
                .as_deref(),
            ) else {
                return (1, AdPolicyOutcome::Dropped(AdDropReason::ProjectionFailed));
            };
            if inner_result.liability_duration.is_none() {
                return (1, AdPolicyOutcome::Dropped(AdDropReason::MissingDuration));
            }
            let Some(ncf) = inner_result.net_cash_flows else {
                return (
                    1,
                    AdPolicyOutcome::Dropped(AdDropReason::MissingNetCashFlows),
                );
            };
            let scale = adjust_reserve_to_valuation_date(
                1.0,
                valuation_monthly_rate(&p.valuation.assumptions, None),
                p.fractional_months,
            ) * p.entry.state.inforce;
            let cfs: Vec<(u32, f64)> = ncf
                .iter()
                .enumerate()
                .map(|(t, &cf)| (t as u32, -cf * scale))
                .collect();
            let (pv_base, partials) = jac.key_rate_partials_from_cash_flows(&cfs);

            // Match `project_policy_duration_with_engine`: verify that the
            // valuation's actual reserve equals `PV(-ncf)`.
            let reserve = if inner_result.breakdown.is_some() {
                inner_result.reserve
            } else {
                let raw = (p.valuation.reserve_fn)(&inner_result.accumulator);
                if p.valuation.floor_at_zero {
                    raw.max(0.0)
                } else {
                    raw
                }
            };
            let expected_pv = reserve * scale;

            if !pv_base.is_finite()
                || !expected_pv.is_finite()
                || partials.iter().any(|(_, dp)| !dp.is_finite())
            {
                return (
                    1,
                    AdPolicyOutcome::Dropped(AdDropReason::NonPositiveOrNonFinitePv),
                );
            }
            if expected_pv <= 0.0 && pv_base <= 0.0 {
                return (
                    1,
                    AdPolicyOutcome::Dropped(AdDropReason::NonPositiveOrNonFinitePv),
                );
            }
            if (expected_pv - pv_base).abs() > 1e-5 * expected_pv.abs().max(pv_base.abs()).max(1.0)
            {
                return (
                    1,
                    AdPolicyOutcome::NeedsBumpFallback(AdFallbackReason::ReserveMismatch {
                        product_key: p.entry.product_key.clone(),
                        pv_ncf: pv_base,
                        reserve_pv: expected_pv,
                    }),
                );
            }
            if pv_base <= 0.0 {
                return (
                    1,
                    AdPolicyOutcome::Dropped(AdDropReason::NonPositiveOrNonFinitePv),
                );
            }
            if valuation_has_zero_floor(p.valuation)
                && partials
                    .iter()
                    .any(|&(_, dp)| pv_base - dp.abs() * (1.1 * dy) <= 0.0)
            {
                return (
                    1,
                    AdPolicyOutcome::NeedsBumpFallback(AdFallbackReason::ZeroFloorBinding {
                        product_key: p.entry.product_key.clone(),
                        pv_base,
                    }),
                );
            }
            let vals: Vec<f64> = partials.into_iter().map(|(_, dp)| dp).collect();
            (1, AdPolicyOutcome::Contributed(pv_base, vals))
        };

        let per_policy: Vec<(usize, AdPolicyOutcome)> = if inputs.parallel {
            policies.par_iter().map(eval_policy).collect()
        } else {
            policies.iter().map(eval_policy).collect()
        };

        let mut projections = 0usize;
        let mut total_pv = 0.0_f64;
        let mut total_dpv = vec![0.0_f64; tenors.len()];
        let mut missing_scenario = 0usize;
        let mut missing_jacobian = 0usize;
        let mut projection_failed = 0usize;
        let mut missing_duration = 0usize;
        let mut missing_net_cash_flows = 0usize;
        let mut non_positive_pv = 0usize;
        let mut fallback_trigger: Option<AdFallbackReason> = None;

        for (projs, outcome) in per_policy {
            projections += projs;
            match outcome {
                AdPolicyOutcome::Contributed(pv, dpv) if dpv.len() == tenors.len() => {
                    total_pv += pv;
                    for (acc, v) in total_dpv.iter_mut().zip(dpv) {
                        *acc += v;
                    }
                }
                AdPolicyOutcome::Contributed(_, _) => {
                    non_positive_pv += 1;
                }
                AdPolicyOutcome::Dropped(reason) => match reason {
                    AdDropReason::MissingScenario => missing_scenario += 1,
                    AdDropReason::MissingJacobian => missing_jacobian += 1,
                    AdDropReason::ProjectionFailed => projection_failed += 1,
                    AdDropReason::MissingDuration => missing_duration += 1,
                    AdDropReason::MissingNetCashFlows => missing_net_cash_flows += 1,
                    AdDropReason::NonPositiveOrNonFinitePv => non_positive_pv += 1,
                },
                AdPolicyOutcome::NeedsBumpFallback(reason) => {
                    if fallback_trigger.is_none() {
                        fallback_trigger = Some(reason);
                    }
                }
            }
        }

        if let Some(reason) = fallback_trigger {
            let (tag, detail, product_key) = match reason {
                AdFallbackReason::ReserveMismatch {
                    product_key,
                    pv_ncf,
                    reserve_pv,
                } => (
                    "ad_krd_reserve_mismatch_fallback",
                    format!("reserve PV ({reserve_pv:.6}) differs from PV(-ncf) ({pv_ncf:.6})"),
                    product_key,
                ),
                AdFallbackReason::ZeroFloorBinding {
                    product_key,
                    pv_base,
                } => (
                    "ad_krd_zero_floor_fallback",
                    format!(
                        "zero floor may bind on a ±{} bp shifted leg (base PV={pv_base:.6})",
                        cfg.shift_bp
                    ),
                    product_key,
                ),
            };
            let msg = format!(
                "AdSinglePass KRD falling back to BumpAndRevalue on block '{}' product '{}' \
                 ({detail}) ({tag})",
                inputs.block_id, product_key
            );
            tracing::warn!(
                block = %inputs.block_id,
                month = inputs.alm_month,
                product = %product_key,
                "{msg}"
            );
            inputs.collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::KernelFallback,
                context: DiagnosticContext::alm(inputs.block_id, inputs.alm_month),
                message: msg,
            });
            let bump = self.block_key_rate_durations(policies, inputs, cfg.shift_bp)?;
            let pv_base = bump.tenors.first().map_or(0.0, |(_, acc)| acc.pv_base);
            let key_rate = bump.resolve(cfg.dy());
            if key_rate.is_empty() {
                return None;
            }
            return Some(AdKeyRateDurations {
                key_rate,
                pv_base,
                projections: bump.projections,
                dropped_policies: bump.dropped_policies,
                fell_back_to_bump: true,
            });
        }

        let dropped_total = missing_scenario
            + missing_jacobian
            + projection_failed
            + missing_duration
            + missing_net_cash_flows
            + non_positive_pv;
        if dropped_total > 0 {
            let all_dropped_note = if !total_pv.is_finite() || total_pv <= 0.0 {
                "; no KRD reported"
            } else {
                ""
            };
            let msg = format!(
                "krd_policies_dropped: AdSinglePass KRD on block '{}' dropped \
                 {dropped_total}/{} policy(ies) (missing_scenario={missing_scenario}, \
                 missing_jacobian={missing_jacobian}, projection_failed={projection_failed}, \
                 missing_duration={missing_duration}, \
                 missing_net_cash_flows={missing_net_cash_flows}, \
                 non_positive_pv={non_positive_pv}){all_dropped_note}",
                inputs.block_id,
                policies.len(),
            );
            tracing::warn!(
                block = %inputs.block_id,
                month = inputs.alm_month,
                dropped = dropped_total,
                total = policies.len(),
                "{msg}"
            );
            inputs.collector.record(Diagnostic {
                severity: Severity::Warning,
                category: DiagnosticCategory::EffectiveDurationSkipped,
                context: DiagnosticContext::alm(inputs.block_id, inputs.alm_month),
                message: msg,
            });
        }

        if !total_pv.is_finite() || total_pv <= 0.0 {
            if dropped_total == 0 && !policies.is_empty() {
                inputs.collector.record(Diagnostic {
                    severity: Severity::Warning,
                    category: DiagnosticCategory::EffectiveDurationSkipped,
                    context: DiagnosticContext::alm(inputs.block_id, inputs.alm_month),
                    message: format!(
                        "krd_no_positive_pv: AdSinglePass KRD on block '{}' produced non-positive \
                         or non-finite aggregate PV ({total_pv}); no KRD reported",
                        inputs.block_id
                    ),
                });
            }
            return None;
        }
        let inv_neg_pv = -1.0 / total_pv;
        let key_rate = tenors
            .into_iter()
            .zip(total_dpv)
            .map(|(t, dp)| (t, dp * inv_neg_pv))
            .collect();
        Some(AdKeyRateDurations {
            key_rate,
            pv_base: total_pv,
            projections,
            dropped_policies: dropped_total,
            fell_back_to_bump: false,
        })
    }

    /// Whether the par-shift effective leg may run for this firing (REQ-419,
    /// REQ-420). Refusal is per firing, not per policy: a block whose bases
    /// disagree would otherwise report a duration built from an unstated
    /// subset. One Warning names the first basis that failed and why.
    pub(super) fn effective_leg_eligible(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        inputs: &DurationPassInputs<'_, '_>,
    ) -> bool {
        for p in policies {
            let a = &p.valuation.assumptions;
            // Guard 1: only `derive_from_yield` lets a scenario's own curve
            // reach the discounting; `curves_per_step` takes precedence in
            // `per_scenario_discount`, so it disqualifies even when a derive
            // spec is also present.
            if a.discount_curves_per_step.is_some() || a.discount_derive.is_none() {
                inputs.collector.effective_duration_skipped(
                    inputs.block_id,
                    inputs.alm_month,
                    &p.valuation.basis_name,
                    "the basis does not discount `derive_from_yield`, so a shifted scenario \
                     would move the cash flows and not the discount factors",
                );
                return false;
            }
            // Guard 2: the differenced value must track the cash flows.
            if let Some(recipe) = &p.valuation.recipe
                && !recipe.is_cash_flow_linear()
            {
                inputs.collector.effective_duration_skipped(
                    inputs.block_id,
                    inputs.alm_month,
                    &p.valuation.basis_name,
                    "the basis reports a floored, selected or aggregated reserve rather than \
                     the prospective PV of net liability cash flows, and the difference of \
                     two maxima is not a derivative",
                );
                return false;
            }
        }
        true
    }

    /// The two par-shifted views for one scenario index, keyed by product key
    /// — built **once per key**, not once per policy (REQ-414). Policies
    /// sharing a product key share a hoisted scenario set, so they share its
    /// shifted pair with zero `GeneratedScenario` clones.
    pub(super) fn shifted_sets_for_scenario<'p>(
        policies: &'p [DurationPassPolicy<'p, '_>],
        scenario_index: usize,
        par_shift_bp: f64,
    ) -> HashMap<&'p str, (ShockedScenario<'p>, ShockedScenario<'p>)> {
        let mut sets: HashMap<&str, _> = HashMap::new();
        for p in policies {
            let key = p.entry.product_key.as_str();
            if sets.contains_key(key) {
                continue;
            }
            if let Some(scenario) = p.scenarios.get(scenario_index) {
                sets.insert(key, par_shifted_pair(scenario, par_shift_bp));
            }
        }
        sets
    }

    /// The policies the pass projects: in force, on a product whose inner-loop
    /// config is stochastic and fires this month, with a `best_estimate`
    /// valuation and a hoisted scenario set (design §2.1).
    pub(super) fn duration_pass_policies<'p, 'a>(
        &'p self,
        inputs: &DurationPassInputs<'p, 'a>,
    ) -> Vec<DurationPassPolicy<'p, 'a>> {
        inputs
            .policies
            .iter()
            .filter(|entry| entry.state.is_inforce())
            .filter_map(|entry| {
                let inner_config = inputs.inner_loop_configs.get(&entry.product_key)?;
                if inner_config.stochastic.is_none()
                    || !inner_config
                        .frequency
                        .should_fire_for(inputs.alm_month, entry.state.policy_month)
                {
                    return None;
                }
                let valuation = inner_config
                    .valuations
                    .iter()
                    .find(|v| v.basis_name == BEST_ESTIMATE_BASIS)?;
                let scenarios = inputs.stochastic_scenarios.get(&entry.product_key)?;
                let product = self
                    .products
                    .get(&entry.product_key)
                    .and_then(|p| p.as_universal_life())?;
                // Same premium schedule and calendar adjustment as the reserve walk.
                let premium_mode = entry
                    .overrides
                    .premium_mode
                    .unwrap_or(product.premium_mode)
                    .max(1);
                let fractional_months = if inputs.alm_month == 0 {
                    0.0
                } else {
                    let snap_idx =
                        next_monthiversary_index(entry.issue_date, inputs.valuation_date);
                    fractional_month_offset(entry.issue_date, snap_idx, inputs.valuation_date)
                };
                Some(DurationPassPolicy {
                    entry,
                    product,
                    valuation,
                    scenarios: scenarios.as_slice(),
                    premium_per_payment: entry.overrides.annual_premium / premium_mode as f64,
                    payment_interval: 12 / premium_mode,
                    fractional_months,
                    vul_blend: VulBlend::for_policy(entry, product),
                })
            })
            .collect()
    }

    /// The block duration under one hoisted scenario (design §1.2), or `None`
    /// when no policy contributed. The per-policy walk runs on the Rayon pool
    /// when `parallel`; the pairs are folded in policy order either way, so
    /// the two seams agree bitwise (NFR-003).
    pub(super) fn block_duration_under_scenario(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        scenario_index: usize,
        alm_month: u32,
        parallel: bool,
    ) -> Option<f64> {
        self.block_stats_under_scenario(policies, scenario_index, alm_month, parallel, None)
            .macaulay
    }

    /// Both block statistics under one hoisted scenario. With `effective` set,
    /// each policy is projected three times — the scenario as generated and its
    /// two par-shifted clones — and the three PV sums are accumulated beside
    /// the Macaulay weighting (stochastic-effective-duration REQ-411).
    ///
    /// The shifted pair is built once per product key for this scenario index
    /// and borrowed by every policy on that key (REQ-414). The per-policy walk
    /// runs on the Rayon pool when `parallel`; the contributions are folded in
    /// policy order either way, so the two seams agree bitwise (NFR-403).
    pub(super) fn block_stats_under_scenario(
        &self,
        policies: &[DurationPassPolicy<'_, '_>],
        scenario_index: usize,
        alm_month: u32,
        parallel: bool,
        effective: Option<&EffectiveDurationConfig>,
    ) -> BlockScenarioStats {
        let shifted = effective
            .map(|cfg| Self::shifted_sets_for_scenario(policies, scenario_index, cfg.par_shift_bp));

        // Precompute per-scenario discount curves once per product key (and for
        // down/up par-shifted legs when effective duration is enabled), avoiding
        // repeated par-to-spot bootstrapping on every policy.
        type ResolvedDiscount = Option<Option<DiscountSource>>;
        let mut base_discounts: HashMap<&str, ResolvedDiscount> = HashMap::new();
        let mut shifted_discounts: HashMap<&str, (ResolvedDiscount, ResolvedDiscount)> =
            HashMap::new();
        for p in policies {
            let key = p.entry.product_key.as_str();
            if !base_discounts.contains_key(key)
                && let Some(scenario) = p.scenarios.get(scenario_index)
            {
                base_discounts.insert(
                    key,
                    self.per_scenario_discount(
                        p.valuation,
                        ScenarioView::Base(scenario),
                        alm_month,
                    )
                    .ok(),
                );
            }
            if let Some(sets) = &shifted
                && !shifted_discounts.contains_key(key)
                && let Some((down, up)) = sets.get(key)
            {
                let ds_down = self
                    .per_scenario_discount(p.valuation, down.as_view(), alm_month)
                    .ok();
                let ds_up = self
                    .per_scenario_discount(p.valuation, up.as_view(), alm_month)
                    .ok();
                shifted_discounts.insert(key, (ds_down, ds_up));
            }
        }

        let inner_engine = self.inner_loop_engine();
        let eval_policy = |p: &DurationPassPolicy<'_, '_>| -> Option<PolicyScenarioStats> {
            let key = p.entry.product_key.as_str();
            let scenario = p.scenarios.get(scenario_index)?;
            let base_ds = base_discounts.get(key).and_then(Option::as_ref)?;
            let (pv_base, macaulay) = self.project_under_scenario_with(
                &inner_engine,
                p,
                ScenarioView::Base(scenario),
                base_ds.as_ref(),
            )?;
            let shifted_pair = shifted.as_ref().and_then(|sets| sets.get(key));
            let shifted_obs = shifted_pair.and_then(|(down, up)| {
                let (ds_down, ds_up) = shifted_discounts.get(key)?;
                let ds_down = ds_down.as_ref()?;
                let ds_up = ds_up.as_ref()?;
                let (pv_rates_down, _) = self.project_under_scenario_with(
                    &inner_engine,
                    p,
                    down.as_view(),
                    ds_down.as_ref(),
                )?;
                let (pv_rates_up, _) = self.project_under_scenario_with(
                    &inner_engine,
                    p,
                    up.as_view(),
                    ds_up.as_ref(),
                )?;
                Some((pv_rates_down, pv_rates_up))
            });
            Some(PolicyScenarioStats {
                pv_base,
                macaulay,
                shifted: shifted_obs,
            })
        };

        let stats: Vec<Option<PolicyScenarioStats>> = if parallel {
            policies.par_iter().map(eval_policy).collect()
        } else {
            policies.iter().map(eval_policy).collect()
        };

        let mut mac = LiabilityDurationAccumulator::default();
        let mut eff = EffectivePvAccumulator::default();
        for s in stats.into_iter().flatten() {
            mac.observe(BEST_ESTIMATE_BASIS, Some(s.macaulay), s.pv_base);
            if let Some((down, up)) = s.shifted {
                eff.observe(s.pv_base, down, up);
            }
        }
        // The two accumulators see the same policies under the same skip rule,
        // so their denominators agree unless a shifted leg dropped a policy.
        debug_assert!(
            eff.pv_base <= mac.pv_weight * (1.0 + 1e-12),
            "effective base {} exceeds the Macaulay weight {}",
            eff.pv_base,
            mac.pv_weight
        );

        BlockScenarioStats {
            macaulay: mac.resolve(),
            effective: effective.and_then(|cfg| eff.resolve(cfg.dy())),
        }
    }

    /// One policy's inforce-scaled, valuation-adjusted PV and Macaulay
    /// duration under one scenario — the pair the block accumulator weights
    /// (REQ-201, REQ-208). The projection reuses the stochastic reserve path's
    /// scenario assumptions (REQ-206) with duration accumulation on and the
    /// scenario's own discount curve (REQ-205). `None` when the projection
    /// fails, yields no duration, or the discount cannot be resolved — the
    /// policy is omitted from this scenario (REQ-207).
    ///
    /// The scenario is passed in rather than indexed so the same function
    /// serves the hoisted scenario for the base leg and a par-shifted clone for
    /// each effective leg: the three differ in the scenario and in nothing else
    /// (stochastic-effective-duration REQ-417).
    pub(super) fn project_under_scenario(
        &self,
        p: &DurationPassPolicy<'_, '_>,
        scenario: ScenarioView<'_>,
        alm_month: u32,
    ) -> Option<(f64, f64)> {
        let ds = self
            .per_scenario_discount(p.valuation, scenario, alm_month)
            .ok()?;
        let inner_engine = self.inner_loop_engine();
        self.project_under_scenario_with(&inner_engine, p, scenario, ds.as_ref())
    }

    fn project_under_scenario_with(
        &self,
        inner_engine: &flexible_engine::FlexibleProductEngine,
        p: &DurationPassPolicy<'_, '_>,
        scenario: ScenarioView<'_>,
        discount: Option<&DiscountSource>,
    ) -> Option<(f64, f64)> {
        let mut assumptions =
            scenario_assumptions_with(p.product, p.valuation, scenario, p.vul_blend.as_ref());
        assumptions.accumulate_liability_duration = true;
        if let Some(ds) = discount {
            assumptions.discount_source = Some(ds.clone());
        }
        self.project_policy_duration_with_engine(inner_engine, p, assumptions)
    }

    /// One policy's contribution to one scenario: the base leg always, the two
    /// par-shifted legs when `shifted` is supplied.
    ///
    /// A policy whose base leg fails contributes to neither statistic. A policy
    /// whose base leg succeeds but whose shifted legs do not still contributes
    /// its Macaulay pair (REQ-416) — dropping it from the Macaulay weighting
    /// because an *effective* leg failed would let a diagnostic move the value
    /// R6 consumes.
    #[allow(dead_code)]
    pub(super) fn policy_stats_under_scenario(
        &self,
        p: &DurationPassPolicy<'_, '_>,
        scenario_index: usize,
        alm_month: u32,
        shifted: Option<&(ShockedScenario<'_>, ShockedScenario<'_>)>,
    ) -> Option<PolicyScenarioStats> {
        let scenario = p.scenarios.get(scenario_index)?;
        let (pv_base, macaulay) =
            self.project_under_scenario(p, ScenarioView::Base(scenario), alm_month)?;
        let shifted = shifted.and_then(|(down, up)| {
            let (pv_rates_down, _) = self.project_under_scenario(p, down.as_view(), alm_month)?;
            let (pv_rates_up, _) = self.project_under_scenario(p, up.as_view(), alm_month)?;
            Some((pv_rates_down, pv_rates_up))
        });
        Some(PolicyScenarioStats {
            pv_base,
            macaulay,
            shifted,
        })
    }

    /// Project one policy under `assumptions` and return its inforce-scaled,
    /// valuation-adjusted PV and Macaulay duration; `None` when the
    /// projection fails or yields no duration. Shared by the per-scenario
    /// and the deterministic legs so they weight identically.
    fn project_policy_duration_with_engine(
        &self,
        inner_engine: &flexible_engine::FlexibleProductEngine,
        p: &DurationPassPolicy<'_, '_>,
        assumptions: FlexibleAssumptions<'_>,
    ) -> Option<(f64, f64)> {
        let valuation = scenario_valuation_for(assumptions, p.valuation);

        let inner_result = inner_engine
            .project_inner_loop_with_face_amount_recipe_aware(
                &p.entry.state,
                p.product,
                &valuation,
                p.premium_per_payment,
                p.payment_interval,
                p.entry.overrides.face_amount,
                self.at_issue_solve_injection(
                    inner_engine,
                    &p.entry.product_key,
                    p.product,
                    &valuation,
                    p.premium_per_payment,
                    p.payment_interval,
                    p.entry.overrides.face_amount,
                    p.entry.state.issue_year,
                    true,
                )
                .as_deref(),
            )
            .ok()?;
        let duration = inner_result.liability_duration?;

        // Same reserve selection as the stochastic reserve loop: recipe bases
        // carry the recipe reserve; legacy/PV bases evaluate the basis fn.
        let reserve = if inner_result.breakdown.is_some() {
            inner_result.reserve
        } else {
            let raw = (p.valuation.reserve_fn)(&inner_result.accumulator);
            if p.valuation.floor_at_zero {
                raw.max(0.0)
            } else {
                raw
            }
        };
        let adjusted = adjust_reserve_to_valuation_date(
            reserve,
            valuation_monthly_rate(&p.valuation.assumptions, None),
            p.fractional_months,
        );
        Some((adjusted * p.entry.state.inforce, duration))
    }

    /// The discount source for one scenario (design §2.4): `derive_from_yield`
    /// bootstraps the scenario's valuation-date par curve plus the graded
    /// spread at `alm_month`; `curves_per_step` selects the firing month's
    /// curve as the deterministic firing does; any other spec keeps the
    /// basis's configured source (`None` here — the scenario moves the cash
    /// flows, not the curve).
    pub(super) fn per_scenario_discount(
        &self,
        valuation: &InnerLoopValuation<'_>,
        scenario: ScenarioView<'_>,
        alm_month: u32,
    ) -> Result<Option<DiscountSource>, String> {
        if let Some(map) = &valuation.assumptions.discount_curves_per_step {
            return map
                .get(&alm_month)
                .map(|curve| Some(DiscountSource::Curve(curve.clone())))
                .ok_or_else(|| {
                    format!("curves_per_step: no spot curve for valuation month {alm_month}")
                });
        }
        let Some(params) = &valuation.assumptions.discount_derive else {
            return Ok(None);
        };
        let month0 = scenario
            .first_month()
            .ok_or_else(|| "derive_from_yield: inner scenario has no months".to_string())?;
        let par_curve = month0.yield_curve_cow();
        resolve_derive_discount(params, &par_curve, self.credit_spreads.as_ref(), alm_month)
            .map(Some)
    }
}

// ── stochastic-effective-duration PR-2: the par-shifted legs ──

/// The two par-shifted non-mutating views of one hoisted scenario: rates down by
/// `par_shift_bp`, rates up by the same (spec `stochastic-effective-duration`
/// REQ-412, design §2.2; spec `dirsa-shock-view` REQ-014).
///
/// The shift lands on every tenor that appears in **any** of the scenario's
/// monthly yield curves — the union, not `months[0]`'s tenors — so a generator
/// whose curve gains or loses a tenor mid-path cannot leave one unshifted and
/// quietly bias the difference.
///
/// `TreasuryRateShock` shifts `risk_free_rate` additively by the shock
/// extrapolated flat to tenor 0 (`short_rate_delta`), preserving the spread
/// between the instantaneous short rate and the shortest finite-tenor yield on
/// CIR/GOES paths without mutating or cloning the hoisted scenario.
pub(super) fn par_shifted_pair<'a>(
    scenario: &'a actuarial_math::scenario::generator::GeneratedScenario,
    par_shift_bp: f64,
) -> (ShockedScenario<'a>, ShockedScenario<'a>) {
    let tenors: Vec<u32> = scenario
        .months
        .iter()
        .flat_map(|m| m.yield_curve.iter().map(|&(t, _)| t))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();

    let shift = |bp: f64| {
        ShockedScenario::with_owned_shock(
            scenario,
            TreasuryRateShock::parallel(format!("par {bp:+} bp"), bp, &tenors),
        )
    };
    (shift(-par_shift_bp), shift(par_shift_bp))
}

/// Basis name whose inner-loop cash-flow projection supplies the liability
/// duration for reinvest-dynamic-strategy R6 targeting (the established
/// best-estimate convention). A run without a basis of this name never tilts
/// on duration — documented in the config reference (REQ-522 fallback).
pub const BEST_ESTIMATE_BASIS: &str = "best_estimate";

/// PV-weighted accumulator for the block liability duration (R6). The
/// weight is each policy's inforce-scaled, valuation-adjusted best-estimate
/// reserve PV; `Σ pv·d / Σ pv` is the duration of the summed CF vector.
#[derive(Default, Clone, Copy)]
pub(super) struct LiabilityDurationAccumulator {
    time_weighted: f64,
    pv_weight: f64,
}

impl LiabilityDurationAccumulator {
    /// Fold one policy's best-estimate firing in. No-op for other bases, a
    /// missing per-policy duration, or a non-positive PV weight (the
    /// duration of a net-asset position is undefined).
    pub(super) fn observe(
        &mut self,
        basis_name: &str,
        liability_duration: Option<f64>,
        pv_weight: f64,
    ) {
        if basis_name != BEST_ESTIMATE_BASIS {
            return;
        }
        if let Some(d) = liability_duration
            && pv_weight > 0.0
        {
            self.time_weighted += pv_weight * d;
            self.pv_weight += pv_weight;
        }
    }

    /// Merge another accumulator (parallel reduction).
    pub(super) fn merge(&mut self, other: Self) {
        self.time_weighted += other.time_weighted;
        self.pv_weight += other.pv_weight;
    }

    /// The PV-weighted block duration, or `None` when no policy contributed.
    pub(super) fn resolve(&self) -> Option<f64> {
        (self.pv_weight > 0.0).then_some(self.time_weighted / self.pv_weight)
    }
}

/// The three PV sums the par-shift effective duration is built from
/// (stochastic-effective-duration design §1.2).
///
/// Deliberately not the `LiabilityDurationAccumulator`: that one carries a
/// time-weighted product and a PV weight, this one carries the same cash flows
/// valued on three rate paths. They observe the same policies under the same
/// skip rule, so `pv_base` here and `pv_weight` there agree — a debug assertion
/// in the pass holds them to it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct EffectivePvAccumulator {
    pub(super) pv_base: f64,
    pub(super) pv_rates_down: f64,
    pub(super) pv_rates_up: f64,
}

impl EffectivePvAccumulator {
    /// Fold one policy's three legs in. No-op for a non-positive base (the
    /// duration of a net-asset position is undefined — the same rule
    /// [`LiabilityDurationAccumulator::observe`] applies) or a non-finite leg.
    pub(super) fn observe(&mut self, pv_base: f64, pv_rates_down: f64, pv_rates_up: f64) {
        if pv_base > 0.0 && pv_rates_down.is_finite() && pv_rates_up.is_finite() {
            self.pv_base += pv_base;
            self.pv_rates_down += pv_rates_down;
            self.pv_rates_up += pv_rates_up;
        }
    }

    /// The block par-shift effective duration, or `None` when no policy
    /// contributed or the ratio is not meaningful.
    ///
    /// Taken on the **sums**, which is the duration of the block's aggregate
    /// cash-flow vector; because `PV_block(x) = Σ_p PV_p(x)` at every shift,
    /// that is identically the `pv_base`-weighted mean of the per-policy
    /// durations (REQ-415).
    pub(super) fn resolve(&self, dy: f64) -> Option<f64> {
        flexible_engine::duration_stats::central_difference_duration(
            self.pv_rates_down,
            self.pv_rates_up,
            self.pv_base,
            dy,
        )
    }
}

/// One policy's contribution to one scenario.
pub(super) struct PolicyScenarioStats {
    /// Inforce-scaled, valuation-adjusted PV under the scenario as generated.
    pub(super) pv_base: f64,
    /// Macaulay liability duration on that same walk, in years.
    pub(super) macaulay: f64,
    /// `(pv_rates_down, pv_rates_up)` — `None` when the effective leg is off
    /// for this firing or either shifted projection failed (REQ-416). The
    /// Macaulay contribution above stands either way, which is what keeps the
    /// written duration untouched by this feature (NFR-401).
    pub(super) shifted: Option<(f64, f64)>,
}

/// What one scenario contributed to each running mean.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct BlockScenarioStats {
    /// PV-weighted block Macaulay duration; `None` ⇒ the scenario is skipped
    /// and not counted (REQ-207).
    pub(super) macaulay: Option<f64>,
    /// Block par-shift effective duration; `None` ⇒ this scenario contributes
    /// to the Macaulay mean only.
    pub(super) effective: Option<f64>,
}

/// Both statistics one firing's duration pass produced
/// (stochastic-effective-duration design §1.3).
pub(super) struct DurationPassOutcome {
    /// The Macaulay statistic — the one R6 consumes, unchanged by this feature.
    pub(super) macaulay: StochasticDurationOutcome,
    /// The par-shift effective statistic; `None` when the leg was unconfigured,
    /// refused by a guard, or contributed to by no scenario.
    ///
    /// Surfaced by the `ParShiftEffectiveDurationResolved` diagnostic and by
    /// nothing else: the statistic is observational and must never reach the
    /// write-back (NFR-401).
    pub(super) effective: Option<StochasticDurationOutcome>,
}

// ── key-rate-duration PR-1: the single-tenor par shift ──

/// The two key-rate-shifted non-mutating views of one scenario: the named par
/// tenor moved down and up by `shift_bp`, every other node untouched (spec
/// `key-rate-duration` REQ-501; spec `dirsa-shock-view` REQ-014).
///
/// **The tent is not built here.** Shifting one node and letting
/// `bootstrap_par_to_spot`'s linear interpolation do the rest *is* the tent:
/// a point between the shocked node and its neighbour picks up a linearly
/// decaying share, a point past the neighbour picks up none. The ends are
/// **plateaus**, not tents — `interpolate_linear_months` flat-extrapolates below
/// the first node and above the last, so the shortest tenor's shock carries
/// every shorter point and the longest tenor's carries every longer one
/// (REQ-503).
///
/// **The short rate (D-3).** `TreasuryRateShock::short_rate_delta` shifts each
/// month's `risk_free_rate` additively by the shock extrapolated flat to tenor
/// 0 — `±Δy` when the shocked node *is* the shortest tenor and unchanged
/// otherwise. That makes the six single-node shocks sum to one parallel shock
/// (REQ-504), and through it makes `Σ Dur_k ≈ Dur_parallel` an identity rather
/// than a coincidence.
pub(super) fn key_rate_shifted_pair<'a>(
    scenario: &'a actuarial_math::scenario::generator::GeneratedScenario,
    tenor_months: u32,
    shift_bp: f64,
) -> (ShockedScenario<'a>, ShockedScenario<'a>) {
    let shift = |bp: f64| {
        ShockedScenario::with_owned_shock(
            scenario,
            TreasuryRateShock::key_rate(
                format!("{tenor_months}mo KRD {bp:+} bp"),
                tenor_months,
                bp,
            ),
        )
    };
    (shift(-shift_bp), shift(shift_bp))
}

/// The key-rate duration vector for one firing: one entry per par tenor, in
/// years (spec `key-rate-duration` REQ-511).
///
/// Each tenor carries its **own** `EffectivePvAccumulator`, not a shared base
/// sum. The base leg is projected once per policy and observed into every
/// tenor whose two shifted legs also projected (REQ-513) — sharing the
/// projection is the `2K+1` cost saving; sharing the *sum* would leave a tenor
/// whose leg failed dividing a numerator missing that policy by a denominator
/// containing it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct KeyRateDurations {
    /// `(tenor_months, accumulator)`, in the scenario curve's tenor order.
    pub(super) tenors: Vec<(u32, EffectivePvAccumulator)>,
    /// Projections performed, for the cost assertion (REQ-512) and the PR-3
    /// diagnostic's provenance. `2K+1` per contributing policy.
    pub(super) projections: usize,
    /// Number of policies dropped or partially omitted from the KRD pass.
    pub(super) dropped_policies: usize,
}

#[allow(
    dead_code,
    reason = "consumed by PR-3's diagnostic; see KeyRateDurations"
)]
impl KeyRateDurations {
    fn new(tenors: &[u32]) -> Self {
        Self {
            tenors: tenors
                .iter()
                .map(|&t| (t, EffectivePvAccumulator::default()))
                .collect(),
            projections: 0,
            dropped_policies: 0,
        }
    }

    /// The resolved vector: `(tenor_months, duration_years)`, skipping any
    /// tenor to which no policy contributed.
    pub(super) fn resolve(&self, dy: f64) -> Vec<(u32, f64)> {
        self.tenors
            .iter()
            .filter_map(|(t, acc)| acc.resolve(dy).map(|d| (*t, d)))
            .collect()
    }
}

/// Pair the liability and asset key-rate vectors into a **per-tenor hedge gap**,
/// plus the tenors that appear in only one of them.
///
/// The two vectors do not necessarily share a tenor set: the liability's comes
/// from the **scenario's** curve, the asset's from the **portfolio discount**
/// curve, and a run can carry different nodes on each. Silently intersecting
/// them would report a hedge profile with holes in it and no indication that
/// anything was dropped — so unmatched tenors come back separately and are
/// named on the event.
pub(super) fn pair_key_rate_gaps(
    liability: &[(u32, f64)],
    asset: &[(u32, f64)],
) -> (Vec<(u32, f64)>, Vec<u32>) {
    let mut gaps = Vec::new();
    let mut unmatched = Vec::new();
    for &(tenor, l) in liability {
        match asset.iter().find(|(t, _)| *t == tenor) {
            Some((_, a)) => gaps.push((tenor, l - a)),
            None => unmatched.push(tenor),
        }
    }
    for &(tenor, _) in asset {
        if !liability.iter().any(|(t, _)| *t == tenor) {
            unmatched.push(tenor);
        }
    }
    unmatched.sort_unstable();
    unmatched.dedup();
    (gaps, unmatched)
}

/// Result of a liability Key-Rate Duration calculation (`AdSinglePass` or `BumpAndRevalue`).
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct AdKeyRateDurations {
    /// Resolved `(tenor_months, duration_years)` vector in curve tenor order.
    pub(super) key_rate: Vec<(u32, f64)>,
    /// Aggregate base PV summed across contributing policies.
    pub(super) pv_base: f64,
    /// Total inner-loop projections executed (`1` per policy on `AdSinglePass`,
    /// `2K + 1` per policy on `BumpAndRevalue`).
    pub(super) projections: usize,
    /// Number of policies dropped or partially omitted from the KRD pass.
    pub(super) dropped_policies: usize,
    /// `true` when `AdSinglePass` fell back to `BumpAndRevalue` due to curve-coupled UL,
    /// reserve mismatch, zero-floor binding, or jump discontinuity.
    pub(super) fell_back_to_bump: bool,
}

/// Conservative merge of executed [`KeyRateMethod`] provenance across runs/scenarios.
///
/// Returns `Some(KeyRateMethod::BumpAndRevalue)` if any firing executed or fell back
/// to bump-and-revalue, `Some(KeyRateMethod::AdSinglePass)` only when at least one
/// firing resolved and all ran `AdSinglePass`, and `None` when KRD never resolved.
pub fn resolve_executed_krd_method(
    methods: impl IntoIterator<Item = Option<KeyRateMethod>>,
) -> Option<KeyRateMethod> {
    let mut saw_ad = false;
    for m in methods.into_iter().flatten() {
        match m {
            KeyRateMethod::BumpAndRevalue => return Some(KeyRateMethod::BumpAndRevalue),
            KeyRateMethod::AdSinglePass => saw_ad = true,
        }
    }
    saw_ad.then_some(KeyRateMethod::AdSinglePass)
}

/// Whether `valuation` applies a zero floor to the per-policy reserve.
fn valuation_has_zero_floor(valuation: &InnerLoopValuation<'_>) -> bool {
    match &valuation.recipe {
        Some(recipe) => recipe
            .floors
            .stack
            .iter()
            .any(|f| matches!(f, FloorKind::Zero)),
        None => valuation.floor_at_zero,
    }
}

/// Pre-flight check for whether `valuation`'s reserve can diverge from
/// prospective `PV(-ncf)` discounted on the scenario spot curve.
fn ad_krd_reserve_mismatch_reason(valuation: &InnerLoopValuation<'_>) -> Option<&'static str> {
    if let Some(recipe) = &valuation.recipe {
        if !recipe.is_cash_flow_linear() {
            return Some("recipe reserve is not linear in prospective net cash flows");
        }
        if matches!(
            recipe.valuation_premium,
            ValuationPremiumSpec::CashFlowMethod {
                discount_at_naer: true,
                ..
            }
        ) {
            return Some("CashFlowMethod recipe discounts at NAER instead of scenario spot curve");
        }
        if recipe.sr_discount != SrDiscountRule::RecipeValuationPremium {
            return Some("recipe overrides scenario discount curve via sr_discount");
        }
    } else if !reserve_fn_is_standard_net_pv(valuation.reserve_fn.as_ref()) {
        return Some("custom reserve_fn does not equal PV(benefits - premiums)");
    }
    None
}

/// Extra recipe / floor checks for the simplified UL GPU/CPU curve-coupled AD KRD
/// kernel, which aggregates block-level net cash flows with continuing planned
/// premiums and cannot enforce per-policy zero floors or recipe premium overrides.
fn ul_curve_coupled_recipe_unsupported_reason(
    valuation: &InnerLoopValuation<'_>,
) -> Option<&'static str> {
    if valuation_has_zero_floor(valuation) {
        return Some("zero floor requires per-policy bump-and-revalue");
    }
    if let Some(recipe) = &valuation.recipe {
        if !matches!(
            recipe.valuation_premium,
            ValuationPremiumSpec::Continue
                | ValuationPremiumSpec::CashFlowMethod {
                    discount_at_naer: false,
                    ..
                }
        ) {
            return Some("recipe overrides valuation premium schedule");
        }
        if let ProjectionsSpec::Named { paths } = &recipe.projections
            && (paths.len() != 1
                || paths[0].anchor != ProjectionAnchor::AtValuation
                || paths[0].assumption_set.is_some()
                || paths[0].scenario_id.is_some()
                || paths[0].scenario_set.is_some()
                || paths[0].funding.is_some())
        {
            return Some("named recipe projection path has non-standard anchor or overrides");
        }
    }
    None
}

/// Detect whether a UL policy's projected cash flows depend on the shocked yield curve
/// or risk-free rate (`spec/pathwise-ad-greeks` REQ-302, T-503).
///
/// Returns `None` when cash flows are invariant to `TreasuryRateShock` (eligible for
/// single-pass `AdSinglePass` KRD without touching `FlexibleProductEngine`), or
/// `Some(reason)` when curve-coupled crediting requires the tracked `BumpAndRevalue` fallback.
pub(super) fn has_curve_coupled_cash_flows(
    p: &DurationPassPolicy<'_, '_>,
    scenario: &actuarial_math::scenario::generator::GeneratedScenario,
) -> Option<&'static str> {
    if matches!(
        p.valuation.assumptions.earned_rate_spec,
        Some(EarnedRateSpec::Naer { .. })
    ) {
        return Some("earned_rate_spec uses curve-coupled NAER glidepath");
    }
    if p.valuation
        .recipe
        .as_ref()
        .is_some_and(|r| r.nge_crediting.is_some())
    {
        return Some("recipe uses curve-coupled NGE crediting");
    }
    if p.valuation.assumptions.projection_basis == actuarial_math::ProjectionBasis::Guaranteed {
        return None;
    }
    if let Some(ref blend) = p.vul_blend {
        return if blend.under_scenario(ScenarioView::Base(scenario)).is_some() {
            None
        } else {
            Some("VUL policy falls back to risk-free rate proxy returns")
        };
    }
    if p.valuation.assumptions.credited_rate_series.is_some() {
        return None;
    }
    Some("UL Current-basis credited_rate_monthly tracks scenario risk_free_rate")
}

/// Result of a single-pass AD Key-Rate Duration calculation: `(base_pv, krd_vector)`.
pub type AdKeyRateResult = Result<Option<(f64, Vec<(u32, f64)>)>, String>;

/// Compute single-pass forward-mode AD Key-Rate Durations for a fixed-product
/// monthly net cash-flow stream (`(month_offset, net_outflow)`) against a par
/// yield curve using [`SpotCurveJacobian`] (`spec/pathwise-ad-greeks` T-502).
pub fn fixed_cash_flows_key_rate_durations_ad(
    cash_flows: &[(u32, f64)],
    par_curve: &[(u32, f64)],
    coupon_frequency: u32,
) -> AdKeyRateResult {
    let jac = bootstrap_par_to_spot_jacobian(par_curve, coupon_frequency)
        .map_err(|e| format!("fixed AD KRD bootstrap failed: {e}"))?;
    Ok(jac.key_rate_durations_from_cash_flows(cash_flows))
}

/// Compute single-pass forward-mode AD Key-Rate Durations for a Variable Annuity
/// block's per-scenario monthly net guarantee cash flows (`scenario_cfs[n][m]` =
/// net outflow at inner month `m + 1`) against a par yield curve using
/// [`SpotCurveJacobian`] (`spec/pathwise-ad-greeks` D-5 / T-502).
///
/// Respects Danskin/Envelope `t*` truncation for `VaValuationMetric::Ag43Gpvad`
/// and exact discrete NAIC CTE tail weighting (`cte_level` in `(0, 1)`, or mean
/// when `cte_level <= 0.0`).
pub fn va_cash_flows_key_rate_durations_ad(
    scenario_cfs: &[Vec<f64>],
    par_curve: &[(u32, f64)],
    coupon_frequency: u32,
    metric: actuarial_math::gpu::VaValuationMetric,
    cte_level: f64,
) -> AdKeyRateResult {
    if scenario_cfs.is_empty() || par_curve.is_empty() {
        return Ok(None);
    }
    let jac = bootstrap_par_to_spot_jacobian(par_curve, coupon_frequency)
        .map_err(|e| format!("VA AD KRD bootstrap failed: {e}"))?;
    let tenors = jac.par_tenors();
    let k = tenors.len();
    let max_m = scenario_cfs.iter().map(Vec::len).max().unwrap_or(0);
    if k == 0 || max_m == 0 {
        return Ok(None);
    }

    // Precompute DF(m+1) and ∂DF(m+1)/∂y_j once across all scenarios.
    let mut dfs = Vec::with_capacity(max_m);
    let mut d_dfs = vec![0.0_f64; max_m * k];
    for m in 0..max_m {
        let df =
            jac.discount_factor_and_partials_into((m + 1) as u32, &mut d_dfs[m * k..(m + 1) * k]);
        dfs.push(df);
    }

    let n = scenario_cfs.len();
    let mut scen_pvs = Vec::with_capacity(n);
    let mut scen_dpvs = vec![0.0_f64; n * k];
    for (s_idx, cfs) in scenario_cfs.iter().enumerate() {
        let mut cum_pv = 0.0_f64;
        let mut max_pv = 0.0_f64;
        let mut t_star = 0usize;
        for (m, &cf) in cfs.iter().enumerate() {
            cum_pv += cf * dfs[m];
            if cum_pv > max_pv {
                max_pv = cum_pv;
                t_star = m;
            }
        }
        let (pv, end_m) = match metric {
            actuarial_math::gpu::VaValuationMetric::Ag43Gpvad => {
                if max_pv > 0.0 {
                    (max_pv, t_star + 1)
                } else {
                    (0.0, 0)
                }
            }
            _ => (cum_pv, cfs.len()),
        };
        scen_pvs.push(pv);
        let row = &mut scen_dpvs[s_idx * k..(s_idx + 1) * k];
        for (m, &cf) in cfs.iter().enumerate().take(end_m) {
            if cf == 0.0 {
                continue;
            }
            let d_row = &d_dfs[m * k..(m + 1) * k];
            for j in 0..k {
                row[j] += cf * d_row[j];
            }
        }
    }

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| scen_pvs[b].total_cmp(&scen_pvs[a]));
    let mut agg_pv = 0.0_f64;
    let mut agg_dpv = vec![0.0_f64; k];
    if cte_level <= 0.0 {
        let w = 1.0 / n as f64;
        for s_idx in 0..n {
            agg_pv += w * scen_pvs[s_idx];
            let row = &scen_dpvs[s_idx * k..(s_idx + 1) * k];
            for j in 0..k {
                agg_dpv[j] += w * row[j];
            }
        }
    } else {
        let tail_n = ((1.0 - cte_level) * n as f64).clamp(1.0, n as f64);
        let full = (tail_n.floor() as usize).min(n);
        let frac = tail_n - full as f64;
        let inv_tail = 1.0 / tail_n;
        for &s_idx in order.iter().take(full) {
            agg_pv += inv_tail * scen_pvs[s_idx];
            let row = &scen_dpvs[s_idx * k..(s_idx + 1) * k];
            for j in 0..k {
                agg_dpv[j] += inv_tail * row[j];
            }
        }
        if frac > 0.0 && full < n {
            let s_idx = order[full];
            let w = frac * inv_tail;
            agg_pv += w * scen_pvs[s_idx];
            let row = &scen_dpvs[s_idx * k..(s_idx + 1) * k];
            for j in 0..k {
                agg_dpv[j] += w * row[j];
            }
        }
    }
    if !agg_pv.is_finite() || agg_pv <= 0.0 || agg_dpv.iter().any(|v| !v.is_finite()) {
        return Ok(None);
    }
    let inv_neg_pv = -1.0 / agg_pv;
    let krds = tenors
        .iter()
        .copied()
        .zip(agg_dpv.into_iter().map(|dp| dp * inv_neg_pv))
        .collect();
    Ok(Some((agg_pv, krds)))
}

/// The liability duration under each measure at one firing (REQ-608a).
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct LiabilityDurationMeasures {
    macaulay: Option<f64>,
    effective: Option<f64>,
    /// The liability key-rate vector, `(tenor_months, years)`. Carried so the
    /// write-back site can pair it against the asset vector into a per-tenor
    /// hedge gap — the question the two vectors were built to answer and which
    /// neither answers alone.
    pub(super) key_rate: Vec<(u32, f64)>,
    /// Full liability KRD envelope published onto `AssetPortfolio.liability_key_rate`
    /// (`spec/krd-reinvestment-optimizer` REQ-501).
    pub(super) key_rate_envelope: Option<crate::alm::reinvestment::PublishedLiabilityKrd>,
}
