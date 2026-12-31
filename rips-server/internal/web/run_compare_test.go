package web

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

func TestRunCompareHandler_RendersManifestDiffAndComparisonSummary(t *testing.T) {
	baseID := "11111111-1111-4111-8111-111111111111"
	candID := "22222222-2222-4222-8222-222222222222"
	cmpID := "33333333-3333-4333-8333-333333333333"

	outDir := t.TempDir()
	runsDir := filepath.Join(outDir, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}
	monthlyPayload, _ := json.Marshal(map[string]any{
		"UL_MAIN": []map[string]any{{
			"month":               0,
			"credited_rate":       0.04,
			"earned_rate":         0.05,
			"total_account_value": 100000.0,
			"policy_count":        1,
			"cash_flows":          map[string]any{"net_cash_flow": 500.0},
		}},
	})
	for _, id := range []string{baseID, candID} {
		if err := os.WriteFile(filepath.Join(runsDir, id+"_monthly.json"), monthlyPayload, 0o600); err != nil {
			t.Fatalf("write monthly %s: %v", id, err)
		}
	}

	cat := &catalog.InspectCatalog{
		Runs: []catalog.Run{
			{
				RunID:           baseID,
				RunName:         "base-run",
				RateTableHashes: map[string]string{"mort.csv": "sha_base"},
			},
			{
				RunID:           candID,
				RunName:         "cand-run",
				RateTableHashes: map[string]string{"mort.csv": "sha_cand"},
			},
			{
				RunID: cmpID,
				RunComparison: &catalog.RunComparisonSummary{
					FormatVersion:       "v1",
					CompareID:           cmpID,
					BaselineRunID:       baseID,
					CandidateRunID:      candID,
					Classification:      "single_factor_isolated",
					Cmp01Passed:         true,
					Cmp02Passed:         true,
					Cmp03Passed:         true,
					Detail:              "isolated rate table change",
					NumericalPolicyHash: "hash1",
				},
			},
		},
	}

	h := &pageHandlers{outputDir: outDir}
	h.catalog.Store(cat)
	req := httptest.NewRequest(http.MethodGet, "/runs/compare?ids="+baseID+","+candID, nil)
	rec := httptest.NewRecorder()
	h.runCompare(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200; body=%s", rec.Code, rec.Body.String())
	}
	body := rec.Body.String()
	for _, want := range []string{
		"Manifest Diff",
		"rate_table_hashes",
		"single_factor_isolated",
		"CMP-01=true",
		cmpID,
	} {
		if !strings.Contains(body, want) {
			t.Errorf("response missing %q", want)
		}
	}
}

func TestRunCompareHandler_RendersReserveMovementBridgeSummary(t *testing.T) {
	openID := "11111111-1111-4111-8111-111111111111"
	closeID := "22222222-2222-4222-8222-222222222222"
	bridgeID := "44444444-4444-4444-8444-444444444444"

	outDir := t.TempDir()
	runsDir := filepath.Join(outDir, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}
	monthlyPayload, _ := json.Marshal(map[string]any{
		"UL_MAIN": []map[string]any{{
			"month":               0,
			"credited_rate":       0.04,
			"earned_rate":         0.05,
			"total_account_value": 100000.0,
			"policy_count":        1,
			"cash_flows":          map[string]any{"net_cash_flow": 500.0},
		}},
	})
	for _, id := range []string{openID, closeID} {
		if err := os.WriteFile(filepath.Join(runsDir, id+"_monthly.json"), monthlyPayload, 0o600); err != nil {
			t.Fatalf("write monthly %s: %v", id, err)
		}
	}

	cat := &catalog.InspectCatalog{
		Runs: []catalog.Run{
			{RunID: openID, RunName: "open-run"},
			{RunID: closeID, RunName: "close-run"},
			{
				RunID: bridgeID,
				ReserveMovementBridge: &catalog.ReserveMovementBridgeSummary{
					FormatVersion:               "v1",
					BridgeID:                    bridgeID,
					OpeningRunID:                openID,
					ClosingRunID:                closeID,
					AllocationMethod:            "controlled_reruns",
					InteractionConvention:       "sequential_stepwise",
					ComparisonPopulation:        "full_portfolio",
					NetUnexplainedResidual:      0.0,
					GrossAbsUnexplainedResidual: 10.0,
					BreachingScopeCount:         2,
					NumericalPolicyHash:         "hash1",
					ResidualMetricID:            "statutory_reserve",
					Mov01Passed:                 true,
					Mov02Passed:                 true,
					Mov03Passed:                 false,
					Detail:                      "opposite block residuals exceed tolerance",
				},
			},
		},
	}

	h := &pageHandlers{outputDir: outDir}
	h.catalog.Store(cat)

	for _, urlPath := range []string{
		"/runs/compare?ids=" + openID + "," + closeID,
		"/runs/compare?ids=" + openID + "," + closeID + "&bridge_id=" + bridgeID,
	} {
		req := httptest.NewRequest(http.MethodGet, urlPath, nil)
		rec := httptest.NewRecorder()
		h.runCompare(rec, req)
		if rec.Code != http.StatusOK {
			t.Fatalf("%s status = %d, want 200; body=%s", urlPath, rec.Code, rec.Body.String())
		}
		body := rec.Body.String()
		for _, want := range []string{
			"Reserve Movement Bridge",
			bridgeID,
			"controlled_reruns",
			"Gross Abs Residual",
			"Breaching Scopes",
			"MOV-01=true",
			"MOV-02=true",
			"MOV-03=false",
			"opposite block residuals exceed tolerance",
		} {
			if !strings.Contains(body, want) {
				t.Errorf("%s missing %q", urlPath, want)
			}
		}
	}
}
