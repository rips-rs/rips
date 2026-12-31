package web

import (
	"html/template"
	"io"
	"net/http/httptest"
	"net/url"
	"reflect"
	"strings"
	"testing"

	"github.com/google/uuid"
	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

// TestTemplatesParse forces Go to execute this package's init block, which
// calls template.Must on every embedded template. A syntax error in any
// template panics here and fails the test.
func TestTemplatesParse(t *testing.T) {
	tmpls := []struct {
		name string
		ptr  interface{}
	}{
		{"dashboard", dashboardTmpl},
		{"jobDetail", jobDetailTmpl},
		{"productDetail", productDetailTmpl},
		{"assumptionDetail", assumptionDetailTmpl},
		{"bundleDetail", bundleDetailTmpl},
		{"tableDetail", tableDetailTmpl},
		{"lineageDetail", lineageDetailTmpl},
		{"comparison", comparisonTmpl},
		{"basisPanel", basisPanelTmpl},
		{"runs", runsTmpl},
		{"runDetail", runDetailTmpl},
		{"catalog", catalogTmpl},
		{"jobNew", jobNewTmpl},
		{"jobNewSet", jobNewSetTmpl},
		{"fileViewer", fileViewerTmpl},
	}
	for _, tt := range tmpls {
		if tt.ptr == nil {
			t.Errorf("%s template is nil", tt.name)
		}
	}
}

// TestDashboardExecutes renders the dashboard template against empty data to
// surface any undefined field references, wrong pipelines, or helper
// mismatches introduced during the aesthetic pass. The empty-data case is
// enough: template.Execute errors at the first undefined reference, and
// every range/if guard handles the empty case.
func TestDashboardExecutes(t *testing.T) {
	data := dashboardData{
		Jobs:    []jobs.Job{},
		Workers: []jobs.Worker{},
		Catalog: nil, // template guards on {{if .Catalog}}
	}
	if err := dashboardTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("dashboard template execute: %v", err)
	}
}

// TestJobNewExecutes renders the new-run form against empty data so any
// undefined field reference (added by the Audit & Trace section, in
// particular) surfaces here rather than at runtime.
func TestJobNewExecutes(t *testing.T) {
	data := jobNewData{}
	if err := jobNewTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("jobNew template execute: %v", err)
	}
}

// TestJobNewBundlePickers renders the new-run form with bundles + basis
// names populated (T-055) so the outer-loop select, the Advanced per-basis
// override block, and the basis_override[<basis>] field-name encoding all
// resolve against live data.
func TestJobNewBundlePickers(t *testing.T) {
	data := jobNewData{
		Bundles: []catalog.BundleView{
			{BundleID: "ul_standard_best_estimate_2025Q1", Description: "UL best estimate"},
			{BundleID: "ul_standard_statutory_2025Q1"},
		},
		BasisNames: []string{"best_estimate", "statutory"},
	}
	var buf strings.Builder
	if err := jobNewTmpl.ExecuteTemplate(&buf, "layout", data); err != nil {
		t.Fatalf("jobNew template execute: %v", err)
	}
	out := buf.String()
	for _, want := range []string{
		`name="outer_loop_bundle"`,
		"ul_standard_best_estimate_2025Q1",
		"Use product default",
		`name="basis_override[statutory]"`,
		`name="basis_override[best_estimate]"`,
		"per-basis overrides",
	} {
		if !strings.Contains(out, want) {
			t.Errorf("job_new bundle pickers missing %q", want)
		}
	}
}

// TestJobDetailExecutes renders the detail page in two states:
//   - active job with PreserveResults=false (delete/preserve UI hidden)
//   - completed job with PreserveResults=true (delete/preserve UI visible
//     and checkbox pre-checked)
//
// Catches missing fields, broken {{if .IsActive}} branches, and any
// future undefined-field reference on the new preserve/delete controls.
func TestJobDetailExecutes(t *testing.T) {
	cases := []struct {
		name string
		data jobDetailData
	}{
		{"active", jobDetailData{
			Job:      &jobs.Job{ID: uuid.New(), Status: jobs.StatusRunning, Owner: "test"},
			IsActive: true,
		}},
		{"completed-preserved", jobDetailData{
			Job: &jobs.Job{
				ID:              uuid.New(),
				Status:          jobs.StatusCompleted,
				Owner:           "test",
				PreserveResults: true,
			},
			IsActive: false,
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if err := jobDetailTmpl.ExecuteTemplate(io.Discard, "layout", tc.data); err != nil {
				t.Fatalf("jobDetail template execute (%s): %v", tc.name, err)
			}
		})
	}
}

