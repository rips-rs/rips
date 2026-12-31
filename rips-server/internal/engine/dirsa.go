package engine

// DIRSA (Deterministic Interest Rate Scenario Analysis) types and shock catalog.
//
// Mirrors the Rust-side types in `actuarial-math/src/scenario/dirsa.rs` and
// `src/engine.rs`. The catalog is the single source of truth for the canned
// DIRSA shocks exposed in the UI — used by both the source form (run-dirsa
// jobs, multi-select) and the modifier form (rate_shock on scenario jobs,
// single-select). Add new shocks here and both forms pick them up.

// DirsaSpec is the DIRSA source configuration embedded in RunConfig for
// run-dirsa jobs. Mirrors Rust `DirsaRunSpec`.
type DirsaSpec struct {
	// BaselineCurve is either a named preset (string, e.g. "treasury_20251231")
	// or an inline [][2]float64-ish list; matches Rust `DirsaBaseline` which is
	// an untagged enum. The Go side always uses named presets for now.
	BaselineCurve interface{}         `json:"baseline_curve"`
	Shocks        []TreasuryRateShock `json:"shocks"`
}

// TreasuryRateShock mirrors the Rust struct of the same name.
// Shifts are additive in decimal rate units, keyed by tenor in months.
// Go's encoding/json marshals uint32 map keys as strings automatically,
// which is what serde on the Rust side expects.
type TreasuryRateShock struct {
	Label  string             `json:"label"`
	Shifts map[uint32]float64 `json:"shifts"`
}

// DirsaShockCatalogEntry is one row in the UI catalog of canned DIRSA shocks.
// ID is the stable form field value; Label is the display string; Shock is
// the fully-built TreasuryRateShock that gets serialized to the engine when
// selected.
type DirsaShockCatalogEntry struct {
	ID    string
	Label string
	Shock TreasuryRateShock
}

// standardTreasuryTenors matches the AIRG standard tenor set and the
// treasury_20251231 preset exposed by the Rust YieldCurve helper.
// Units: months.
var standardTreasuryTenors = []uint32{3, 12, 24, 60, 120, 360}

// parallelShifts builds a shifts map where every standard treasury tenor is
// shifted by the same amount (in decimal rate units).
func parallelShifts(delta float64) map[uint32]float64 {
	shifts := make(map[uint32]float64, len(standardTreasuryTenors))
	for _, t := range standardTreasuryTenors {
		shifts[t] = delta
	}
	return shifts
}

// keyRateShift builds a shifts map containing only the one named tenor.
func keyRateShift(tenor uint32, delta float64) map[uint32]float64 {
	return map[uint32]float64{tenor: delta}
}

// DirsaShockCatalog is the set of canned DIRSA shocks exposed in the UI.
//
// Covers the four DIRSA use cases listed in the project plan:
//  1. Small-movement parallels (±10 bp)
//  2. Stress parallels (±50, ±100 bp)
//  3. Key rate durations (single-tenor shocks at 2Y, 5Y, 10Y, 30Y)
//  4. Curve-shape adjustments (steepener, flattener)
var DirsaShockCatalog = []DirsaShockCatalogEntry{
	// ── Small-movement parallels ─────────────────────────────
	{
		ID:    "parallel_plus_10",
		Label: "Parallel +10 bp",
		Shock: TreasuryRateShock{Label: "parallel +10 bp", Shifts: parallelShifts(0.0010)},
	},
	{
		ID:    "parallel_minus_10",
		Label: "Parallel -10 bp",
		Shock: TreasuryRateShock{Label: "parallel -10 bp", Shifts: parallelShifts(-0.0010)},
	},

	// ── Stress parallels ─────────────────────────────────────
	{
		ID:    "parallel_plus_50",
		Label: "Parallel +50 bp",
		Shock: TreasuryRateShock{Label: "parallel +50 bp", Shifts: parallelShifts(0.0050)},
	},
	{
		ID:    "parallel_minus_50",
		Label: "Parallel -50 bp",
		Shock: TreasuryRateShock{Label: "parallel -50 bp", Shifts: parallelShifts(-0.0050)},
	},
	{
		ID:    "parallel_plus_100",
		Label: "Parallel +100 bp",
		Shock: TreasuryRateShock{Label: "parallel +100 bp", Shifts: parallelShifts(0.0100)},
	},
	{
		ID:    "parallel_minus_100",
		Label: "Parallel -100 bp",
		Shock: TreasuryRateShock{Label: "parallel -100 bp", Shifts: parallelShifts(-0.0100)},
	},

	// ── Key rate shocks (single tenor, +25 bp) ──────────────
	{
		ID:    "krd_2y_plus_25",
		Label: "2Y key rate +25 bp",
		Shock: TreasuryRateShock{Label: "2Y KRD +25 bp", Shifts: keyRateShift(24, 0.0025)},
	},
	{
		ID:    "krd_5y_plus_25",
		Label: "5Y key rate +25 bp",
		Shock: TreasuryRateShock{Label: "5Y KRD +25 bp", Shifts: keyRateShift(60, 0.0025)},
	},
	{
		ID:    "krd_10y_plus_25",
		Label: "10Y key rate +25 bp",
		Shock: TreasuryRateShock{Label: "10Y KRD +25 bp", Shifts: keyRateShift(120, 0.0025)},
	},
	{
		ID:    "krd_30y_plus_25",
		Label: "30Y key rate +25 bp",
		Shock: TreasuryRateShock{Label: "30Y KRD +25 bp", Shifts: keyRateShift(360, 0.0025)},
	},

	// ── Curve-shape adjustments ─────────────────────────────
	{
		ID:    "steepener_50",
		Label: "Steepener (short -50 bp / long +50 bp)",
		Shock: TreasuryRateShock{
			Label: "steepener 50",
			Shifts: map[uint32]float64{
				3:   -0.0050,
				12:  -0.0050,
				24:  -0.0025,
				60:  0.0,
				120: 0.0025,
				360: 0.0050,
			},
		},
	},
	{
		ID:    "flattener_50",
		Label: "Flattener (short +50 bp / long -50 bp)",
		Shock: TreasuryRateShock{
			Label: "flattener 50",
			Shifts: map[uint32]float64{
				3:   0.0050,
				12:  0.0050,
				24:  0.0025,
				60:  0.0,
				120: -0.0025,
				360: -0.0050,
			},
		},
	},
}

// LookupShock returns the catalog entry for the given id, or nil if not found.
func LookupShock(id string) *DirsaShockCatalogEntry {
	for i := range DirsaShockCatalog {
		if DirsaShockCatalog[i].ID == id {
			return &DirsaShockCatalog[i]
		}
	}
	return nil
}

// DirsaBaselinePresets is the list of baseline curve presets exposed in the UI.
// Currently only one — extend as the catalog grows (the Rust side matches on
// the same preset names in src/bin/rips-engine/dirsa.rs::resolve_named_baseline).
var DirsaBaselinePresets = []string{"treasury_20251231"}
