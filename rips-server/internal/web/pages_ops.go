package web

import (
	"html/template"
	"log/slog"
	"net/http"
	"reflect"
	"sort"
	"strings"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// ── Worker Cluster Page ─────────────────────────────────────────

type workersData struct {
	Workers       []jobs.Worker
	TotalCapacity int
	ActiveJobs    int
	IdleCapacity  int
}

func (p *pageHandlers) workersPage(w http.ResponseWriter, r *http.Request) {
	workers, err := p.store.ListWorkers(r.Context())
	if err != nil {
		slog.Error("failed to list workers", "error", err)
		http.Error(w, "Worker list unavailable", http.StatusInternalServerError)
		return
	}

	// Only show online workers — stale entries from previous restarts
	// stay in the DB (foreign key from jobs) but shouldn't clutter the UI.
	var online []jobs.Worker
	for _, wk := range workers {
		if wk.Status == jobs.WorkerOnline {
			online = append(online, wk)
		}
	}

	totalCap, active := 0, 0
	for _, wk := range online {
		totalCap += wk.Capacity
		active += wk.ActiveJobs
	}

	data := workersData{
		Workers:       online,
		TotalCapacity: totalCap,
		ActiveJobs:    active,
		IdleCapacity:  totalCap - active,
	}

	renderTemplate(w, p.errWriter, r, workersTmpl, "layout", "workers.html", data)
}

// ── Performance Page ────────────────────────────────────────────

type perfJobEntry struct {
	Job        jobs.Job
	Worker     *jobs.Worker
	Throughput float64 // policies per second
}

type performanceData struct {
	Jobs []perfJobEntry
}

// ── Attribution Page ─────────────────────────────────────────────

type runAttributionData struct {
	RunID       string
	Attribution *catalog.AttributionResult
	MortNpvs    []float64 // pre-computed for template marginal calc
	LapseNpvs   []float64
}

func (p *pageHandlers) runAttribution(w http.ResponseWriter, r *http.Request) {
	_, id, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	attrib, err := catalog.LoadAttributionResults(p.outputDir, id)
	if err != nil {
		slog.Debug("attribution not available", "run_id", id, "error", err)
	}

	var mortNpvs, lapseNpvs []float64
	if attrib != nil {
		for _, v := range attrib.MortalityWaterfall {
			mortNpvs = append(mortNpvs, v.CashFlows.TotalNpv)
		}
		for _, v := range attrib.LapseWaterfall {
			lapseNpvs = append(lapseNpvs, v.CashFlows.TotalNpv)
		}
	}

	data := runAttributionData{
		RunID:       id,
		Attribution: attrib,
		MortNpvs:    mortNpvs,
		LapseNpvs:   lapseNpvs,
	}
	renderTemplate(w, p.errWriter, r, runAttributionTmpl, "layout", "run_attribution.html", data)
}

func (p *pageHandlers) performancePage(w http.ResponseWriter, r *http.Request) {
	jobList, err := p.store.ListJobs(r.Context(), string(jobs.StatusCompleted), "", 50)
	if err != nil {
		slog.Error("failed to list jobs for performance", "error", err)
		http.Error(w, "Performance history unavailable", http.StatusInternalServerError)
		return
	}

	// Load worker cache for optional host/arch enrichment.
	workers, wErr := p.store.ListWorkers(r.Context())
	if wErr != nil {
		slog.Warn("failed to list workers for performance enrichment", "error", wErr)
	}
	workerMap := make(map[uuid.UUID]*jobs.Worker, len(workers))
	for i := range workers {
		workerMap[workers[i].ID] = &workers[i]
	}

	var entries []perfJobEntry
	for _, j := range jobList {
		entry := perfJobEntry{Job: j}
		if j.WorkerID != nil {
			entry.Worker = workerMap[*j.WorkerID]
		}
		if j.ElapsedMs != nil && *j.ElapsedMs > 0 && j.SuccessfulPolicies != nil {
			entry.Throughput = float64(*j.SuccessfulPolicies) / (float64(*j.ElapsedMs) / 1000.0)
		}
		entries = append(entries, entry)
	}

	data := performanceData{Jobs: entries}
	renderTemplate(w, p.errWriter, r, performanceTmpl, "layout", "performance.html", data)
}

// ── Scenario Results Page ───────────────────────────────────────

type scenarioResultsData struct {
	RunID     string
	Results   *catalog.ScenarioResults
	ChartJSON template.JS
}

func (p *pageHandlers) scenarioResults(w http.ResponseWriter, r *http.Request) {
	_, id, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	results, err := catalog.LoadScenarioResults(p.outputDir, id)
	if err != nil {
		slog.Debug("scenario results not available", "run_id", id, "error", err)
	}

	data := scenarioResultsData{
		RunID:     id,
		Results:   results,
		ChartJSON: marshalChartJSON("scenario_results", results, "null"),
	}

	renderTemplate(w, p.errWriter, r, scenarioResultsTmpl, "layout", "scenario_results.html", data)
}

// ── Run Comparison Page ─────────────────────────────────────────

type runCompareEntry struct {
	ID       string
	Name     string
	Policies int
	Months   int
}

type runCompareData struct {
	Runs             []runCompareEntry
	ChartJSON        template.JS
	ManifestDiff     *runCompareManifestDiff
	ComparisonReport *catalog.RunComparisonSummary
	MovementBridge   *catalog.ReserveMovementBridgeSummary
}

type runCompareManifestDiff struct {
	BaselineID        string
	CandidateID       string
	ChangedCategories []string
	ChangedFields     []string
}

func buildRunCompareManifestDiff(base, cand *catalog.Run) *runCompareManifestDiff {
	if base == nil || cand == nil {
		return nil
	}
	var cats, fields []string
	add := func(cat, field string) {
		cats = append(cats, cat)
		fields = append(fields, field)
	}
	if !reflect.DeepEqual(base.ProductHashes, cand.ProductHashes) {
		add("product_or_pricing_definition", "product_hashes")
	}
	if !reflect.DeepEqual(base.AssumptionHashes, cand.AssumptionHashes) {
		add("other_config", "assumption_hashes")
	}
	if !reflect.DeepEqual(base.RateTableHashes, cand.RateTableHashes) {
		add("rate_table", "rate_table_hashes")
	}
	if !reflect.DeepEqual(base.ResolvedValuationRules, cand.ResolvedValuationRules) {
		add("valuation_rule_edition", "resolved_valuation_rules")
	}
	if (base.NumericalPolicy == nil) != (cand.NumericalPolicy == nil) ||
		(base.NumericalPolicy != nil && base.NumericalPolicy.PolicyHash != cand.NumericalPolicy.PolicyHash) {
		add("numerical_or_control_policy", "numerical_policy")
	}
	if (base.EngineBuild == nil) != (cand.EngineBuild == nil) ||
		(base.EngineBuild != nil && base.EngineBuild.GitSHA != cand.EngineBuild.GitSHA) {
		add("engine_build", "engine_build")
	}
	sort.Strings(cats)
	sort.Strings(fields)
	return &runCompareManifestDiff{
		BaselineID:        base.RunID,
		CandidateID:       cand.RunID,
		ChangedCategories: cats,
		ChangedFields:     fields,
	}
}

func findPersistedComparison(cat *catalog.InspectCatalog, compareID, baseID, candID string) *catalog.RunComparisonSummary {
	if cat == nil {
		return nil
	}
	for i := range cat.Runs {
		rc := cat.Runs[i].RunComparison
		if rc == nil {
			continue
		}
		if compareID != "" && rc.CompareID == compareID {
			return rc
		}
		if baseID != "" && candID != "" && rc.BaselineRunID == baseID && rc.CandidateRunID == candID {
			return rc
		}
	}
	return nil
}

func findPersistedMovementBridge(cat *catalog.InspectCatalog, bridgeID, openID, closeID string) *catalog.ReserveMovementBridgeSummary {
	if cat == nil {
		return nil
	}
	for i := range cat.Runs {
		mb := cat.Runs[i].ReserveMovementBridge
		if mb == nil {
			continue
		}
		if bridgeID != "" && mb.BridgeID == bridgeID {
			return mb
		}
		if openID != "" && closeID != "" && mb.OpeningRunID == openID && mb.ClosingRunID == closeID {
			return mb
		}
	}
	return nil
}

type runCompareChartRun struct {
	Name string           `json:"name"`
	Data []chartMonthData `json:"data"`
}

func (p *pageHandlers) runCompare(w http.ResponseWriter, r *http.Request) {
	idsParam := r.URL.Query().Get("ids")
	if idsParam == "" {
		data := runCompareData{}
		renderTemplate(w, p.errWriter, r, runCompareTmpl, "layout", "run_compare.html", data)
		return
	}

	ids := strings.Split(idsParam, ",")
	if len(ids) > 5 {
		ids = ids[:5]
	}

	var entries []runCompareEntry
	var chartRuns []runCompareChartRun
	var matchedRuns []*catalog.Run

	for _, rawID := range ids {
		trimmed := strings.TrimSpace(rawID)
		if trimmed == "" {
			continue
		}
		_, id, ok := parseRunID(trimmed)
		if !ok {
			http.Error(w, "Invalid run id", http.StatusBadRequest)
			return
		}
		run := p.findRunCtx(r.Context(), id)
		if run != nil {
			matchedRuns = append(matchedRuns, run)
		}
		blocks, err := catalog.LoadMonthlyResults(p.outputDir, id)
		if err != nil {
			continue
		}

		agg := aggregateChartData(blocks)

		name := id
		if len(name) > 8 {
			name = name[:8]
		}
		if run != nil && run.RunName != "" {
			name = run.RunName
		}

		totalPolicies := 0
		if len(agg) > 0 {
			totalPolicies = agg[0].PolicyCount
		}

		entries = append(entries, runCompareEntry{
			ID:       id,
			Name:     name,
			Policies: totalPolicies,
			Months:   len(agg),
		})
		chartRuns = append(chartRuns, runCompareChartRun{Name: name, Data: agg})
	}

	var manifestDiff *runCompareManifestDiff
	var compReport *catalog.RunComparisonSummary
	var movBridge *catalog.ReserveMovementBridgeSummary
	compareIDParam := strings.TrimSpace(r.URL.Query().Get("compare_id"))
	bridgeIDParam := strings.TrimSpace(r.URL.Query().Get("bridge_id"))
	curCat := p.currentCatalog()
	if len(matchedRuns) >= 2 {
		manifestDiff = buildRunCompareManifestDiff(matchedRuns[0], matchedRuns[1])
		compReport = findPersistedComparison(curCat, compareIDParam, matchedRuns[0].RunID, matchedRuns[1].RunID)
		movBridge = findPersistedMovementBridge(curCat, bridgeIDParam, matchedRuns[0].RunID, matchedRuns[1].RunID)
	} else {
		if compareIDParam != "" {
			compReport = findPersistedComparison(curCat, compareIDParam, "", "")
		}
		if bridgeIDParam != "" {
			movBridge = findPersistedMovementBridge(curCat, bridgeIDParam, "", "")
		} else if len(matchedRuns) == 1 {
			movBridge = findPersistedMovementBridge(curCat, "", matchedRuns[0].RunID, matchedRuns[0].RunID)
		}
	}

	data := runCompareData{
		Runs:             entries,
		ChartJSON:        marshalChartJSON("run_compare", chartRuns, "[]"),
		ManifestDiff:     manifestDiff,
		ComparisonReport: compReport,
		MovementBridge:   movBridge,
	}
	renderTemplate(w, p.errWriter, r, runCompareTmpl, "layout", "run_compare.html", data)
}