// TestBuildTrendSparkline pins the geometry math for the trend
// viewer's SVG sparkline. Three cases: multi-point with current run
// in the middle (typical), single-point degenerate (x centered, y
// centered after padding), and all-points-equal degenerate (range
// padded to ±0.5 so the polyline doesn't collapse to a vertical line).
func TestBuildTrendSparkline(t *testing.T) {
	mkPoint := func(runID string, pct float64) ledger.DirectionChangeTrendPoint {
		return ledger.DirectionChangeTrendPoint{
			RunID:            uuid.MustParse(runID),
			PercentageChange: pct,
		}
	}

	t.Run("multi-point with current run highlighted", func(t *testing.T) {
		data := runDirectionChangesTrendData{
			Points: []ledger.DirectionChangeTrendPoint{
				mkPoint("11111111-1111-1111-1111-111111111111", 0.05),
				mkPoint("22222222-2222-2222-2222-222222222222", 0.15),
				mkPoint("33333333-3333-3333-3333-333333333333", 0.10),
			},
		}
		buildTrendSparkline(&data, "22222222-2222-2222-2222-222222222222")
		if len(data.Plot) != 3 {
			t.Fatalf("Plot length = %d, want 3", len(data.Plot))
		}
		// X coordinates: 10 (left margin), 360 (middle), 710 (right
		// margin + 700 width).
		if data.Plot[0].X != 10.0 {
			t.Errorf("Plot[0].X = %v, want 10.0", data.Plot[0].X)
		}
		if data.Plot[1].X != 360.0 {
			t.Errorf("Plot[1].X = %v, want 360.0", data.Plot[1].X)
		}
		if data.Plot[2].X != 710.0 {
			t.Errorf("Plot[2].X = %v, want 710.0", data.Plot[2].X)
		}
		// CurrentRunPos should point at index 1.
		if data.CurrentRunPos != 1 {
			t.Errorf("CurrentRunPos = %d, want 1", data.CurrentRunPos)
		}
		if !data.Plot[1].IsCurrent {
			t.Errorf("Plot[1].IsCurrent = false, want true")
		}
		if data.Plot[0].IsCurrent || data.Plot[2].IsCurrent {
			t.Errorf("non-current points should have IsCurrent=false")
		}
		// Max point (0.15 on Plot[1]) should be at the top of the
		// padded range — Y near marginY + (10% padding ÷ total range)
		// × 100. With 10% padding the Plot[1] y should equal
		// marginY + (0.10 × pad/total × 100). Just confirm Plot[1]
		// has the smallest Y (top) and Plot[0] the largest (bottom).
		if data.Plot[1].Y >= data.Plot[0].Y {
			t.Errorf("Plot[1] (max pct) Y = %v should be < Plot[0] Y = %v",
				data.Plot[1].Y, data.Plot[0].Y)
		}
		if data.Plot[1].Y >= data.Plot[2].Y {
			t.Errorf("Plot[1] (max pct) Y = %v should be < Plot[2] Y = %v",
				data.Plot[1].Y, data.Plot[2].Y)
		}
		// Zero baseline: all pcts > 0, so zero is below MinPct
		// (after padding) → ZeroLineY should be -1 (suppressed).
		// MinPct after 10% pad is ~0.04 (still > 0).
		if data.ZeroLineY >= 0 {
			t.Errorf("ZeroLineY = %v, want -1 (zero outside range)", data.ZeroLineY)
		}
	})

	t.Run("single point centers x and zero-line shows when straddling", func(t *testing.T) {
		data := runDirectionChangesTrendData{
			Points: []ledger.DirectionChangeTrendPoint{
				mkPoint("11111111-1111-1111-1111-111111111111", -0.05),
			},
		}
		buildTrendSparkline(&data, "")
		if len(data.Plot) != 1 {
			t.Fatalf("Plot length = %d, want 1", len(data.Plot))
		}
		// Single point: x = marginX + plotWidth/2 = 10 + 350 = 360.
		if data.Plot[0].X != 360.0 {
			t.Errorf("Plot[0].X = %v, want 360.0 (centered)", data.Plot[0].X)
		}
		// Range was 0 (single point) → padded to ±0.5 → MinPct = -0.55,
		// MaxPct = 0.45. Zero is inside that range → baseline rendered.
		if data.ZeroLineY < 0 {
			t.Errorf("ZeroLineY = %v, want >= 0 (zero in padded range)", data.ZeroLineY)
		}
		// CurrentRunPos = -1 because empty currentRunID never matches.
		if data.CurrentRunPos != -1 {
			t.Errorf("CurrentRunPos = %d, want -1", data.CurrentRunPos)
		}
	})

	t.Run("all points equal degenerates gracefully", func(t *testing.T) {
		data := runDirectionChangesTrendData{
			Points: []ledger.DirectionChangeTrendPoint{
				mkPoint("11111111-1111-1111-1111-111111111111", 0.10),
				mkPoint("22222222-2222-2222-2222-222222222222", 0.10),
				mkPoint("33333333-3333-3333-3333-333333333333", 0.10),
			},
		}
		buildTrendSparkline(&data, "")
		// All three should land on the same Y (the center of the
		// padded range, since the unpadded range was 0).
		if data.Plot[0].Y != data.Plot[1].Y || data.Plot[1].Y != data.Plot[2].Y {
			t.Errorf("equal pcts should produce equal Ys; got %v, %v, %v",
				data.Plot[0].Y, data.Plot[1].Y, data.Plot[2].Y)
		}
	})

	t.Run("empty points slice is a no-op", func(t *testing.T) {
		data := runDirectionChangesTrendData{}
		buildTrendSparkline(&data, "anything")
		if data.Plot != nil {
			t.Errorf("Plot should remain nil; got %v", data.Plot)
		}
		if data.CurrentRunPos != -1 {
			t.Errorf("CurrentRunPos = %d, want -1", data.CurrentRunPos)
		}
		if data.ZeroLineY != -1 {
			t.Errorf("ZeroLineY = %v, want -1", data.ZeroLineY)
		}
	})
}

// TestRunDirectionChangesTrendExecutes pins that the trend template
// renders without errors against a synthetic data payload — catches
// any template syntax error or undefined helper at test time.
func TestRunDirectionChangesTrendExecutes(t *testing.T) {
	data := runDirectionChangesTrendData{
		BaseRunID: "test-run",
		BlockID:   "BLK_A",
		Month:     12,
		Kind:      "reserve_jump",
		Available: true,
		Points: []ledger.DirectionChangeTrendPoint{
			{
				RunID:            uuid.MustParse("11111111-1111-1111-1111-111111111111"),
				PercentageChange: 0.05,
				Detail:           "first",
			},
			{
				RunID:            uuid.MustParse("22222222-2222-2222-2222-222222222222"),
				PercentageChange: 0.15,
				Detail:           "second (current)",
			},
		},
	}
	buildTrendSparkline(&data, "22222222-2222-2222-2222-222222222222")
	if err := runDirChangesTrendTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("trend template execute: %v", err)
	}
}

// TestRunDirectionChangesTrendEmptyExecutes pins the empty-state
// rendering path (Available=true, no points) — the template should
// fall through to the "No history found" card without touching the
// SVG or the table.
func TestRunDirectionChangesTrendEmptyExecutes(t *testing.T) {
	data := runDirectionChangesTrendData{
		BaseRunID:     "test-run",
		BlockID:       "BLK_A",
		Month:         12,
		Kind:          "reserve_jump",
		Available:     true,
		CurrentRunPos: -1,
		ZeroLineY:     -1,
	}
	if err := runDirChangesTrendTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("trend template (empty) execute: %v", err)
	}
}

