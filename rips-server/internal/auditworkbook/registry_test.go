package auditworkbook

import (
	"strings"
	"testing"
)

// testRegistry is a small acyclic registry used by the structural tests. It
// mirrors the MVP shape (a recurrence via {prev}, named-range deps, an index
// column) without depending on the full MVP catalog.
func testRegistry() *Registry {
	entries := []FormulaEntry{
		{QID: "mo", Kind: KindIndex, NoTieout: true},
		{QID: "beg", Kind: KindPeriod, Deps: []string{"InitialAV"},
			Template: "=InitialAV", PrevTemplate: "={prev}"},
		{QID: "prem", Kind: KindPeriod, Deps: []string{"mo", "AnnualPremium"},
			Template: "=IF(MOD({mo}-1,12)=0,AnnualPremium,0)"},
		{QID: "avpe", Kind: KindPeriod, NoTieout: true, Deps: []string{"beg", "prem"},
			Template: "={beg}+{prem}"},
		{QID: "end", Kind: KindPeriod, Deps: []string{"avpe"},
			Template: "={avpe}"},
	}
	m := make(map[string]FormulaEntry, len(entries))
	for _, e := range entries {
		m[e.QID] = e
	}
	return &Registry{GlobalTolerance: 0.01, Entries: m}
}

// indexOf returns the position of qid in order, or -1.
func indexOf(order []string, qid string) int {
	for i, q := range order {
		if q == qid {
			return i
		}
	}
	return -1
}

func TestTopoOrderRespectsDependencies(t *testing.T) {
	r := testRegistry()
	order, err := r.TopoOrder()
	if err != nil {
		t.Fatalf("TopoOrder: %v", err)
	}
	if len(order) != len(r.Entries) {
		t.Fatalf("order has %d entries, want %d", len(order), len(r.Entries))
	}
	// Every registry-entry dependency must precede its dependent.
	for _, qid := range order {
		di := indexOf(order, qid)
		for _, dep := range r.Entries[qid].Deps {
			if _, ok := r.Entries[dep]; !ok {
				continue // named-range input — does not order
			}
			if j := indexOf(order, dep); j > di {
				t.Errorf("dep %q (pos %d) does not precede dependent %q (pos %d)", dep, j, qid, di)
			}
		}
	}
}

func TestTopoOrderDeterministic(t *testing.T) {
	// Go randomizes map iteration; the sort-before-traverse must yield an
	// identical order every call (NFR-004 reproducibility).
	r := testRegistry()
	first, err := r.TopoOrder()
	if err != nil {
		t.Fatalf("TopoOrder: %v", err)
	}
	for i := 0; i < 50; i++ {
		got, err := r.TopoOrder()
		if err != nil {
			t.Fatalf("TopoOrder iteration %d: %v", i, err)
		}
		if strings.Join(got, ",") != strings.Join(first, ",") {
			t.Fatalf("non-deterministic order:\n first: %v\n got[%d]: %v", first, i, got)
		}
	}
}

func TestTopoOrderDetectsCycle(t *testing.T) {
	r := &Registry{Entries: map[string]FormulaEntry{
		"a": {QID: "a", Kind: KindPeriod, Deps: []string{"b"}, Template: "={b}"},
		"b": {QID: "b", Kind: KindPeriod, Deps: []string{"a"}, Template: "={a}"},
	}}
	_, err := r.TopoOrder()
	if err == nil {
		t.Fatal("expected a cycle error; got nil")
	}
	if !strings.Contains(err.Error(), "cycle") {
		t.Errorf("error should mention a cycle; got %q", err.Error())
	}
	// The error must name a member of the cycle.
	if !strings.Contains(err.Error(), `"a"`) && !strings.Contains(err.Error(), `"b"`) {
		t.Errorf("error should name a cycle member (a or b); got %q", err.Error())
	}
}

func TestPrevIsNotACycle(t *testing.T) {
	// beg's PrevTemplate references {prev} (a row recurrence). That must NOT be
	// treated as a dependency on itself, so the registry topo-sorts cleanly.
	r := testRegistry()
	if _, err := r.TopoOrder(); err != nil {
		t.Fatalf("a {prev} recurrence must not cause a cycle: %v", err)
	}
}

func TestValidateAcceptsConsistentRegistry(t *testing.T) {
	if err := testRegistry().Validate(); err != nil {
		t.Fatalf("Validate rejected a consistent registry: %v", err)
	}
}

func TestValidateCatchesTemplateTokenMissingFromDeps(t *testing.T) {
	// avpe's template references {prem}, but Deps omits it — the exact drift the
	// topo-sort and coverage checks would not catch.
	r := testRegistry()
	bad := r.Entries["avpe"]
	bad.Deps = []string{"beg"} // dropped "prem"
	r.Entries["avpe"] = bad

	err := r.Validate()
	if err == nil {
		t.Fatal("expected Validate to reject a template token missing from Deps")
	}
	if !strings.Contains(err.Error(), "prem") || !strings.Contains(err.Error(), "Deps") {
		t.Errorf("error should name the missing dep and Deps; got %q", err.Error())
	}
}

