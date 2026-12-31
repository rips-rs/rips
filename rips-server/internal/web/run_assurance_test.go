package web

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/go-chi/chi/v5"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

func uint32Ptr(v uint32) *uint32    { return &v }
func float64Ptr(v float64) *float64 { return &v }

func TestRunAssuranceHandlers_FilterExportUnavailableStoreAndLinks(t *testing.T) {
	failID := "11111111-1111-4111-8111-111111111111"
	fixID := "22222222-2222-4222-8222-222222222222"
	unavailID := "33333333-3333-4333-8333-333333333333"

	outDir := t.TempDir()
	runsDir := filepath.Join(outDir, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}

	failSummary := catalog.AssuranceEvidenceSummary{
		FormatVersion:       "v1",
		AssuranceID:         failID,
		RunID:               failID,
		ManifestSha256:      "sha_fail",
		JobStatus:           "completed",
		ResultQuality:       "incomplete",
		PublicationStatus:   "blocked",
		CatalogVersion:      "2026.12.18",
		CatalogHash:         "cathash18",
		PortfolioTotals:     json.RawMessage(`{"total_due":58,"passed_count":57,"failed_count":1}`),
		ChecksCount:         58,
		ObservationsCount:   20,
		AffectedPolicyCount: 2,
		FamilySummaries: []catalog.AssuranceFamilySummary{{
			Family:                    "rsv",
			SamplingScope:             "contract_universe",
			ExpectedCount:             3,
			PassedCount:               2,
			FailedCount:               1,
			ApplicableCount:           3,
			ExecutedApplicableCount:   3,
			ChecksCount:               3,
			ObservationsCount:         20,
			AffectedPolicyCount:       2,
			PassedOfTotalRatio:        2.0 / 3.0,
			ExecutedOfApplicableRatio: 1.0,
		}},
		TotalExceptionCount: 2,
		Exceptions: []catalog.AssuranceExceptionRecord{
			{
				ExceptionID:      "rsv-0001",
				Family:           "rsv",
				ControlID:        "RSV-02",
				Severity:         "required_failure",
				ComparisonRule:   "reserve_coverage::MissingPolicyReserve",
				Message:          "missing P101 reserve",
				Basis:            "statutory",
				BlockID:          "UL_STD",
				ScenarioIndex:    uint32Ptr(0),
				PolicyID:         "P101",
				PeriodMonth:      uint32Ptr(4),
				Expected:         float64Ptr(12000),
				Actual:           float64Ptr(0),
				SignedDifference: float64Ptr(-12000),
				SourceEvidence:   "reserve_coverage_verification",
				ReplayReference:  failID + ":policy=P101",
			},
			{
				ExceptionID:      "rsv-0002",
				Family:           "rsv",
				ControlID:        "RSV-02",
				Severity:         "required_failure",
				ComparisonRule:   "reserve_coverage::MissingPolicyReserve",
				Message:          "missing P202 reserve",
				Basis:            "gaap",
				BlockID:          "TERM_A",
				ScenarioIndex:    uint32Ptr(1),
				PolicyID:         "P202",
				PeriodMonth:      uint32Ptr(9),
				Expected:         float64Ptr(8500),
				Actual:           float64Ptr(0),
				SignedDifference: float64Ptr(-8500),
				SourceEvidence:   "reserve_coverage_verification",
				ReplayReference:  failID + ":policy=P202",
			},
		},
		SummaryDigest: "digest-fail",
		Aud01Passed:   true,
		Aud02Passed:   true,
		Aud03Passed:   true,
		Detail:        "2 missing reserves",
	}
	rawFail, _ := json.Marshal(failSummary)
	if err := os.WriteFile(filepath.Join(runsDir, failID+"_assurance.json"), rawFail, 0o600); err != nil {
		t.Fatalf("write assurance json: %v", err)
	}
	rawLinks, _ := json.Marshal([]catalog.CorrectiveRerunLink{{
		OriginalRunID:    failID,
		CorrectiveRunID:  fixID,
		LinkedControlIDs: []string{"RSV-02"},
		Rationale:        "re-ran with fixed curve",
		LinkedAtUTC:      "2026-12-15T18:00:00Z",
	}})
	if err := os.WriteFile(filepath.Join(runsDir, failID+"_assurance_links.json"), rawLinks, 0o600); err != nil {
		t.Fatalf("write links json: %v", err)
	}

	p := &pageHandlers{outputDir: outDir}
	r := chi.NewRouter()
	r.Get("/runs/{id}/assurance", p.runAssurance)
	r.Get("/runs/{id}/assurance.json", p.runAssuranceJSON)

	// 1. Filter to P101 reveals only P101 with #314 Trace action and corrective link.
	rec := httptest.NewRecorder()
	r.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/runs/"+failID+"/assurance?control=RSV-02&contract=P101&basis=statutory&period=4", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, body=%s", rec.Code, rec.Body.String())
	}
	body := rec.Body.String()
	for _, want := range []string{"P101", "UL_STD", "statutory", "Trace P101", fixID, "re-ran with fixed curve", "2026.12.18"} {
		if !strings.Contains(body, want) {
			t.Errorf("filtered HTML missing %q", want)
		}
	}
	if strings.Contains(body, "P202") {
		t.Errorf("filtered HTML should exclude P202")
	}

	// 2. Downloadable JSON matches persisted summary.
	jsonRec := httptest.NewRecorder()
	r.ServeHTTP(jsonRec, httptest.NewRequest(http.MethodGet, "/runs/"+failID+"/assurance.json", nil))
	if jsonRec.Code != http.StatusOK || !strings.Contains(jsonRec.Body.String(), "digest-fail") {
		t.Fatalf("assurance.json failed: code=%d body=%s", jsonRec.Code, jsonRec.Body.String())
	}

	// 3. Unavailable store renders explicit blocked state, never a clean pass.
	unRec := httptest.NewRecorder()
	r.ServeHTTP(unRec, httptest.NewRequest(http.MethodGet, "/runs/"+unavailID+"/assurance", nil))
	if unRec.Code != http.StatusOK {
		t.Fatalf("unavailable HTML status = %d", unRec.Code)
	}
	if !strings.Contains(unRec.Body.String(), "Evidence Store Unavailable") || !strings.Contains(unRec.Body.String(), "blocked") {
		t.Errorf("expected unavailable-store blocked banner")
	}

	// 4. Invalid/traversal run ID refused.
	badRec := httptest.NewRecorder()
	r.ServeHTTP(badRec, httptest.NewRequest(http.MethodGet, "/runs/..evil/assurance", nil))
	if badRec.Code != http.StatusBadRequest {
		t.Errorf("expected 400 on invalid run id, got %d", badRec.Code)
	}
}
