package web

import (
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/go-chi/chi/v5"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

type assuranceFilterQuery struct {
	Severity string
	Control  string
	Basis    string
	Block    string
	Scenario string
	Contract string
	Period   string
}

type runAssuranceData struct {
	RunID              string
	Summary            *catalog.AssuranceEvidenceSummary
	Filter             assuranceFilterQuery
	FilteredExceptions []catalog.AssuranceExceptionRecord
	LoadWarning        string
}

func (p *pageHandlers) loadAssuranceForRun(runID string) (*catalog.AssuranceEvidenceSummary, []byte, string) {
	runsDir := filepath.Join(p.outputDir, "runs")
	var summary *catalog.AssuranceEvidenceSummary
	var rawDisk []byte

	if p.outputDir != "" {
		direct := filepath.Join(runsDir, runID+"_assurance.json")
		if b, err := os.ReadFile(direct); err == nil {
			var parsed catalog.AssuranceEvidenceSummary
			if json.Unmarshal(b, &parsed) == nil {
				summary = &parsed
				rawDisk = b
			}
		} else if matches, _ := filepath.Glob(filepath.Join(runsDir, "*_assurance.json")); len(matches) > 0 {
			for _, m := range matches {
				b, err := os.ReadFile(m)
				if err != nil {
					continue
				}
				var parsed catalog.AssuranceEvidenceSummary
				if json.Unmarshal(b, &parsed) == nil && (parsed.RunID == runID || parsed.AssuranceID == runID) {
					summary = &parsed
					rawDisk = b
					break
				}
			}
		}
	}

	if summary == nil {
		if cat := p.currentCatalog(); cat != nil {
			for i := range cat.Runs {
				as := cat.Runs[i].AssuranceSummary
				if as != nil && (as.RunID == runID || as.AssuranceID == runID || cat.Runs[i].RunID == runID) {
					copyVal := *as
					summary = &copyVal
					break
				}
			}
		}
	}

	var loadWarning string
	if summary == nil {
		loadWarning = fmt.Sprintf("assurance evidence store unavailable for run %s", runID)
		summary = &catalog.AssuranceEvidenceSummary{
			FormatVersion:               "v1",
			AssuranceID:                 runID,
			RunID:                       runID,
			JobStatus:                   "unknown",
			ResultQuality:               "failed",
			PublicationStatus:           "blocked",
			HasUnavailableRequiredStore: true,
			EvidenceStores: []catalog.AssuranceStoreStatus{{
				Store:     "manifest_store",
				StoreName: "assurance_store",
				Required:  true,
				Status:    "unavailable",
				Detail:    loadWarning,
			}},
			Detail: loadWarning,
		}
	}

	if p.outputDir != "" {
		linksPath := filepath.Join(runsDir, runID+"_assurance_links.json")
		if lb, err := os.ReadFile(linksPath); err == nil {
			var links []catalog.CorrectiveRerunLink
			if json.Unmarshal(lb, &links) == nil {
				for _, l := range links {
					found := false
					for _, ex := range summary.CorrectiveLinks {
						if ex.OriginalRunID == l.OriginalRunID && ex.CorrectiveRunID == l.CorrectiveRunID {
							found = true
							break
						}
					}
					if !found {
						summary.CorrectiveLinks = append(summary.CorrectiveLinks, l)
						rawDisk = nil
					}
				}
			}
		}
	}

	if summary.HasUnavailableRequiredStore {
		summary.PublicationStatus = "blocked"
		summary.Aud03Passed = false
	}

	return summary, rawDisk, loadWarning
}

func filterAssuranceExceptionsWeb(in []catalog.AssuranceExceptionRecord, f assuranceFilterQuery) []catalog.AssuranceExceptionRecord {
	var out []catalog.AssuranceExceptionRecord
	for _, r := range in {
		if f.Severity != "" && !strings.EqualFold(r.Severity, f.Severity) {
			continue
		}
		if f.Control != "" && !strings.EqualFold(r.ControlID, f.Control) {
			continue
		}
		if f.Basis != "" && r.Basis != f.Basis {
			continue
		}
		if f.Block != "" && r.BlockID != f.Block {
			continue
		}
		if f.Scenario != "" {
			wantScen, err := strconv.ParseUint(f.Scenario, 10, 32)
			if err != nil || r.ScenarioIndex == nil || *r.ScenarioIndex != uint32(wantScen) {
				continue
			}
		}
		if f.Contract != "" && r.PolicyID != f.Contract {
			continue
		}
		if f.Period != "" {
			wantPer, err := strconv.ParseUint(f.Period, 10, 32)
			if err != nil || r.PeriodMonth == nil || *r.PeriodMonth != uint32(wantPer) {
				continue
			}
		}
		out = append(out, r)
	}
	return out
}

func (p *pageHandlers) runAssurance(w http.ResponseWriter, r *http.Request) {
	_, id, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	summary, _, warn := p.loadAssuranceForRun(id)
	q := r.URL.Query()
	filter := assuranceFilterQuery{
		Severity: strings.TrimSpace(q.Get("severity")),
		Control:  strings.TrimSpace(q.Get("control")),
		Basis:    strings.TrimSpace(q.Get("basis")),
		Block:    strings.TrimSpace(q.Get("block")),
		Scenario: strings.TrimSpace(q.Get("scenario")),
		Contract: strings.TrimSpace(q.Get("contract")),
		Period:   strings.TrimSpace(q.Get("period")),
	}
	data := runAssuranceData{
		RunID:              id,
		Summary:            summary,
		Filter:             filter,
		FilteredExceptions: filterAssuranceExceptionsWeb(summary.Exceptions, filter),
		LoadWarning:        warn,
	}
	renderTemplate(w, p.errWriter, r, runAssuranceTmpl, "layout", "run_assurance.html", data)
}

func (p *pageHandlers) runAssuranceJSON(w http.ResponseWriter, r *http.Request) {
	_, id, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	summary, rawDisk, _ := p.loadAssuranceForRun(id)
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Content-Disposition", fmt.Sprintf("attachment; filename=%q", id+"_assurance.json"))
	if len(rawDisk) > 0 {
		_, _ = w.Write(rawDisk)
		return
	}
	_ = json.NewEncoder(w).Encode(summary)
}