func TestValidateCatchesUnknownTemplateToken(t *testing.T) {
	r := testRegistry()
	bad := r.Entries["end"]
	bad.Deps = []string{"nope"}
	bad.Template = "={nope}" // references a non-existent quantity
	r.Entries["end"] = bad

	err := r.Validate()
	if err == nil {
		t.Fatal("expected Validate to reject an unknown template token")
	}
	if !strings.Contains(err.Error(), "nope") {
		t.Errorf("error should name the unknown token; got %q", err.Error())
	}
}

func TestValidateIgnoresPrevToken(t *testing.T) {
	// {prev} must never be required in Deps.
	r := &Registry{Entries: map[string]FormulaEntry{
		"x": {QID: "x", Kind: KindPeriod, Deps: nil,
			Template: "=InitialAV", PrevTemplate: "={prev}"},
	}}
	if err := r.Validate(); err != nil {
		t.Fatalf("Validate must exempt {prev} from the Deps requirement: %v", err)
	}
}

func TestMissingCoverage(t *testing.T) {
	r := testRegistry()
	// Engine emits beg, prem — but not end (a tie-out quantity).
	emitted := map[string]bool{"beg": true, "prem": true}
	missing := r.MissingCoverage(emitted)

	if indexOf(missing, "end") < 0 {
		t.Errorf("expected 'end' (tie-out quantity, not emitted) in missing; got %v", missing)
	}
	if indexOf(missing, "avpe") >= 0 {
		t.Errorf("'avpe' is NoTieout=true and must not be reported missing; got %v", missing)
	}
	if indexOf(missing, "mo") >= 0 {
		t.Errorf("'mo' is KindIndex and must not be reported missing; got %v", missing)
	}
	if indexOf(missing, "beg") >= 0 {
		t.Errorf("'beg' is emitted and must not be reported missing; got %v", missing)
	}
}

func TestMissingCoverageEmptyWhenAllEmitted(t *testing.T) {
	r := testRegistry()
	emitted := map[string]bool{"beg": true, "prem": true, "end": true}
	if missing := r.MissingCoverage(emitted); len(missing) != 0 {
		t.Errorf("expected no missing coverage; got %v", missing)
	}
}

// --- MVP registry tests (T-003) ---

func TestMVPRegistryValidatesAndSorts(t *testing.T) {
	r := MVPRegistry()
	if err := r.Validate(); err != nil {
		t.Fatalf("MVP registry failed Validate: %v", err)
	}
	order, err := r.TopoOrder()
	if err != nil {
		t.Fatalf("MVP registry failed TopoOrder: %v", err)
	}
	if len(order) != len(r.Entries) {
		t.Fatalf("topo order length %d != entries %d", len(order), len(r.Entries))
	}
	// The canonical AV-mechanics dependency chain must hold its order.
	chain := []string{"beg_av", "av_after_pe", "death_benefit", "disc_db", "nar", "coi", "interest", "eom_av"}
	for i := 1; i < len(chain); i++ {
		prev, cur := indexOf(order, chain[i-1]), indexOf(order, chain[i])
		if prev < 0 || cur < 0 {
			t.Fatalf("chain quantity missing from order: %q=%d %q=%d", chain[i-1], prev, chain[i], cur)
		}
		if prev > cur {
			t.Errorf("%q must precede %q in column order; got %d > %d", chain[i-1], chain[i], prev, cur)
		}
	}
}

func TestMVPRegistryTieOutQuantitiesAreEngineNamed(t *testing.T) {
	// Sanity: the quantities we intend to tie out are the recognizable engine
	// outputs; the readability intermediates are flagged NoTieout. (Final
	// QID<->column alignment is T-013; this guards against accidental flips.)
	wantTieout := map[string]bool{
		"beg_av": true, "premium": true, "expense_total": true, "death_benefit": true,
		"nar": true, "coi": true, "interest": true, "eom_av": true,
	}
	wantIntermediate := map[string]bool{
		"mo": true, "pol_yr": true, "att_age": true, "premium_load": true,
		"policy_fee": true, "unit_load": true, "av_after_pe": true, "gpt_pct": true,
		"disc_db": true, "coi_rate_m": true,
	}
	for qid, e := range MVPRegistry().Entries {
		if wantTieout[qid] && e.NoTieout {
			t.Errorf("%q should be a tie-out quantity but is flagged NoTieout", qid)
		}
		if wantIntermediate[qid] && !e.NoTieout {
			t.Errorf("%q should be a NoTieout intermediate but is flagged for tie-out", qid)
		}
	}
}