// TestJoinDirectionChangePatterns pins the join semantics that pair
// each event in the current run with its cross-run aggregate. Three
// flavours that the patterns page must distinguish: an event seen
// in this run only (IsNew), an event seen in roughly half of recent
// runs (IsChronic), and an event seen in a few recent runs but below
// the chronic threshold (badge says "N/M" without highlighting).
func TestJoinDirectionChangePatterns(t *testing.T) {
	cat := "statutory"
	events := []ledger.DirectionChangeRow{
		{
			BlockID:          "BLK_A",
			Month:            12,
			Kind:             "reserve_jump",
			Category:         &cat,
			PercentageChange: 0.23,
			Detail:           "chronic case",
		},
		{
			BlockID:          "BLK_B",
			Month:            6,
			Kind:             "av_collapse",
			PercentageChange: -0.55,
			Detail:           "new case (only this run)",
		},
		{
			BlockID:          "BLK_C",
			Month:            3,
			Kind:             "earned_rate_swing",
			PercentageChange: 0.30,
			Detail:           "occasional case",
		},
	}
	patterns := []ledger.DirectionChangePattern{
		// Chronic — 12 of 20 recent runs hit this key.
		{
			BlockID:         "BLK_A",
			Month:           12,
			Kind:            "reserve_jump",
			OccurrenceCount: 12,
			MinPct:          0.18,
			MaxPct:          0.27,
			MedianPct:       0.22,
		},
		// New — only the current run has this key in the recent
		// window. OccurrenceCount = 1 → IsNew.
		{
			BlockID:         "BLK_B",
			Month:           6,
			Kind:            "av_collapse",
			OccurrenceCount: 1,
			MinPct:          -0.55,
			MaxPct:          -0.55,
			MedianPct:       -0.55,
		},
		// Occasional — 4 of 20 (below chronic threshold of 10).
		{
			BlockID:         "BLK_C",
			Month:           3,
			Kind:            "earned_rate_swing",
			OccurrenceCount: 4,
			MinPct:          0.12,
			MaxPct:          0.30,
			MedianPct:       0.18,
		},
	}

	rows := joinDirectionChangePatterns(events, patterns, 20)
	if len(rows) != 3 {
		t.Fatalf("expected 3 rows, got %d", len(rows))
	}

	// Row 0: chronic
	r0 := rows[0]
	if !r0.IsChronic {
		t.Errorf("BLK_A row: IsChronic = false, want true (12/20)")
	}
	if r0.IsNew {
		t.Errorf("BLK_A row: IsNew = true, want false")
	}
	if r0.OccurrenceCount != 12 {
		t.Errorf("BLK_A row: OccurrenceCount = %d, want 12", r0.OccurrenceCount)
	}
	if r0.MedianPct != 0.22 {
		t.Errorf("BLK_A row: MedianPct = %v, want 0.22", r0.MedianPct)
	}
	if r0.ThisRunPct != 0.23 {
		t.Errorf("BLK_A row: ThisRunPct = %v, want 0.23", r0.ThisRunPct)
	}

	// Row 1: new
	r1 := rows[1]
	if !r1.IsNew {
		t.Errorf("BLK_B row: IsNew = false, want true (1/20)")
	}
	if r1.IsChronic {
		t.Errorf("BLK_B row: IsChronic = true, want false")
	}
	if r1.OccurrenceCount != 1 {
		t.Errorf("BLK_B row: OccurrenceCount = %d, want 1", r1.OccurrenceCount)
	}

	// Row 2: occasional — neither new nor chronic. Threshold is
	// ceil(20 / 2) = 10; 4 < 10 → not chronic. 4 != 1 → not new.
	r2 := rows[2]
	if r2.IsNew {
		t.Errorf("BLK_C row: IsNew = true, want false (4/20)")
	}
	if r2.IsChronic {
		t.Errorf("BLK_C row: IsChronic = true, want false (4 < 10)")
	}
	if r2.OccurrenceCount != 4 {
		t.Errorf("BLK_C row: OccurrenceCount = %d, want 4", r2.OccurrenceCount)
	}
}

// TestJoinDirectionChangePatternsMissingAggregate pins the defensive
// fallback path: if an event in the current run somehow doesn't have
// a matching aggregate (e.g. ClickHouse returned empty patterns slice
// because this run is outside the recent window), the row is treated
// as "new" with min/max/median collapsed onto this run's value.
func TestJoinDirectionChangePatternsMissingAggregate(t *testing.T) {
	events := []ledger.DirectionChangeRow{
		{
			BlockID:          "BLK_X",
			Month:            1,
			Kind:             "premium_shift",
			PercentageChange: 0.42,
			Detail:           "no matching aggregate",
		},
	}
	rows := joinDirectionChangePatterns(events, nil, 20)
	if len(rows) != 1 {
		t.Fatalf("expected 1 row, got %d", len(rows))
	}
	r := rows[0]
	if !r.IsNew {
		t.Errorf("missing-aggregate row: IsNew = false, want true")
	}
	if r.OccurrenceCount != 1 {
		t.Errorf("missing-aggregate row: OccurrenceCount = %d, want 1", r.OccurrenceCount)
	}
	// Min / max / median should equal this run's pct for the fallback.
	if r.MinPct != 0.42 || r.MaxPct != 0.42 || r.MedianPct != 0.42 {
		t.Errorf("missing-aggregate row: min/max/median = %v/%v/%v, want all 0.42",
			r.MinPct, r.MaxPct, r.MedianPct)
	}
}

// TestRunDirectionChangesPatternsExecutes pins the patterns template
// renders without errors against a synthetic data payload covering
// all three badge states (new, chronic, occasional).
func TestRunDirectionChangesPatternsExecutes(t *testing.T) {
	cat := "statutory"
	data := runDirectionChangesPatternsData{
		RunID:         "test-run",
		Available:     true,
		RunLimit:      20,
		TotalEvents:   3,
		NewEvents:     1,
		ChronicEvents: 1,
		Rows: []directionChangePatternRow{
			{
				BlockID:         "BLK_A",
				Month:           12,
				Kind:            "reserve_jump",
				Category:        &cat,
				ThisRunPct:      0.23,
				Detail:          "chronic",
				OccurrenceCount: 12,
				MinPct:          0.18,
				MaxPct:          0.27,
				MedianPct:       0.22,
				IsChronic:       true,
			},
			{
				BlockID:         "BLK_B",
				Month:           6,
				Kind:            "av_collapse",
				ThisRunPct:      -0.55,
				Detail:          "new",
				OccurrenceCount: 1,
				MinPct:          -0.55,
				MaxPct:          -0.55,
				MedianPct:       -0.55,
				IsNew:           true,
			},
			{
				BlockID:         "BLK_C",
				Month:           3,
				Kind:            "earned_rate_swing",
				ThisRunPct:      0.30,
				Detail:          "occasional",
				OccurrenceCount: 4,
				MinPct:          0.12,
				MaxPct:          0.30,
				MedianPct:       0.18,
			},
		},
	}
	if err := runDirChangesPatternsTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("patterns template execute: %v", err)
	}
}

// TestRunDirectionChangesPatternsEmptyExecutes pins the empty-state
// rendering — Available=true with no rows falls through to the
// "no events recorded" card without touching the table.
func TestRunDirectionChangesPatternsEmptyExecutes(t *testing.T) {
	data := runDirectionChangesPatternsData{
		RunID:     "test-run",
		Available: true,
		RunLimit:  20,
	}
	if err := runDirChangesPatternsTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("patterns template (empty) execute: %v", err)
	}
}

