package auditworkbook

import "testing"

func TestMVPRegistryAlignmentConsistent(t *testing.T) {
	if err := MVPRegistry().CheckAlignment(); err != nil {
		t.Fatalf("MVP registry alignment inconsistent: %v", err)
	}
}

func TestEveryTieOutQuantityHasAlignment(t *testing.T) {
	for qid, e := range MVPRegistry().Entries {
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		a, ok := AlignmentFor(qid)
		if !ok {
			t.Errorf("tie-out quantity %q has no alignment", qid)
			continue
		}
		if a.Column == "" {
			t.Errorf("tie-out quantity %q aligns to an empty column", qid)
		}
		if a.Source != SourceMonthlyPeriod && a.Source != SourceTrace {
			t.Errorf("tie-out quantity %q has unknown source %q", qid, a.Source)
		}
	}
}

func TestNoAlignmentForIntermediates(t *testing.T) {
	// A NoTieout intermediate must NOT carry an alignment (it has no engine
	// analogue). Guards against accidentally tying out a readability column.
	intermediates := []string{"premium_load", "policy_fee", "unit_load", "av_after_pe", "gpt_pct", "disc_db", "coi_rate_m"}
	for _, qid := range intermediates {
		if _, ok := AlignmentFor(qid); ok {
			t.Errorf("intermediate %q should not have an alignment", qid)
		}
	}
}

func TestDeathBenefitAndNarArePerContract(t *testing.T) {
	// Authoritative classification (engine.rs): death_benefit and the trace's
	// net_amount_at_risk are written without an inforce factor.
	for _, qid := range []string{"death_benefit", "nar"} {
		a, ok := AlignmentFor(qid)
		if !ok {
			t.Fatalf("%q missing alignment", qid)
		}
		if a.Basis != BasisPerContract {
			t.Errorf("%q should be per-contract; got %q", qid, a.Basis)
		}
	}
}

func TestPoolColumnsClassified(t *testing.T) {
	// The pool-level (inforce-weighted) columns must be flagged for inforce
	// division, with eom_av keyed to eom_inforce and BOM flows to bom_inforce.
	cases := map[string]ContractBasis{
		"beg_av":        BasisPoolBOMInforce,
		"premium":       BasisPoolBOMInforce,
		"expense_total": BasisPoolBOMInforce,
		"coi":           BasisPoolBOMInforce,
		"interest":      BasisPoolBOMInforce,
		"eom_av":        BasisPoolEOMInforce,
	}
	for qid, want := range cases {
		a, ok := AlignmentFor(qid)
		if !ok {
			t.Fatalf("%q missing alignment", qid)
		}
		if a.Basis != want {
			t.Errorf("%q basis = %q, want %q", qid, a.Basis, want)
		}
	}
}

func TestCheckAlignmentRejectsStrayEntry(t *testing.T) {
	// A tie-out quantity with no alignment must fail CheckAlignment.
	r := MVPRegistry()
	e := r.Entries["coi"]
	// Make a new tie-out quantity that has no alignment entry.
	r.Entries["mystery"] = FormulaEntry{QID: "mystery", Kind: KindPeriod, Deps: []string{"coi"}, Template: "={coi}"}
	_ = e
	if err := r.CheckAlignment(); err == nil {
		t.Fatal("expected CheckAlignment to reject a tie-out quantity with no alignment")
	}
}

func TestMissingEngineColumns(t *testing.T) {
	r := MVPRegistry()
	// All monthly-period columns present except eom_account_value; trace present.
	mp := map[string]bool{
		"bom_account_value": true, "premium": true, "expense_charges": true,
		"coi_charge": true, "interest_credited": true, "death_benefit": true,
		"surrender_value": true, "maturity_benefit": true,
		// eom_account_value intentionally absent
	}
	trace := map[string]bool{"net_amount_at_risk": true, "surrender_charge": true}

	missing := r.MissingEngineColumns(mp, trace)
	if len(missing) != 1 {
		t.Fatalf("expected exactly one missing column (eom_account_value); got %v", missing)
	}
	if indexOfSubstr(missing, "eom_account_value") < 0 {
		t.Errorf("expected eom_account_value reported missing; got %v", missing)
	}
}

func TestMissingEngineColumnsAllPresent(t *testing.T) {
	r := MVPRegistry()
	mp := map[string]bool{
		"bom_account_value": true, "premium": true, "expense_charges": true,
		"coi_charge": true, "interest_credited": true, "death_benefit": true,
		"eom_account_value": true, "surrender_value": true, "maturity_benefit": true,
	}
	trace := map[string]bool{"net_amount_at_risk": true, "surrender_charge": true}
	if missing := r.MissingEngineColumns(mp, trace); len(missing) != 0 {
		t.Errorf("expected no missing columns; got %v", missing)
	}
}

func TestMissingEngineColumnsDetectsMissingTrace(t *testing.T) {
	r := MVPRegistry()
	mp := map[string]bool{
		"bom_account_value": true, "premium": true, "expense_charges": true,
		"coi_charge": true, "interest_credited": true, "death_benefit": true,
		"eom_account_value": true,
	}
	// Trace empty — NAR cannot tie out.
	missing := r.MissingEngineColumns(mp, map[string]bool{})
	if indexOfSubstr(missing, "net_amount_at_risk") < 0 {
		t.Errorf("expected net_amount_at_risk reported missing when trace empty; got %v", missing)
	}
}

func indexOfSubstr(xs []string, sub string) int {
	for i, s := range xs {
		if len(sub) > 0 && containsStr(s, sub) {
			return i
		}
	}
	return -1
}

func containsStr(s, sub string) bool {
	for i := 0; i+len(sub) <= len(s); i++ {
		if s[i:i+len(sub)] == sub {
			return true
		}
	}
	return false
}
