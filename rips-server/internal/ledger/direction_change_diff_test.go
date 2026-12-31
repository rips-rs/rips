package ledger

import "testing"

// row is a tiny test helper so each case can spell out only the fields the
// diff cares about (block_id, month, kind, percentage_change).
func row(block string, month uint32, kind string, pct float64) DirectionChangeRow {
	return DirectionChangeRow{
		BlockID:          block,
		Month:            month,
		Kind:             kind,
		PercentageChange: pct,
	}
}

func TestDiffDirectionChanges_BothEmpty(t *testing.T) {
	d := DiffDirectionChanges(nil, nil)
	if len(d.OnlyInA) != 0 || len(d.OnlyInB) != 0 || len(d.Shifted) != 0 {
		t.Fatalf("empty inputs should produce empty buckets, got %+v", d)
	}
}

func TestDiffDirectionChanges_AllOnlyInA(t *testing.T) {
	a := []DirectionChangeRow{
		row("BLK1", 12, "reserve_jump", 0.30),
		row("BLK2", 24, "av_collapse", 0.55),
	}
	d := DiffDirectionChanges(a, nil)
	if len(d.OnlyInA) != 2 {
		t.Fatalf("OnlyInA should have 2 entries, got %d", len(d.OnlyInA))
	}
	if len(d.OnlyInB) != 0 || len(d.Shifted) != 0 {
		t.Fatalf("other buckets should be empty, got %+v", d)
	}
}

func TestDiffDirectionChanges_AllOnlyInB(t *testing.T) {
	b := []DirectionChangeRow{
		row("BLK1", 12, "reserve_jump", 0.30),
	}
	d := DiffDirectionChanges(nil, b)
	if len(d.OnlyInB) != 1 {
		t.Fatalf("OnlyInB should have 1 entry, got %d", len(d.OnlyInB))
	}
	if len(d.OnlyInA) != 0 || len(d.Shifted) != 0 {
		t.Fatalf("other buckets should be empty, got %+v", d)
	}
}

func TestDiffDirectionChanges_InBothSameMagnitude(t *testing.T) {
	// Same key, identical percentage_change → Shifted entry with Shift=0.
	// Still counted as "in both" — the analyst may want to see "this fired
	// in both runs at the same magnitude" as a baseline reference.
	a := []DirectionChangeRow{row("BLK1", 12, "reserve_jump", 0.30)}
	b := []DirectionChangeRow{row("BLK1", 12, "reserve_jump", 0.30)}
	d := DiffDirectionChanges(a, b)
	if len(d.Shifted) != 1 {
		t.Fatalf("Shifted should have 1 entry, got %d", len(d.Shifted))
	}
	if d.Shifted[0].Shift != 0 {
		t.Fatalf("Shift should be 0 for identical magnitudes, got %f", d.Shifted[0].Shift)
	}
	if len(d.OnlyInA) != 0 || len(d.OnlyInB) != 0 {
		t.Fatalf("other buckets should be empty, got %+v", d)
	}
}

func TestDiffDirectionChanges_InBothDifferentMagnitudeSortedDescending(t *testing.T) {
	// Three keys all in both, with different shifts. Result must be
	// descending by Shift so the biggest movers float to the top.
	a := []DirectionChangeRow{
		row("BLK1", 12, "reserve_jump", 0.30),      // shift = 0.10 vs B
		row("BLK2", 24, "av_collapse", 0.55),       // shift = 0.05 vs B
		row("BLK3", 36, "earned_rate_swing", 0.40), // shift = 0.30 vs B
	}
	b := []DirectionChangeRow{
		row("BLK1", 12, "reserve_jump", 0.20),
		row("BLK2", 24, "av_collapse", 0.50),
		row("BLK3", 36, "earned_rate_swing", 0.10),
	}
	d := DiffDirectionChanges(a, b)
	if len(d.Shifted) != 3 {
		t.Fatalf("Shifted should have 3 entries, got %d", len(d.Shifted))
	}
	// Descending by shift: BLK3 (0.30), BLK1 (0.10), BLK2 (0.05)
	if d.Shifted[0].Key.BlockID != "BLK3" {
		t.Errorf("biggest shift should be BLK3 first, got %s", d.Shifted[0].Key.BlockID)
	}
	if d.Shifted[1].Key.BlockID != "BLK1" {
		t.Errorf("second-biggest shift should be BLK1, got %s", d.Shifted[1].Key.BlockID)
	}
	if d.Shifted[2].Key.BlockID != "BLK2" {
		t.Errorf("smallest shift should be BLK2 last, got %s", d.Shifted[2].Key.BlockID)
	}
}

func TestDiffDirectionChanges_MixedAllThreeBuckets(t *testing.T) {
	a := []DirectionChangeRow{
		row("BLK1", 12, "reserve_jump", 0.30),    // both
		row("BLK_A_ONLY", 6, "av_collapse", 0.7), // only in A
	}
	b := []DirectionChangeRow{
		row("BLK1", 12, "reserve_jump", 0.45),       // both (shift 0.15)
		row("BLK_B_ONLY", 18, "premium_shift", 0.4), // only in B
	}
	d := DiffDirectionChanges(a, b)

	if len(d.OnlyInA) != 1 || d.OnlyInA[0].BlockID != "BLK_A_ONLY" {
		t.Errorf("OnlyInA wrong: %+v", d.OnlyInA)
	}
	if len(d.OnlyInB) != 1 || d.OnlyInB[0].BlockID != "BLK_B_ONLY" {
		t.Errorf("OnlyInB wrong: %+v", d.OnlyInB)
	}
	if len(d.Shifted) != 1 || d.Shifted[0].Key.BlockID != "BLK1" {
		t.Errorf("Shifted wrong: %+v", d.Shifted)
	}
	// abs(0.30 - 0.45) = 0.15
	if got := d.Shifted[0].Shift; got < 0.149 || got > 0.151 {
		t.Errorf("Shift magnitude wrong: got %f, want 0.15", got)
	}
}

func TestDiffDirectionChanges_TieBreakDeterministic(t *testing.T) {
	// Two events with identical Shift — secondary sort on (month, block, kind)
	// ascending so output is reproducible across calls.
	a := []DirectionChangeRow{
		row("BLK_Z", 5, "kindB", 0.10),
		row("BLK_A", 5, "kindA", 0.10),
	}
	b := []DirectionChangeRow{
		row("BLK_Z", 5, "kindB", 0.30),
		row("BLK_A", 5, "kindA", 0.30),
	}
	d := DiffDirectionChanges(a, b)
	if len(d.Shifted) != 2 {
		t.Fatalf("expected 2 Shifted, got %d", len(d.Shifted))
	}
	// Same shift (0.20). Tie-break on month (equal), then block (BLK_A < BLK_Z).
	if d.Shifted[0].Key.BlockID != "BLK_A" {
		t.Errorf("tie-break should put BLK_A before BLK_Z, got %s first", d.Shifted[0].Key.BlockID)
	}
}