// TestJoinDiagnosticPatterns mirrors TestJoinDirectionChangePatterns
// for the per-policy diagnostics surface. Three flavors: a chronic
// row (in 12 of last 20 runs), a new row (only this run), and an
// occasional row (4 of 20 — below the chronic threshold of 10).
func TestJoinDiagnosticPatterns(t *testing.T) {
	events := []ledger.BlockDiagnosticRow{
		{
			BlockID:         "BLK_A",
			Month:           12,
			Category:        "NegativeAccountValue",
			Severity:        "WARN",
			Count:           42,
			SamplePolicyIDs: "P1,P2,P3",
		},
		{
			BlockID:         "BLK_B",
			Month:           6,
			Category:        "ReserveCalculationFailed",
			Severity:        "ERROR",
			Count:           1,
			SamplePolicyIDs: "P99",
		},
		{
			BlockID:         "BLK_C",
			Month:           3,
			Category:        "PolicyStepFailed",
			Severity:        "ERROR",
			Count:           7,
			SamplePolicyIDs: "P10,P11",
		},
	}
	patterns := []ledger.BlockDiagnosticPattern{
		{
			BlockID:         "BLK_A",
			Month:           12,
			Category:        "NegativeAccountValue",
			OccurrenceCount: 12,
			SumCount:        500,
			MaxCount:        50,
			MedianCount:     40,
		},
		{
			BlockID:         "BLK_B",
			Month:           6,
			Category:        "ReserveCalculationFailed",
			OccurrenceCount: 1,
			SumCount:        1,
			MaxCount:        1,
			MedianCount:     1,
		},
		{
			BlockID:         "BLK_C",
			Month:           3,
			Category:        "PolicyStepFailed",
			OccurrenceCount: 4,
			SumCount:        20,
			MaxCount:        7,
			MedianCount:     5,
		},
	}

	rows := joinDiagnosticPatterns(events, patterns, 20)
	if len(rows) != 3 {
		t.Fatalf("expected 3 rows, got %d", len(rows))
	}

	// Row 0: chronic (12/20 ≥ 10)
	if !rows[0].IsChronic || rows[0].IsNew {
		t.Errorf("row 0 (BLK_A): want chronic, got chronic=%v new=%v",
			rows[0].IsChronic, rows[0].IsNew)
	}
	if rows[0].OccurrenceCount != 12 {
		t.Errorf("row 0: OccurrenceCount = %d, want 12", rows[0].OccurrenceCount)
	}
	if rows[0].MedianCount != 40 {
		t.Errorf("row 0: MedianCount = %v, want 40", rows[0].MedianCount)
	}
	if rows[0].SamplePolicyIDs != "P1,P2,P3" {
		t.Errorf("row 0: SamplePolicyIDs = %q, want P1,P2,P3", rows[0].SamplePolicyIDs)
	}

	// Row 1: new (1/20)
	if !rows[1].IsNew || rows[1].IsChronic {
		t.Errorf("row 1 (BLK_B): want new, got new=%v chronic=%v",
			rows[1].IsNew, rows[1].IsChronic)
	}

	// Row 2: occasional (4/20 — below chronic threshold of 10, above new)
	if rows[2].IsNew || rows[2].IsChronic {
		t.Errorf("row 2 (BLK_C): want neither, got new=%v chronic=%v",
			rows[2].IsNew, rows[2].IsChronic)
	}
	if rows[2].OccurrenceCount != 4 {
		t.Errorf("row 2: OccurrenceCount = %d, want 4", rows[2].OccurrenceCount)
	}
}

// TestJoinDiagnosticPatternsMissingAggregate pins the defensive
// fallback for events without a matching aggregate row — collapse
// to "new" with sum/max/median = this run's count.
func TestJoinDiagnosticPatternsMissingAggregate(t *testing.T) {
	events := []ledger.BlockDiagnosticRow{
		{
			BlockID:  "BLK_X",
			Month:    1,
			Category: "AssumptionOutOfRange",
			Severity: "WARN",
			Count:    5,
		},
	}
	rows := joinDiagnosticPatterns(events, nil, 20)
	if len(rows) != 1 {
		t.Fatalf("expected 1 row, got %d", len(rows))
	}
	if !rows[0].IsNew {
		t.Errorf("missing-aggregate row: IsNew = false, want true")
	}
	if rows[0].SumCount != 5 || rows[0].MaxCount != 5 || rows[0].MedianCount != 5 {
		t.Errorf("missing-aggregate row: stats = sum=%d max=%d median=%v, want all 5",
			rows[0].SumCount, rows[0].MaxCount, rows[0].MedianCount)
	}
}

// TestRunDiagnosticsExecutes pins the single-run diagnostics
// template renders against a synthetic data payload.
func TestRunDiagnosticsExecutes(t *testing.T) {
	data := runDiagnosticsData{
		RunID:     "test-run",
		Available: true,
		Rows: []ledger.BlockDiagnosticRow{
			{
				BlockID:         "BLK_A",
				Month:           12,
				Category:        "NegativeAccountValue",
				Severity:        "WARN",
				Count:           42,
				SamplePolicyIDs: "P1,P2,P3",
			},
		},
		CategoryCounts: map[string]uint64{"NegativeAccountValue": 42},
		SeverityCounts: map[string]int{"WARN": 1},
	}
	if err := runDiagnosticsTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("diagnostics template execute: %v", err)
	}
}

// TestRunDiagnosticsWithThresholdBreachExecutes pins the banner
// rendering for runs with one or more rate threshold breaches.
// Catches any template syntax error in the new banner block.
func TestRunDiagnosticsWithThresholdBreachExecutes(t *testing.T) {
	data := runDiagnosticsData{
		RunID:     "test-run",
		Available: true,
		Rows: []ledger.BlockDiagnosticRow{
			{
				BlockID:         "BLK_A",
				Month:           12,
				Category:        "NegativeAccountValue",
				Severity:        "WARN",
				Count:           5000,
				SamplePolicyIDs: "P1,P2,P3,P4,P5",
			},
		},
		CategoryCounts: map[string]uint64{"NegativeAccountValue": 5000},
		SeverityCounts: map[string]int{"WARN": 1},
		ThresholdBreaches: []catalog.ThresholdBreach{
			{
				Category:     "NegativeAccountValue",
				Count:        5000,
				PolicyMonths: 60000,
				Rate:         5000.0 / 60000.0,
				Threshold:    0.05,
			},
		},
	}
	if err := runDiagnosticsTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("diagnostics template (with threshold breach) execute: %v", err)
	}
}

// TestRunDiagnosticsEmptyExecutes pins the empty-state path.
func TestRunDiagnosticsEmptyExecutes(t *testing.T) {
	data := runDiagnosticsData{
		RunID:     "test-run",
		Available: true,
	}
	if err := runDiagnosticsTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("diagnostics template (empty) execute: %v", err)
	}
}

