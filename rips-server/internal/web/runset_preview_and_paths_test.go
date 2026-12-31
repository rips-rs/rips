package web

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

func TestPreviewRunSetForm_ProducesStrictAPIValidJSON(t *testing.T) {
	dataDir, paName := setupDataDir(t)
	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		DataDir:     dataDir,
		ErrorWriter: errWriter,
	})

	// Mirrors the exact form inputs posted by /jobs/new-set, including
	// form-only controls (write_audit_detail, direction_change) and stringified
	// integers that previously caused /api/jobs/run-set/preview to return 400.
	form := url.Values{
		"run_set_name":                 {"Mortality Stress"},
		"owner":                        {"alice"},
		"projection_date":              {"2026-01-01"},
		"contract_source":              {"csv"},
		"contract_file":                {"contracts/ul.csv"},
		"projection_months":            {"120"},
		"credit_spread_grading_months": {"60"},
		"write_audit_detail":           {"true"},
		"direction_change":             {"true"},
		"projection_assumptions":       {paName},
		"variant_name[]":               {"Base", "Mort +10%"},
		"variant_overrides[]":          {"{}", `{"mortality_multiplier": 1.1}`},
	}

	req := httptest.NewRequest(http.MethodPost, "/jobs/new-set/preview", strings.NewReader(form.Encode()))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	rec := httptest.NewRecorder()
	router.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("POST /jobs/new-set/preview status = %d, want 200; body=%s", rec.Code, rec.Body.String())
	}

	var previewResp struct {
		Request *jobs.CreateRunSetRequest `json:"request"`
		Error   string                    `json:"error"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &previewResp); err != nil {
		t.Fatalf("decode preview response: %v", err)
	}
	if previewResp.Request == nil {
		t.Fatalf("expected non-nil request in preview response")
	}
	if previewResp.Request.Base.ProjectionMonths == nil || *previewResp.Request.Base.ProjectionMonths != 120 {
		t.Errorf("ProjectionMonths = %v, want 120", previewResp.Request.Base.ProjectionMonths)
	}

	// The previewed JSON MUST round-trip through the strict JSON API endpoint
	// (DisallowUnknownFields) with HTTP 200.
	wireBytes, err := json.Marshal(previewResp.Request)
	if err != nil {
		t.Fatalf("marshal preview request: %v", err)
	}
	apiReq := httptest.NewRequest(http.MethodPost, "/api/jobs/run-set/preview", bytes.NewReader(wireBytes))
	apiReq.Header.Set("Content-Type", "application/json")
	apiRec := httptest.NewRecorder()
	router.ServeHTTP(apiRec, apiReq)
	if apiRec.Code != http.StatusOK {
		t.Fatalf("POST /api/jobs/run-set/preview rejected form preview JSON: status=%d body=%s", apiRec.Code, apiRec.Body.String())
	}

	// Unknown override key surfaces 422 on form preview too.
	form["variant_overrides[]"] = []string{"{}", `{"nonexistent_field": 123}`}
	reqBad := httptest.NewRequest(http.MethodPost, "/jobs/new-set/preview", strings.NewReader(form.Encode()))
	reqBad.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	recBad := httptest.NewRecorder()
	router.ServeHTTP(recBad, reqBad)
	if recBad.Code != http.StatusUnprocessableEntity {
		t.Fatalf("unknown override status = %d, want 422; body=%s", recBad.Code, recBad.Body.String())
	}

	// Unwired attribution: true and out-of-range audit.sample_rate (5.0 instead of 0.05)
	// also surface 422 on preview with actionable guidance (#630 CFG-02).
	for _, badOverride := range []struct {
		override string
		needle   string
	}{
		{`{"attribution": true}`, "attribution: true"},
		{`{"audit": {"sample_rate": 5.0}}`, "audit.sample_rate"},
	} {
		form["variant_overrides[]"] = []string{"{}", badOverride.override}
		reqInvalid := httptest.NewRequest(http.MethodPost, "/jobs/new-set/preview", strings.NewReader(form.Encode()))
		reqInvalid.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		recInvalid := httptest.NewRecorder()
		router.ServeHTTP(recInvalid, reqInvalid)
		if recInvalid.Code != http.StatusUnprocessableEntity || !strings.Contains(recInvalid.Body.String(), badOverride.needle) {
			t.Fatalf("override %s: status=%d (want 422), body=%s (want needle %q)",
				badOverride.override, recInvalid.Code, recInvalid.Body.String(), badOverride.needle)
		}
	}

	// Job submission form must not expose the unwired attribution checkbox.
	getFormReq := httptest.NewRequest(http.MethodGet, "/jobs/new", nil)
	getFormRec := httptest.NewRecorder()
	router.ServeHTTP(getFormRec, getFormReq)
	if getFormRec.Code != http.StatusOK {
		t.Fatalf("GET /jobs/new status = %d, want 200", getFormRec.Code)
	}
	if strings.Contains(getFormRec.Body.String(), `name="attribution"`) {
		t.Errorf("GET /jobs/new still renders dead attribution checkbox")
	}
}

func TestRunHandlers_RejectInvalidOrTraversalRunIDs(t *testing.T) {
	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		OutputDir:   t.TempDir(),
		ErrorWriter: errWriter,
	})

	badPaths := []string{
		"/runs/not-a-uuid/results",
		"/runs/not-a-uuid/results.csv",
		"/runs/evil%22%3Bfilename%3Dpwn.csv/results.csv",
		"/runs/not-a-uuid/attribution",
		"/runs/not-a-uuid/scenarios",
		"/runs/not-a-uuid/trace",
		"/runs/not-a-uuid/policy/P1/trace",
		"/runs/not-a-uuid/policy/P1/trace/1",
		"/runs/not-a-uuid/policy/P1/trace/1/field/coi_charge",
		"/runs/not-a-uuid/holding/H1/trace",
		"/runs/not-a-uuid/holding/H1/trace/1",
		"/runs/compare?ids=../secret",
		"/runs/compare?ids=not-a-uuid",
	}

	for _, path := range badPaths {
		t.Run(path, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodGet, path, nil)
			rec := httptest.NewRecorder()
			router.ServeHTTP(rec, req)
			if rec.Code != http.StatusBadRequest {
				t.Errorf("GET %s status = %d, want 400; body=%q", path, rec.Code, rec.Body.String())
			}
			if cd := rec.Header().Get("Content-Disposition"); cd != "" {
				t.Errorf("GET %s unexpectedly set Content-Disposition: %q", path, cd)
			}
		})
	}
}
