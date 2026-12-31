package web

import (
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

func TestSummariseBlockReservesCountsProvenanceAndTrueUps(t *testing.T) {
	rows := []catalog.BlockReserveMonthRow{
		{BasisName: "best_estimate", Month: 0, Reserve: 100, Fired: true, ModelTier: "full_engine"},
		{BasisName: "best_estimate", Month: 1, Reserve: 110, Fired: true, ModelTier: "full_engine"},
		{BasisName: "statutory", Month: 0, Reserve: 1000, Fired: true, ModelTier: "full_engine"},
		{BasisName: "statutory", Month: 1, Reserve: 1010, Carried: true, ModelTier: "full_engine"},
		{BasisName: "statutory", Month: 2, Reserve: 1020, Held: true, ModelTier: "full_engine"},
		{BasisName: "statutory", Month: 3, Reserve: 1100, Fired: true, TrueUp: -11, ModelTier: "simplified_kernel"},
		{BasisName: "statutory", Month: 4, Reserve: 1110, Carried: true, ModelTier: "simplified_kernel"},
		{BasisName: "statutory", Month: 5, Reserve: 1200, Fired: true, TrueUp: 24, ModelTier: "simplified_kernel"},
		{BasisName: "vm20_sr", Month: 0, Reserve: 50, Struck: true, ModelTier: "simplified_kernel"},
		{BasisName: "vm20_sr", Month: 1, Reserve: 60, Struck: true, ModelTier: "simplified_kernel"},
	}
	out := summariseBlockReserves(rows)
	if len(out) != 3 {
		t.Fatalf("want 3 bases, got %d", len(out))
	}
	sr := out[2]
	if sr.Basis != "vm20_sr" || sr.Months != 2 || sr.StruckMonths != 2 || sr.FiredMonths != 0 || sr.Firings != nil {
		t.Fatalf("struck summary wrong: %+v", sr)
	}
	be := out[0]
	if be.Basis != "best_estimate" || be.Months != 2 || be.FiredMonths != 2 || be.CarriedMonths != 0 {
		t.Fatalf("best_estimate summary wrong: %+v", be)
	}
	if be.Firings != nil {
		t.Fatalf("a basis that fired every month lists no firings: %+v", be.Firings)
	}
	st := out[1]
	if st.Months != 6 || st.FiredMonths != 3 || st.CarriedMonths != 2 || st.HeldMonths != 1 || st.Latest != 1200 {
		t.Fatalf("statutory summary wrong: %+v", st)
	}
	if len(st.Firings) != 2 || st.Firings[0].Month != 3 || st.Firings[1].Month != 5 {
		t.Fatalf("firings after the first: %+v", st.Firings)
	}
	if st.LargestTrueUpMonth != 5 || st.LargestTrueUpPct != 2 {
		t.Fatalf("largest true-up: %.3f%% at %d", st.LargestTrueUpPct, st.LargestTrueUpMonth)
	}
	if be.ModelTier != "full_engine" || st.ModelTier != "mixed" || sr.ModelTier != "simplified_kernel" {
		t.Fatalf("model_tier summaries wrong: be=%q st=%q sr=%q", be.ModelTier, st.ModelTier, sr.ModelTier)
	}
}