// TestRunDiagnosticsPatternsExecutes pins the patterns template
// with all three badge tiers populated.
func TestRunDiagnosticsPatternsExecutes(t *testing.T) {
	data := runDiagnosticsPatternsData{
		RunID:         "test-run",
		Available:     true,
		RunLimit:      20,
		TotalEvents:   3,
		NewEvents:     1,
		ChronicEvents: 1,
		Rows: []diagnosticsPatternRow{
			{
				BlockID:         "BLK_A",
				Month:           12,
				Category:        "NegativeAccountValue",
				Severity:        "WARN",
				ThisRunCount:    42,
				OccurrenceCount: 12,
				SumCount:        500,
				MaxCount:        50,
				MedianCount:     40,
				IsChronic:       true,
			},
			{
				BlockID:         "BLK_B",
				Month:           6,
				Category:        "ReserveCalculationFailed",
				Severity:        "ERROR",
				ThisRunCount:    1,
				OccurrenceCount: 1,
				IsNew:           true,
			},
			{
				BlockID:         "BLK_C",
				Month:           3,
				Category:        "PolicyStepFailed",
				Severity:        "ERROR",
				ThisRunCount:    7,
				OccurrenceCount: 4,
				MedianCount:     5,
				MaxCount:        7,
			},
		},
	}
	if err := runDiagnosticsPatternsTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("diagnostics patterns template execute: %v", err)
	}
}

// TestRunAuditWithReservesExecutes renders the audit page with a
// synthetic AuditOutput that has reserve breakdowns populated, so any
// template syntax error in the new "Reserves by Valuation Basis"
// section surfaces here rather than only when a recipe-driven run
// hits production. Covers the three-deep nested range over
// CurrentRollforward → SortedReserves → cells, the printf-built
// trace field names, and the conditional Reported pointer rendering.
func TestRunAuditWithReservesExecutes(t *testing.T) {
	reportedVal := 75_000.0
	data := runAuditData{
		RunID: "test_run",
		Audit: &catalog.AuditOutput{
			RunID:      "test_run",
			AuditCount: 1,
			Policies: []catalog.AuditPolicyOutput{
				{
					PolicyID: "P_AUDIT",
					CurrentRollforward: []catalog.AuditMonthlyPeriod{
						{Month: 1},
						{
							Month: 7,
							Reserves: map[string]catalog.AuditReserveBreakdown{
								"statutory": {
									Nsl:           12_305.27,
									Subtotal:      13_000.0,
									Floored:       13_060.81,
									Crvm:          13_000.0,
									Prospective:   13_000.0,
									AdequacyRatio: 1.0,
									Deficiency:    0.0,
									OffsetTotal:   -755.54,
								},
								"tax": {
									Nsl:           10_000.0,
									Subtotal:      10_000.0,
									Floored:       10_000.0,
									Crvm:          10_000.0,
									Prospective:   10_000.0,
									AdequacyRatio: 1.0,
									Reported:      &reportedVal,
								},
							},
						},
					},
				},
			},
		},
	}
	if err := runAuditTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("runAudit template execute: %v", err)
	}
}

// TestJobNewSetExecutes renders the run-set form against empty data so the
// shared _job_form_fields partial and the variants/preview sections
// surface any undefined references at compile-test time.
func TestJobNewSetExecutes(t *testing.T) {
	data := jobNewData{}
	if err := jobNewSetTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("jobNewSet template execute: %v", err)
	}
}

// TestCatalogExecutes renders the standalone /catalog page with a nil
// catalog to verify the empty-state branch and the surrounding layout
// have no template errors. The populated branch is exercised by the
// runs page tests since they share the InspectCatalog shape.
func TestCatalogExecutes(t *testing.T) {
	data := catalogData{Catalog: nil}
	if err := catalogTmpl.ExecuteTemplate(io.Discard, "layout", data); err != nil {
		t.Fatalf("catalog template execute: %v", err)
	}
}

