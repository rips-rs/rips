package web

import (
	"math"
	"sort"
	"strings"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// runAggregates is a cross-scenario mean of the key projection outputs we
// display on the tornado chart. Computed by averaging the per-scenario
// summaries in a `{run_id}_scenarios.json` file for multi-scenario runs.
//
// For the first tornado iteration we show three metrics: final account
// value, final policy count, and total net cash flow. These are all
// already present in the scenario summary output with no engine changes
// required. A PV-of-liability-cash-flows-at-4.5% metric is planned as a
// follow-up that will require adding a discounted sum to the engine's
// scenario runner.
type runAggregates struct {
	AvgFinalAV          float64
	AvgFinalPolicyCount float64
	AvgTotalNetCashFlow float64
	ScenarioCount       int
}

// loadRunAggregates reads the scenario summary file for a run and
// computes the cross-scenario mean for each display metric. Returns nil
// when the file is missing or empty (e.g., for a run that hasn't finished
// writing its manifest yet, or a projection-type run that doesn't produce
// a scenario summary at all).
func loadRunAggregates(outputDir, runID string) *runAggregates {
	if runID == "" {
		return nil
	}
	results, err := catalog.LoadScenarioResults(outputDir, runID)
	if err != nil || results == nil || len(results.Scenarios) == 0 {
		return nil
	}

	var avSum, pcSum, cfSum float64
	for _, s := range results.Scenarios {
		avSum += s.FinalTotalAccountValue
		pcSum += float64(s.FinalPolicyCount)
		cfSum += s.TotalNetCashFlow
	}
	n := float64(len(results.Scenarios))
	return &runAggregates{
		AvgFinalAV:          avSum / n,
		AvgFinalPolicyCount: pcSum / n,
		AvgTotalNetCashFlow: cfSum / n,
		ScenarioCount:       len(results.Scenarios),
	}
}

// tornadoBar is one row in the tornado chart: a single child run's delta
// from the parent baseline for one metric. The Label is the shock name
// extracted from the child's run name (the segment after the " · "
// separator), falling back to the full run name if there's no separator.
type tornadoBar struct {
	Label      string  `json:"label"`
	DeltaAV    float64 `json:"delta_av"`
	DeltaPC    float64 `json:"delta_pc"`
	DeltaCF    float64 `json:"delta_cf"`
	ChildID    string  `json:"child_id"`
	ChildValAV float64 `json:"child_val_av"`
	ChildValPC float64 `json:"child_val_pc"`
	ChildValCF float64 `json:"child_val_cf"`
}

// tornadoData is the full tornado payload passed to the job detail
// template. It contains the baseline values and one tornadoBar per
// completed child, sorted by absolute magnitude of the dominant metric
// (final AV) so the biggest movers appear at the top of the chart.
type tornadoData struct {
	// BaselineAV/PC/CF are the parent run's cross-scenario mean values.
	// Rendered as tick labels or hover detail so the user can see the
	// absolute reference point the deltas are measured from.
	BaselineAV float64 `json:"baseline_av"`
	BaselinePC float64 `json:"baseline_pc"`
	BaselineCF float64 `json:"baseline_cf"`
	// Bars are the sensitivity rows, pre-sorted for the chart.
	Bars []tornadoBar `json:"bars"`
	// Height in pixels for the chart wrapper, scaled from the number
	// of bars. Matches the pattern used on the performance page.
	Height int `json:"height"`
}

// buildTornado computes a tornadoData payload from a parent job's
// aggregates and a slice of completed child jobs. Children that don't
// have parseable aggregates (still running, file missing, empty
// scenario list) are skipped silently. Returns nil if there's nothing
// to display, so the template can hide the section entirely.
func buildTornado(outputDir string, parent *jobs.Job, children []jobs.Job) *tornadoData {
	if parent == nil || parent.RunID == nil {
		return nil
	}
	parentAgg := loadRunAggregates(outputDir, parent.RunID.String())
	if parentAgg == nil {
		return nil
	}

	var bars []tornadoBar
	for _, c := range children {
		if c.Status != jobs.StatusCompleted || c.RunID == nil {
			continue
		}
		childAgg := loadRunAggregates(outputDir, c.RunID.String())
		if childAgg == nil {
			continue
		}
		bars = append(bars, tornadoBar{
			Label:      shockLabelFromRunName(c.RunName),
			DeltaAV:    childAgg.AvgFinalAV - parentAgg.AvgFinalAV,
			DeltaPC:    childAgg.AvgFinalPolicyCount - parentAgg.AvgFinalPolicyCount,
			DeltaCF:    childAgg.AvgTotalNetCashFlow - parentAgg.AvgTotalNetCashFlow,
			ChildID:    c.ID.String(),
			ChildValAV: childAgg.AvgFinalAV,
			ChildValPC: childAgg.AvgFinalPolicyCount,
			ChildValCF: childAgg.AvgTotalNetCashFlow,
		})
	}
	if len(bars) == 0 {
		return nil
	}

	// Sort by absolute delta of the dominant metric (final AV) with
	// the largest mover at the top, which is the classic tornado
	// convention. All three charts use the same row order so the
	// reader can visually scan across metrics for a given sensitivity.
	sort.SliceStable(bars, func(i, j int) bool {
		return math.Abs(bars[i].DeltaAV) > math.Abs(bars[j].DeltaAV)
	})

	// Size the chart wrapper to give each bar ~34 px of vertical
	// space, with 96 px of chrome for the title and axes. Clamped so
	// a 12-row tornado doesn't dominate the page.
	height := 96 + len(bars)*34
	if height < 220 {
		height = 220
	}
	if height > 520 {
		height = 520
	}

	return &tornadoData{
		BaselineAV: parentAgg.AvgFinalAV,
		BaselinePC: parentAgg.AvgFinalPolicyCount,
		BaselineCF: parentAgg.AvgTotalNetCashFlow,
		Bars:       bars,
		Height:     height,
	}
}

// shockLabelFromRunName pulls the shock label out of a child run name
// formatted as "{parent name} · {shock label}". Falls back to the whole
// run name if the separator is missing.
func shockLabelFromRunName(name *string) string {
	if name == nil {
		return "(unnamed)"
	}
	if i := strings.Index(*name, " · "); i >= 0 {
		return (*name)[i+len(" · "):]
	}
	return *name
}
