package auditworkbook

// MVPRegistry returns the curated formula registry for the MVP scope: a vanilla
// single-fund GPT-corridor UL policy's monthly account-value mechanics on the
// current (deterministic) basis, authored to match the data/products/ul_standard.toml
// product exactly so the rendered cells tie out against a real engine run.
//
// Every template is authored from the RIPS engine's standard UL cycle, whose
// runtime step order (actuarial-math/src/flexible/types.rs::standard_ul_cycle)
// is, as of SourceCommit:
//
//	ApplyLapse -> EnforceTaxLimits -> ApplyPremium -> DeductExpenseCharges ->
//	CalculateDeathBenefit -> CalculateNAAR -> DeductCOI -> CreditInterest -> ...
//
// So expense is deducted before death benefit / NAAR / COI, and interest credits
// on the post-COI balance — exactly the av_after_pe -> COI -> interest ordering
// the templates encode.
//
// ul_standard fidelity notes:
//   - COI uses the Compound convention (CoiRateConvention::to_monthly): the
//     monthly per-unit rate is 1-(1-R/1000)^(1/12) for annual per-1000 rate R.
//   - DeductExpenseCharges sums three charges: premium_load (% of premium),
//     policy_fee (flat, annual — a lump in month 1 of each policy year), and
//     unit_load (per-thousand, monthly, graded by policy year). av_after_pe
//     subtracts all three.
//
// SourceRef line numbers are as-of SourceCommit; the fn name + CycleStep variant
// are the durable anchor. NoTieout=true marks pure readability intermediates with
// no engine output analogue; the final QID<->engine-column alignment (and thus the
// definitive NoTieout set) is reconciled in T-013 (PR-2) against the actual
// policy_monthly_period / policy_calculation_trace columns.
func MVPRegistry() *Registry {
	const (
		usd  = `$#,##0.00;($#,##0.00);"-"`
		usd0 = `$#,##0;($#,##0);"-"`
		rate = "0.0000000"
		pct  = "0.0%"
		int0 = "0"
	)
	entries := []FormulaEntry{
		// --- positional / derived index columns (no engine analogue) ---
		{
			QID: "mo", Kind: KindIndex, NoTieout: true, Format: int0,
			SourceRef: "projection month index (1-based row position)",
		},
		{
			QID: "pol_yr", Kind: KindPeriod, NoTieout: true, Format: int0,
			Deps:      []string{"mo"},
			Template:  "=INT(({mo}-1)/12)+1",
			SourceRef: "actuarial-math/src/flexible/engine.rs::build_cycle_context_impl (policy_year) @277",
		},
		{
			QID: "att_age", Kind: KindPeriod, NoTieout: true, Format: int0,
			Deps:      []string{"pol_yr", "IssueAge"},
			Template:  "=IssueAge+{pol_yr}-1",
			SourceRef: "actuarial-math/src/flexible/engine.rs::build_cycle_context_impl (attained_age) @277",
		},

		// --- account-value mechanics (standard_ul_cycle order) ---
		{
			// Period 1 seeds from InitialAV = 0 for new business: the engine
			// opens plain-UL NB at zero AV and month 1's ApplyPremium collects
			// the issue-date premium (fix/premium-issue-collection; verified
			// on golden run f79074cc: BOM(1)=0, cumulative_premiums(240) =
			// 240 × modal premium = total money in).
			QID: "beg_av", Kind: KindPeriod, Format: usd,
			Deps:         []string{"InitialAV"},
			Template:     "=InitialAV",
			PrevTemplate: "={prev:eom_av}", // t>1: prior period's ENDING AV
			SourceRef:    "actuarial-math/src/flexible/engine.rs::execute_step (BOM account_value carryover) @685",
		},
		{
			// ul_standard default_premium_mode = 12: the annual premium is
			// remitted in 12 level installments, one at every monthly cycle's
			// ApplyPremium — issue (BOM month 1) and each monthiversary
			// (verified on golden run f79074cc: premium = 300.00 every month,
			// = AnnualPremium/12). Modal division happens at setup
			// (src/bin/rips-engine/alm_setup.rs monthly_premium =
			// annual_premium / premium_mode).
			QID: "premium", Kind: KindPeriod, Format: usd,
			Deps:      []string{"AnnualPremium", "PremiumMode"},
			Template:  "=AnnualPremium/PremiumMode",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::ApplyPremium @743",
		},
		{
			QID: "premium_load", Kind: KindPeriod, NoTieout: true, Format: usd,
			Deps:      []string{"premium", "PremiumLoadPct"},
			Template:  "={premium}*PremiumLoadPct",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::DeductExpenseCharges (PercentOfPremium) @1132",
		},
		{
			// Flat annual policy fee (ul_standard "policy_fee"): a lump in the
			// first month of each policy year, zero otherwise.
			QID: "policy_fee", Kind: KindPeriod, NoTieout: true, Format: usd,
			Deps:      []string{"mo", "PolicyFee"},
			Template:  "=IF(MOD({mo}-1,12)=0,PolicyFee,0)",
			SourceRef: "actuarial-math/src/flexible/charges.rs::Charge::calculate (Flat/Annual) @165",
		},
		{
			// Per-thousand monthly unit load (ul_standard "unit_load"): graded
			// by policy year via the UnitLoad_Sched named range (the schedule
			// resolved per year with hold-last beyond its length).
			QID: "unit_load", Kind: KindPeriod, NoTieout: true, Format: usd,
			Deps:      []string{"pol_yr", "UnitLoad_Sched", "SpecifiedAmount"},
			Template:  "=VLOOKUP({pol_yr},UnitLoad_Sched,2,FALSE)*SpecifiedAmount/1000",
			SourceRef: "actuarial-math/src/flexible/charges.rs::Charge::calculate (PerThousand/Monthly) @165",
		},
		{
			QID: "av_after_pe", Kind: KindPeriod, NoTieout: true, Format: usd,
			Deps:      []string{"beg_av", "premium", "premium_load", "policy_fee", "unit_load"},
			Template:  "={beg_av}+{premium}-{premium_load}-{policy_fee}-{unit_load}",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step (AV after ApplyPremium+DeductExpenseCharges) @685",
		},
		{
			// Total expense deducted at DeductExpenseCharges = premium_load +
			// other charges (engine `expense_charge`, line 399). This is the
			// tie-out target for the engine's emitted expense_charges column
			// (name mapping handled in T-013 alignment).
			QID: "expense_total", Kind: KindPeriod, Format: usd,
			Deps:      []string{"premium_load", "policy_fee", "unit_load"},
			Template:  "={premium_load}+{policy_fee}+{unit_load}",
			SourceRef: "actuarial-math/src/flexible/engine.rs::build_cycle_context_impl (expense_charge = premium_load + other_expense) @399",
		},
		{
			QID: "gpt_pct", Kind: KindPeriod, NoTieout: true, Format: pct,
			Deps:      []string{"att_age", "GPT_Table"},
			Template:  "=VLOOKUP({att_age},GPT_Table,2,FALSE)",
			SourceRef: "actuarial-math/src/flexible/engine.rs::build_cycle_context_impl (corridor_factor) @356",
		},
		{
			QID: "death_benefit", Kind: KindPeriod, Format: usd0,
			Deps:      []string{"SpecifiedAmount", "gpt_pct", "av_after_pe"},
			Template:  "=MAX(SpecifiedAmount,{gpt_pct}*{av_after_pe})",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::CalculateDeathBenefit @1082 (DbOption::calculate_death_benefit)",
		},
		{
			QID: "disc_db", Kind: KindPeriod, NoTieout: true, Format: usd0,
			Deps:      []string{"death_benefit", "GuarRate"},
			Template:  "={death_benefit}*(1+GuarRate)^(-1/12)",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::CalculateNAAR (DB one-month discount) @1095",
		},
		{
			// The AV is floored at zero: an overdrawn account adds nothing to
			// the amount at risk (engine.rs CalculateNAAR,
			// `state.account_value.max(0.0)`).
			QID: "nar", Kind: KindPeriod, Format: usd0,
			Deps:      []string{"disc_db", "av_after_pe"},
			Template:  "=MAX({disc_db}-MAX({av_after_pe},0),0)",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::CalculateNAAR @1095",
		},
		{
			// Compound convention (ul_standard): monthly per-unit COI rate
			// 1-(1-R/1000)^(1/12) for annual per-1000 table rate R. Mirrors
			// CoiRateConvention::Compound::to_monthly applied to NAAR (the
			// /1000 and *1000 cancel into this per-unit form).
			QID: "coi_rate_m", Kind: KindPeriod, NoTieout: true, Format: rate,
			Deps:      []string{"att_age", "COI_Table"},
			Template:  "=1-(1-VLOOKUP({att_age},COI_Table,2,FALSE)/1000)^(1/12)",
			SourceRef: "actuarial-math/src/flexible/types.rs::CoiRateConvention::to_monthly (Compound) @270",
		},
		{
			QID: "coi", Kind: KindPeriod, Format: usd,
			Deps:      []string{"nar", "coi_rate_m"},
			Template:  "={nar}*{coi_rate_m}",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::DeductCOI @1104 (CycleContext::calculate_coi_charge)",
		},
		{
			// Floored at zero: an overdrawn account earns no interest and is
			// charged none (state.rs::credit_interest `.max(0.0)`).
			QID: "interest", Kind: KindPeriod, Format: usd,
			Deps:      []string{"av_after_pe", "coi", "CreditedRate"},
			Template:  "=MAX(({av_after_pe}-{coi})*((1+CreditedRate)^(1/12)-1),0)",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::CreditInterest @1147",
		},
		{
			QID: "eom_av", Kind: KindPeriod, Format: usd,
			Deps:      []string{"av_after_pe", "coi", "interest"},
			Template:  "=({av_after_pe}-{coi})+{interest}",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::CreditInterest (EOM account_value) @1147",
		},

		// --- surrender mechanics (workbook-solve-for T-120) ---
		{
			// ul_standard [surrender_schedule] is a PERCENTAGE schedule
			// applied to the BOM account value (get_charge is called at
			// context build, before ApplyPremium, when state.account_value is
			// still BOM). Policy years beyond the schedule charge 0.0
			// (unwrap_or(0.0), NOT hold-last) — SC_Sched is zero-filled to
			// every projection policy year so the exact-match VLOOKUP mirrors
			// that directly. Golden f79074cc: SC(2) = 0.10 × 69.8661 = 6.9866.
			QID: "surrender_charge", Kind: KindPeriod, Format: usd,
			Deps: []string{"pol_yr", "beg_av", "SC_Sched"},
			// Zero on a negative BOM AV (get_charge floors the fund).
			Template:  "=VLOOKUP({pol_yr},SC_Sched,2,FALSE)*MAX({beg_av},0)",
			SourceRef: "actuarial-math/src/flexible/charges.rs::SurrenderSchedule::get_charge @327 (pct of BOM AV; context build @408/412)",
		},
		{
			// CSV = EOM AV − surrender charge − loan balance, floored at 0.
			// Golden f79074cc: CSV(2) = 260.4359 − 6.9866 = 253.4493;
			// CSV(240) = EOM(240) (schedule exhausted after year 10, no loan).
			QID: "surrender_value", Kind: KindPeriod, Format: usd,
			Deps:      []string{"eom_av", "surrender_charge", "LoanBalance"},
			Template:  "=MAX({eom_av}-{surrender_charge}-LoanBalance,0)",
			SourceRef: "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::CalculateSurrenderValue @1372",
		},
		{
			// Maturity endowment: the cycle that carries attained age to
			// MaturityAge (month (MaturityAge − IssueAge) × 12 from issue)
			// pays the account value net of any loan and retires the
			// contract. Zero on every earlier month — and on every month of
			// a run whose horizon stops short of maturity (the 240-month
			// audit golden), where it ties out 0 = 0. Per-contract; the
			// engine stores the pool amount (AV × inforce − loan).
			QID: "maturity_benefit", Kind: KindPeriod, Format: usd,
			Deps:      []string{"mo", "eom_av", "LoanBalance", "MaturityAge", "IssueAge"},
			Template:  "=IF({mo}>=(MaturityAge-IssueAge)*12,MAX({eom_av}-LoanBalance,0),0)",
			SourceRef: "flexible-engine/src/engine.rs::project_ul (maturity check: attained_age_months >= maturity_age*12 ⇒ (AV·inforce − loan).max(0)); insurance-core/src/alm/mod.rs::step_one_policy (the ALM march's twin)",
		},
	}
	m := make(map[string]FormulaEntry, len(entries))
	for _, e := range entries {
		m[e.QID] = e
	}
	return &Registry{GlobalTolerance: 0.01, Entries: m}
}