// TestDiscountModeRenders exercises the two spot-rate-discount portal surfaces:
// the bundle catalog table and the run-detail "Discounting & Bundles" section.
// html/template resolves field names at execution time, so this catches a
// typo'd .DiscountMode / .BasisBundles / .OuterLoopBundle reference that the
// parse-time TestTemplatesParse cannot.
func TestDiscountModeRenders(t *testing.T) {
	// Bundle catalog page — one bundle carrying a spot-rate discount mode.
	cat := &catalog.InspectCatalog{
		Bundles: []catalog.BundleView{{
			BundleID:       "ul_standard_statutory_2025Q1",
			EffectiveStart: "2025-01-01",
			DiscountMode:   "derive_from_yield(A/Corporate, 90bps, f=2)",
			DiscountRate:   0.0425,
			MortalityTable: "2017_cso",
			FileHash:       "abc123def456789",
		}},
	}
	var catBuf strings.Builder
	if err := catalogTmpl.ExecuteTemplate(&catBuf, "layout", catalogData{Catalog: cat}); err != nil {
		t.Fatalf("catalog template execute: %v", err)
	}
	for _, want := range []string{"Assumption Bundles", "derive_from_yield(A/Corporate, 90bps, f=2)"} {
		if !strings.Contains(catBuf.String(), want) {
			t.Errorf("catalog page missing %q", want)
		}
	}

	// Run-detail page — outer-loop bundle + a per-basis bundle.
	run := &catalog.Run{
		RunID:  "test-run",
		Status: "completed",
		// Keyed by PRODUCT ID: per-product-assumptions made
		// RunManifest.outer_loop_bundle and .basis_bundles product-keyed. The
		// bundle ids below keep their ul_standard_* names because that is what
		// the bundle files are called; only the map key is the product.
		OuterLoopBundle: map[string]catalog.ResolvedBundleRef{
			"UL_2025_Standard": {
				BundleID:        "ul_standard_best_estimate_2025Q1",
				EffectiveStart:  "2025-01-01",
				DiscountMode:    "flat(0.045)",
				EarnedRateMode:  "from_assets",
				SourceTag:       "production",
				OuterLoopSource: "product_best_estimate",
			},
		},
		BasisBundles: map[string]map[string]catalog.ResolvedBundleRef{
			"UL_2025_Standard": {"statutory": {
				BundleID:       "ul_standard_statutory_2025Q1",
				EffectiveStart: "2025-01-01",
				DiscountMode:   "curves_per_step(curves/by_step.csv)",
				EarnedRateMode: "naer(start=portfolio, A +90bps @120mo, runoff 84mo)",
				SourceTag:      "production",
			}},
		},
		// reinvest-config R1 (REQ-032): per-block reinvestment strategy labels.
		ReinvestmentModes: map[string]string{
			"ul_standard_F_NS_age45":  "months_of_outflow(3) → 20/40/30/10 @ 24/60/120/360mo, NAIC 2 Corporate, min $10000",
			"gul_lifetime_M_NS_age60": "legacy_threshold",
		},
		// reinvest-asset-classes R2 (REQ-151): AG 53 PHNY review crossings.
		PhnyFlags: map[string]string{
			"ul_standard_F_NS_age45/direct_lending@60mo": "net_spread 3.4% > 3%",
		},
	}
	// scenario-based-reserve: the computed CALM/SBA "unfolding" series.
	scenarioReserves := []scenarioReserveSeries{
		{
			BlockID:         "LIFE_SBA",
			Name:            "sba_bel",
			ConsumptionMode: "report_only",
			AnyTruncated:    true,
			Rows: []catalog.ScenarioReserveRow{
				{BlockID: "LIFE_SBA", ValuationMonth: 0, Name: "sba_bel", ReserveValue: 1234567.0, ConsumptionMode: "report_only", BindingScenario: "low-for-long", Truncated: true},
				{BlockID: "LIFE_SBA", ValuationMonth: 1, Name: "sba_bel", ReserveValue: 1200000.0, ConsumptionMode: "report_only", BindingScenario: "low-for-long", Truncated: true},
			},
		},
	}
	var runBuf strings.Builder
	if err := runDetailTmpl.ExecuteTemplate(&runBuf, "layout", runDetailData{Run: run, ScenarioReserves: scenarioReserves}); err != nil {
		t.Fatalf("run_detail template execute: %v", err)
	}
	out := runBuf.String()
	for _, want := range []string{
		"Discounting",
		"flat(0.045)",
		"curves_per_step(curves/by_step.csv)",
		"statutory",
		// PR-5: per-bundle earned-rate mode renders (outer-loop + per-basis).
		"from_assets",
		// html/template escapes '+' to &#43; (the browser decodes it), so
		// assert on substrings that avoid the escaped char.
		"naer(start=portfolio",
		"runoff 84mo)",
		// T-054: bundle ids link to the T-042 detail page, and the
		// outer-loop selection discriminator renders human-readable.
		`href="/bundles/ul_standard_best_estimate_2025Q1"`,
		`href="/bundles/ul_standard_statutory_2025Q1"`,
		"best-estimate default",
		// reinvest-config R1 (REQ-032): per-block reinvestment strategy
		// section renders from the manifest's reinvestment_modes map.
		// html/template escapes '→', so assert on substrings around it.
		"Reinvestment",
		"months_of_outflow(3)",
		"NAIC 2 Corporate, min $10000",
		"legacy_threshold",
		"ul_standard_F_NS_age45",
		// reinvest-asset-classes R2 (REQ-151): PHNY review section renders.
		"AG 53 PHNY Review",
		"direct_lending@60mo",
		"net_spread 3.4% &gt; 3%",
		// scenario-based-reserve (PR-3): the computed CALM/SBA unfolding section.
		"Scenario-Based Reserve (CALM / SBA)",
		"LIFE_SBA",
		"sba_bel",
		"report_only",
		"low-for-long",
		"1,234,567",
		"truncated",
	} {
		if !strings.Contains(out, want) {
			t.Errorf("run_detail page missing %q", want)
		}
	}
}

// TestBundleDetailRenders exercises the /bundles/{id} detail page (T-042). It
// renders a fully-populated bundle so every section card resolves its fields,
// and asserts the consumed/schema-only status chips render from the engine's
// per-bundle SectionStatus. html/template resolves field names at execution
// time, so a typo'd .Sections.* reference surfaces here, not just at parse
// time — including a chip key that no longer matches what the engine emits.
func TestBundleDetailRenders(t *testing.T) {
	bundle := catalog.BundleView{
		BundleID:       "pricing_2025Q1",
		FileName:       "assumptions/use-cases/pricing_2025Q1.toml",
		FileHash:       "abc123def456",
		EffectiveStart: "2025-01-01",
		Description:    "UL pricing study",
		DiscountRate:   0.060,
		DiscountMode:   "flat(0.06)",
		MortalityTable: "2024_cso",
		Sections: catalog.BundleSectionDetail{
			Discount:       "flat(0.06)",
			Inflation:      "flat 0.025",
			MortalityTable: "2024_cso",
			MortalityAdjustments: []catalog.AdjustmentRow{
				{Name: "Company Experience", AdjType: "overall_factor", Detail: "0.92"},
			},
			LapseBaseTable: "lapse_ul_standard_2025",
			LapseShock:     "policy year 11 × 2.5",
			LapseDynamic:   "itm_sensitive: max(0.0, x)",
			PremiumFunding: "PayToTarget · lapse-prevention top-up",
			Withdrawals:    "util=0.05 · PercentOfAV(0.04)",
			Loans:          "util=0.02 · InterestOnly",
			ExpenseItems: []catalog.ExpenseRow{
				{Name: "Underwriting", Amount: 250, Basis: "PerPolicy", Timing: "AtIssue", Deferrable: true, Inflates: true, YearRange: "all years"},
			},
			CommissionItems: []catalog.CommissionRow{
				{Name: "First Year — Up to Target", Rate: 0.55, Basis: "PercentOfPremiumUpToTarget", YearRange: "yrs 1–1", Deferrable: true},
			},
			CreditedRate: "SpreadOffEarned · spread=0.015 · cap=0.08",
		},
	}
	// The status now arrives from the engine on the bundle itself, keyed by
	// TOML path. These are the answers `section_statuses` gives for a bundle
	// shaped like this one: expense rows present, so `[inflation]` has
	// something to inflate.
	bundle.SectionStatus = map[string]catalog.SectionStatus{
		"discount":                 {Consumed: true},
		"mortality":                {Consumed: true},
		"behavior.lapse.base":      {Consumed: true},
		"earned_rate":              {Consumed: true, Note: "read when this bundle drives the outer loop"},
		"inflation":                {Consumed: true, Note: "inflates this bundle's dollar-basis expense rows"},
		"expenses":                 {Consumed: true},
		"behavior.lapse.shock":     {Consumed: false, Stated: true},
		"behavior.lapse.dynamic":   {Consumed: false, Stated: true},
		"behavior.premium_funding": {Consumed: false, Stated: true},
		"behavior.withdrawals":     {Consumed: true, Stated: true, Note: "read by a variable annuity's elective withdrawal (utilization); unread by every other product"},
		"behavior.loans":           {Consumed: true, Stated: true},
		"commissions":              {Consumed: true, Stated: true},
		"credited_rate":            {Consumed: false, Stated: true},
		"index_returns":            {Consumed: true, Stated: true, Note: "read by an IUL product's index segments on the current basis"},
	}
	data := bundleDetailData{
		Bundle:        &bundle,
		AllBundles:    []catalog.BundleView{bundle},
		SectionStatus: bundle.SectionStatus,
	}
	var buf strings.Builder
	if err := bundleDetailTmpl.ExecuteTemplate(&buf, "layout", data); err != nil {
		t.Fatalf("bundle_detail template execute: %v", err)
	}
	out := buf.String()
	for _, want := range []string{
		"pricing_2025Q1",
		"flat(0.06)",
		"Company Experience",
		"policy year 11 × 2.5",
		"PayToTarget · lapse-prevention top-up",
		"Underwriting",
		"First Year — Up to Target",
		"SpreadOffEarned · spread=0.015 · cap=0.08",
		"CONSUMED",    // discount / mortality / lapse base / earned rate / inflation / expenses
		"SCHEMA-ONLY", // lapse shock / dynamic / premium funding / withdrawals / loans / commissions / credited rate
		// The note rides the chip's tooltip, so an auditor is told WHY a
		// section is consumed when the answer turns on this bundle's contents.
		"inflates this bundle&#39;s dollar-basis expense rows",
	} {
		if !strings.Contains(out, want) {
			t.Errorf("bundle_detail page missing %q", want)
		}
	}
}

