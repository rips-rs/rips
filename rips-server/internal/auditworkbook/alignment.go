package auditworkbook

import (
	"fmt"
	"sort"
)

// EngineSource names which ClickHouse table a tie-out target value is read from.
type EngineSource string

const (
	// SourceMonthlyPeriod is the policy_monthly_period flat table (migration 05).
	SourceMonthlyPeriod EngineSource = "policy_monthly_period"
	// SourceTrace is the opt-in policy_calculation_trace table (migration 07),
	// which carries per-contract intermediates not in the flat table (e.g. NAR).
	SourceTrace EngineSource = "policy_calculation_trace"
)

// ContractBasis classifies how a stored engine column relates to the workbook's
// per-contract quantity. This is LOAD-BEARING the day someone audits a
// decrementing policy: the MVP golden runs with mortality = lapse = 0 so inforce
// is identically 1.0 and pool == per-contract exactly, but the classification
// records how to recover per-contract values once inforce decrements.
//
// Authority: verified against actuarial-math/src/flexible/engine.rs at
// SourceCommit — premium/expense_charges/coi_charge/interest_credited and
// bom/eom_account_value are written as `value * state.inforce` (pool-level);
// death_benefit is written without an inforce factor (already per-contract);
// the trace's net_amount_at_risk is per-contract.
type ContractBasis string

const (
	// BasisPerContract: the stored column is already per-contract (no inforce
	// factor). Tie-out compares directly.
	BasisPerContract ContractBasis = "per_contract"
	// BasisPoolBOMInforce: stored pool-level; per-contract = column / bom_inforce.
	BasisPoolBOMInforce ContractBasis = "pool_div_bom_inforce"
	// BasisPoolEOMInforce: stored pool-level; per-contract = column / eom_inforce.
	BasisPoolEOMInforce ContractBasis = "pool_div_eom_inforce"
)

// Alignment maps a registry tie-out quantity to the engine column that supplies
// its tie-out target, plus the basis needed to recover a per-contract value.
type Alignment struct {
	Column string        // engine column / trace field name
	Source EngineSource  // which table it comes from
	Basis  ContractBasis // pool-vs-per-contract relationship
}

// tieOutAlignment is the canonical registry-QID -> engine-column mapping for the
// MVP tie-out quantities (every KindPeriod entry with NoTieout=false). QIDs are
// the readable workbook names; columns are the engine's storage names. They
// deliberately differ where the engine's name is storage-oriented (eom_av vs
// eom_account_value) — a 1:1 rename would make the templates ugly, so the bridge
// is this explicit table rather than renamed QIDs.
var tieOutAlignment = map[string]Alignment{
	"beg_av":        {Column: "bom_account_value", Source: SourceMonthlyPeriod, Basis: BasisPoolBOMInforce},
	"premium":       {Column: "premium", Source: SourceMonthlyPeriod, Basis: BasisPoolBOMInforce},
	"expense_total": {Column: "expense_charges", Source: SourceMonthlyPeriod, Basis: BasisPoolBOMInforce},
	"coi":           {Column: "coi_charge", Source: SourceMonthlyPeriod, Basis: BasisPoolBOMInforce},
	"interest":      {Column: "interest_credited", Source: SourceMonthlyPeriod, Basis: BasisPoolBOMInforce},
	"eom_av":        {Column: "eom_account_value", Source: SourceMonthlyPeriod, Basis: BasisPoolEOMInforce},
	"death_benefit": {Column: "death_benefit", Source: SourceMonthlyPeriod, Basis: BasisPerContract},
	"nar":           {Column: "net_amount_at_risk", Source: SourceTrace, Basis: BasisPerContract},
	// workbook-solve-for T-120 — surrender mechanics. Both per-contract:
	// period.surrender_value is written WITHOUT an inforce factor
	// (engine.rs @1374, verified at SourceCommit), and the trace's
	// surrender_charge is the per-contract context value (engine_trace.rs
	// trace_calculate_surrender_value, phase=Assumption).
	"surrender_charge": {Column: "surrender_charge", Source: SourceTrace, Basis: BasisPerContract},
	"surrender_value":  {Column: "surrender_value", Source: SourceMonthlyPeriod, Basis: BasisPerContract},
	// Maturity endowment — stored as the pool amount (AV × inforce − loan)
	// on the maturity cycle (engine.rs project_ul / alm step_one_policy);
	// per-contract = column / eom_inforce like eom_av.
	"maturity_benefit": {Column: "maturity_benefit", Source: SourceMonthlyPeriod, Basis: BasisPoolEOMInforce},
}

// AlignmentFor returns the engine-column alignment for a registry quantity, and
// whether one is defined.
func AlignmentFor(qid string) (Alignment, bool) {
	a, ok := tieOutAlignment[qid]
	return a, ok
}

// CheckAlignment verifies the registry and the alignment table are mutually
// consistent: every tie-out quantity (KindPeriod, NoTieout=false) has exactly one
// alignment entry, and the alignment table has no entry for a quantity the
// registry does not flag for tie-out. Either kind of mismatch is a hard error —
// it means the registry and the engine contract have drifted apart.
func (r *Registry) CheckAlignment() error {
	// Every tie-out quantity must have an alignment.
	for _, qid := range r.sortedQIDs() {
		e := r.Entries[qid]
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		if _, ok := tieOutAlignment[qid]; !ok {
			return fmt.Errorf("tie-out quantity %q has no engine-column alignment", qid)
		}
	}
	// Every alignment must point at a real tie-out quantity.
	aligned := make([]string, 0, len(tieOutAlignment))
	for qid := range tieOutAlignment {
		aligned = append(aligned, qid)
	}
	sort.Strings(aligned)
	for _, qid := range aligned {
		e, ok := r.Entries[qid]
		if !ok {
			return fmt.Errorf("alignment names %q, which is not a registry quantity", qid)
		}
		if e.Kind != KindPeriod || e.NoTieout {
			return fmt.Errorf("alignment names %q, which is not a tie-out quantity (Kind=%s NoTieout=%v)", qid, e.Kind, e.NoTieout)
		}
	}
	return nil
}

// MissingEngineColumns returns the engine columns the tie-out needs that are
// absent from the supplied emitted-column set, partitioned by source. emittedMP
// is the set of policy_monthly_period columns present; emittedTrace is the set of
// policy_calculation_trace fields present for the audited policy. A non-empty
// result is a hard coverage failure (REQ-042).
func (r *Registry) MissingEngineColumns(emittedMP, emittedTrace map[string]bool) []string {
	var missing []string
	for _, qid := range r.sortedQIDs() {
		e := r.Entries[qid]
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		a, ok := tieOutAlignment[qid]
		if !ok {
			missing = append(missing, fmt.Sprintf("%s (no alignment)", qid))
			continue
		}
		var present bool
		switch a.Source {
		case SourceMonthlyPeriod:
			present = emittedMP[a.Column]
		case SourceTrace:
			present = emittedTrace[a.Column]
		}
		if !present {
			missing = append(missing, fmt.Sprintf("%s.%s (for %s)", a.Source, a.Column, qid))
		}
	}
	return missing
}