// TestFileViewerExecutes renders each branch of the file viewer template
// (TOML / CSV / oversized) against representative data so any undefined
// reference shows up here.
func TestFileViewerExecutes(t *testing.T) {
	cases := []struct {
		name string
		data fileViewerData
	}{
		{
			name: "toml",
			data: fileViewerData{
				Path: "products/foo.toml", Kind: "toml",
				Hash: "abc123", HashShort: "abc123", SizeBytes: 42,
				DownloadURL: "/catalog/file/raw?path=products/foo.toml",
				TextLines:   []fileLine{{Num: 1, Text: "[product]"}, {Num: 2, Text: "id = \"x\""}},
			},
		},
		{
			name: "csv",
			data: fileViewerData{
				Path: "tables/foo.csv", Kind: "csv",
				Hash: "def456", HashShort: "def456", SizeBytes: 128,
				DownloadURL:   "/catalog/file/raw?path=tables/foo.csv",
				CSVHeader:     []string{"age", "rate"},
				CSVRows:       [][]string{{"25", "0.001"}, {"26", "0.0011"}},
				RowCountTotal: 2,
			},
		},
		{
			name: "csv-truncated",
			data: fileViewerData{
				Path: "tables/large.csv", Kind: "csv",
				Hash: "f00f", HashShort: "f00f", SizeBytes: 4096,
				DownloadURL:   "/catalog/file/raw?path=tables/large.csv",
				CSVHeader:     []string{"a"},
				CSVRows:       [][]string{{"1"}, {"2"}},
				RowCountTotal: 1234,
				Truncated:     true,
			},
		},
		{
			name: "oversize",
			data: fileViewerData{
				Path: "tables/huge.csv", Kind: "csv",
				Hash: "deadbeef", HashShort: "deadbeef", SizeBytes: 5_000_000,
				DownloadURL: "/catalog/file/raw?path=tables/huge.csv",
				TooLarge:    true,
			},
		},
		{
			name: "empty-toml",
			data: fileViewerData{
				Path: "products/empty.toml", Kind: "toml",
				Hash: "0", HashShort: "0", SizeBytes: 0,
				DownloadURL: "/catalog/file/raw?path=products/empty.toml",
			},
		},
	}
	for _, tc := range cases {
		tc := tc
		t.Run(tc.name, func(t *testing.T) {
			if err := fileViewerTmpl.ExecuteTemplate(io.Discard, "layout", tc.data); err != nil {
				t.Fatalf("file viewer template execute: %v", err)
			}
		})
	}
}

// TestClassifyEngineDrift pins the verify-page drift logic. Every branch
// surfaces in the template as a different message; getting the
// classification wrong would mislead an auditor about reproducibility.
func TestClassifyEngineDrift(t *testing.T) {
	clean := func(sha string) *catalog.EngineBuild {
		return &catalog.EngineBuild{GitSHA: sha, GitShort: sha[:8], GitDirty: false}
	}
	dirty := func(sha string) *catalog.EngineBuild {
		return &catalog.EngineBuild{GitSHA: sha, GitShort: sha[:8], GitDirty: true}
	}
	cases := []struct {
		name        string
		run, server *catalog.EngineBuild
		want        string
	}{
		{"both nil", nil, nil, "no-run-info"},
		{"run nil", nil, clean("abc12345"), "no-run-info"},
		{"server nil", clean("abc12345"), nil, "no-server-info"},
		{"matching clean", clean("abc12345"), clean("abc12345"), "match"},
		{"different shas", clean("abc12345"), clean("def67890"), "drift"},
		{"dirty run trumps everything", dirty("abc12345"), clean("abc12345"), "dirty-run"},
		{"dirty run vs different sha", dirty("abc12345"), clean("def67890"), "dirty-run"},
		{"matching sha but server dirty", clean("abc12345"), dirty("abc12345"), "dirty-server"},
		{"different shas dirty server still drifts", clean("abc12345"), dirty("def67890"), "drift"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := classifyEngineDrift(tc.run, tc.server); got != tc.want {
				t.Errorf("got %q, want %q", got, tc.want)
			}
		})
	}
}

// TestKindFromExt pins the extension-to-kind dispatch.
func TestKindFromExt(t *testing.T) {
	cases := map[string]string{
		"products/foo.toml":              "toml",
		"PRODUCTS/FOO.TOML":              "toml",
		"tables/foo.csv":                 "csv",
		"tables/x.CSV":                   "csv",
		"some/file.json":                 "other",
		"valuation-methods/library.toml": "toml",
		"":                               "other",
	}
	for in, want := range cases {
		if got := kindFromExt(in); got != want {
			t.Errorf("kindFromExt(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestSplitAuditPolicyIDs(t *testing.T) {
	cases := []struct {
		name string
		in   string
		want []string
	}{
		{"empty", "", nil},
		{"whitespace only", "   \n  ", nil},
		{"comma separated", "136, 137 , 138", []string{"136", "137", "138"}},
		{"newline separated", "136\n137\n\n138", []string{"136", "137", "138"}},
		{"mixed", "136, 137\n138,139", []string{"136", "137", "138", "139"}},
		{"deduped, order preserved", "137, 136, 137, 138", []string{"137", "136", "138"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := splitAuditIDs(tc.in)
			if !reflect.DeepEqual(got, tc.want) {
				t.Errorf("splitAuditIDs(%q) = %v, want %v", tc.in, got, tc.want)
			}
		})
	}
}

func TestBuildAuditConfig(t *testing.T) {
	t.Run("empty form returns nil", func(t *testing.T) {
		req := httptest.NewRequest("POST", "/api/jobs", strings.NewReader(""))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()
		if got := buildAuditConfig(req); got != nil {
			t.Errorf("expected nil, got %#v", got)
		}
	})

	t.Run("explicit ids only", func(t *testing.T) {
		form := url.Values{"audit_policy_ids": {"136, 137"}}
		req := httptest.NewRequest("POST", "/api/jobs", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()
		got := buildAuditConfig(req)
		if got == nil {
			t.Fatal("expected non-nil")
		}
		if !reflect.DeepEqual(got.PolicyIDs, []string{"136", "137"}) {
			t.Errorf("PolicyIDs = %v", got.PolicyIDs)
		}
		if got.SampleRate != 0 || got.SampleSeed != 0 || got.CaptureCalculationTrace {
			t.Errorf("unexpected non-default fields: %#v", got)
		}
	})

	t.Run("sample with seed and capture", func(t *testing.T) {
		form := url.Values{
			"audit_sample_rate":   {"0.005"},
			"audit_sample_seed":   {"42"},
			"audit_capture_trace": {"true"},
		}
		req := httptest.NewRequest("POST", "/api/jobs", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()
		got := buildAuditConfig(req)
		if got == nil {
			t.Fatal("expected non-nil")
		}
		if got.SampleRate != 0.005 || got.SampleSeed != 42 || !got.CaptureCalculationTrace {
			t.Errorf("got %#v", got)
		}
	})

	t.Run("sample rate clamped above 1", func(t *testing.T) {
		form := url.Values{"audit_sample_rate": {"5"}}
		req := httptest.NewRequest("POST", "/api/jobs", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()
		got := buildAuditConfig(req)
		if got == nil || got.SampleRate != 1.0 {
			t.Errorf("expected SampleRate clamped to 1.0, got %#v", got)
		}
	})

	t.Run("capture trace alone is enough", func(t *testing.T) {
		form := url.Values{"audit_capture_trace": {"true"}}
		req := httptest.NewRequest("POST", "/api/jobs", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()
		got := buildAuditConfig(req)
		if got == nil || !got.CaptureCalculationTrace {
			t.Errorf("expected CaptureCalculationTrace=true, got %#v", got)
		}
	})

	t.Run("holding ids alone populate config", func(t *testing.T) {
		form := url.Values{"audit_holding_ids": {"CUSIP1\nCUSIP2, CUSIP3"}}
		req := httptest.NewRequest("POST", "/api/jobs", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()
		got := buildAuditConfig(req)
		if got == nil {
			t.Fatal("expected non-nil")
		}
		if !reflect.DeepEqual(got.HoldingIDs, []string{"CUSIP1", "CUSIP2", "CUSIP3"}) {
			t.Errorf("HoldingIDs = %v", got.HoldingIDs)
		}
		if len(got.PolicyIDs) != 0 {
			t.Errorf("expected no policy ids, got %v", got.PolicyIDs)
		}
	})

	t.Run("policy + holding ids together", func(t *testing.T) {
		form := url.Values{
			"audit_policy_ids":    {"101"},
			"audit_holding_ids":   {"BOND_A"},
			"audit_capture_trace": {"true"},
		}
		req := httptest.NewRequest("POST", "/api/jobs", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		_ = req.ParseForm()
		got := buildAuditConfig(req)
		if got == nil {
			t.Fatal("expected non-nil")
		}
		if len(got.PolicyIDs) != 1 || got.PolicyIDs[0] != "101" {
			t.Errorf("PolicyIDs = %v", got.PolicyIDs)
		}
		if len(got.HoldingIDs) != 1 || got.HoldingIDs[0] != "BOND_A" {
			t.Errorf("HoldingIDs = %v", got.HoldingIDs)
		}
		if !got.CaptureCalculationTrace {
			t.Errorf("expected CaptureCalculationTrace=true")
		}
	})
}

// TestTemplatesExecuteWithPopulatedData renders the templates that read
// per-product fields against NON-empty data.
//
// This exists because the empty-data pattern above cannot catch the class of
// bug it was written for. `TestDashboardExecutes` says "the empty-data case is
// enough: template.Execute errors at the first undefined reference, and every
// range/if guard handles the empty case" — but an undefined reference *inside*
// a `{{range}}` body or behind a `{{if}}` is never evaluated when the range is
// empty or the guard is false, so Execute returns nil and the test passes.
//
// That is exactly how `{{.ValuationGroup}}` survived in catalog.html,
// product_detail.html and blocks.html after Step 6 removed the field from
// catalog.Product: `go build`, `go vet` and TestTemplatesParse all pass,
// because Go resolves template field access at execute time, and the existing
// execute tests never entered the loop bodies. Three audit-portal pages were
// broken in production (spec/assumption-bundles T-060, FINDING-1).
//
// Populate every slice these templates range over. One element is enough; the
// point is to enter the body.
func TestTemplatesExecuteWithPopulatedData(t *testing.T) {
	product := catalog.Product{
		ID:       "UL_2025_Standard",
		FileName: "ul_standard.toml",
		FileHash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
	}
	assumption := catalog.AssumptionGroup{
		Group:      product.ID,
		FileName:   "ul_standard_statutory_2025Q1.toml",
		BasisCount: 1,
		Bases:      []catalog.Basis{{Name: "statutory", DiscountRate: 0.04}},
	}
	lineage := catalog.Lineage{Group: product.ID, Basis: "statutory"}

	cat := &catalog.InspectCatalog{
		Products:    []catalog.Product{product},
		Assumptions: []catalog.AssumptionGroup{assumption},
		Lineages:    []catalog.Lineage{lineage},
		FileHashes:  map[string]string{"products/ul_standard.toml": product.FileHash},
	}

	cases := []struct {
		name string
		tmpl *template.Template
		data interface{}
	}{
		{"catalog", catalogTmpl, catalogData{Catalog: cat}},
		{"productDetail", productDetailTmpl, productDetailData{
			Product:  &product,
			Lineages: []catalog.Lineage{lineage},
		}},
		{"blocks", blocksTmpl, blocksData{
			Selected:         product.ID,
			DetailProduct:    &product,
			DetailAssumption: &assumption,
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.tmpl == nil {
				t.Fatalf("%s template is nil", tc.name)
			}
			if err := tc.tmpl.ExecuteTemplate(io.Discard, "layout", tc.data); err != nil {
				t.Fatalf("%s template execute with populated data: %v", tc.name, err)
			}
		})
	}
}
