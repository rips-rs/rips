package web

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

func TestParseListJobsLimit_ClampsToMax500(t *testing.T) {
	for pt, want := range map[string]string{
		"ISWL":     "Life",
		"PAR_WL":   "Life",
		"GUL":      "Life",
		"SUL":      "Life",
		"FA":       "Annuity",
		"MYGA":     "Annuity",
		"FIA":      "Annuity",
		"RILA":     "Annuity",
		"External": "External",
	} {
		if got := productFamilyFromType(pt); got != want {
			t.Errorf("productFamilyFromType(%q) = %q, want %q", pt, got, want)
		}
	}

	cases := []struct {
		raw  string
		want int
	}{
		{"", 50},
		{"0", 50},
		{"-10", 50},
		{"notanumber", 50},
		{"25", 25},
		{"500", 500},
		{"501", 500},
		{"999999", 500},
	}
	for _, tc := range cases {
		if got := parseListJobsLimit(tc.raw); got != tc.want {
			t.Errorf("parseListJobsLimit(%q) = %d, want %d", tc.raw, got, tc.want)
		}
	}
}

func TestRunAudit_PaginatesPolicyDetail(t *testing.T) {
	tmpOut := t.TempDir()
	runID := uuid.New().String()

	// Without ClickHouse configured, /runs/{id}/audit returns 503 (ClickHouse-only reader).
	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		OutputDir:   tmpOut,
		ErrorWriter: errWriter,
	})
	req := httptest.NewRequest(http.MethodGet, "/runs/"+runID+"/audit?page=2", nil)
	rec := httptest.NewRecorder()
	router.ServeHTTP(rec, req)
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("GET /runs/%s/audit?page=2 with nil chClient status = %d, want 503; body=%s", runID, rec.Code, rec.Body.String())
	}

	// Verify pagination parsing + template rendering on a 30-policy AuditOutput.
	opts := parseAuditPageOptions(req)
	if opts.Page != 2 || opts.PageSize != 25 {
		t.Fatalf("parseAuditPageOptions(page=2) = %+v, want page=2 pageSize=25", opts)
	}
	page2Policies := make([]catalog.AuditPolicyOutput, 0, 5)
	for i := 26; i <= 30; i++ {
		page2Policies = append(page2Policies, catalog.AuditPolicyOutput{
			PolicyID: fmt.Sprintf("P%03d", i),
			CurrentRollforward: []catalog.AuditMonthlyPeriod{
				{Month: 1, Premium: 100.0},
			},
		})
	}
	audit := &catalog.AuditOutput{
		RunID:      runID,
		AuditCount: 30,
		Page:       2,
		PageSize:   25,
		TotalPages: 2,
		Policies:   page2Policies,
	}
	pageRec := httptest.NewRecorder()
	if err := runAuditTmpl.ExecuteTemplate(pageRec, "layout", buildRunAuditData(runID, audit)); err != nil {
		t.Fatalf("render run_audit.html page 2: %v", err)
	}
	body := pageRec.Body.String()
	if !strings.Contains(body, "Policy: P026") || !strings.Contains(body, "Policy: P030") {
		t.Errorf("expected P026 and P030 on page 2")
	}
	if strings.Contains(body, "Policy: P001") {
		t.Errorf("did not expect P001 on page 2")
	}
	if !strings.Contains(body, "page 2 of 2") {
		t.Errorf("expected pagination banner 'page 2 of 2' in HTML")
	}

	// Single-policy filter ?policy=P007 parses cleanly and renders only P007.
	reqFilter := httptest.NewRequest(http.MethodGet, "/runs/"+runID+"/audit?policy=P007", nil)
	filterOpts := parseAuditPageOptions(reqFilter)
	if filterOpts.PolicyID != "P007" {
		t.Fatalf("parseAuditPageOptions(policy=P007) PolicyID = %q, want P007", filterOpts.PolicyID)
	}
	filterAudit := &catalog.AuditOutput{
		RunID:        runID,
		AuditCount:   30,
		Page:         1,
		PageSize:     25,
		TotalPages:   1,
		PolicyFilter: filterOpts.PolicyID,
		Policies: []catalog.AuditPolicyOutput{
			{
				PolicyID: "P007",
				CurrentRollforward: []catalog.AuditMonthlyPeriod{
					{Month: 1, Premium: 100.0},
				},
			},
		},
	}
	filterRec := httptest.NewRecorder()
	if err := runAuditTmpl.ExecuteTemplate(filterRec, "layout", buildRunAuditData(runID, filterAudit)); err != nil {
		t.Fatalf("render run_audit.html filter: %v", err)
	}
	filterBody := filterRec.Body.String()
	if !strings.Contains(filterBody, "Policy: P007") || strings.Contains(filterBody, "Policy: P008") {
		t.Errorf("expected only P007 under ?policy=P007")
	}
}

func TestRunTraceField_CHLowercaseInputsRenderLinkAndValue(t *testing.T) {
	runID := uuid.New().String()
	formula := "{nar} * {coi_rate} / {scale}"
	bundle := &catalog.TraceBundle{
		PolicyID: "P001",
		Records: []catalog.CalculationRecord{
			{
				PolicyID: "P001",
				Month:    3,
				Field:    "net_amount_at_risk",
				Value:    87500.25,
				Basis:    "Current",
				Phase:    "DeductCoi",
			},
			{
				PolicyID: "P001",
				Month:    3,
				Field:    "coi_charge",
				Value:    17.5,
				Basis:    "Current",
				Phase:    "DeductCoi",
				Formula:  &formula,
				Inputs: []catalog.InputRef{
					{
						Name:  "nar",
						Value: 87500.25,
						Source: catalog.InputSource{
							Kind:     "calc",
							PolicyID: "P001",
							Month:    3,
							Field:    "net_amount_at_risk",
						},
					},
					{
						Name:  "scale",
						Value: 1000.0,
						Source: catalog.InputSource{
							Kind: "literal",
						},
					},
				},
			},
		},
		ByKey: map[catalog.TraceKey]int{
			{Month: 3, Field: "net_amount_at_risk"}: 0,
			{Month: 3, Field: "coi_charge"}:         1,
		},
		ByBasisKey: map[catalog.BasisTraceKey]int{
			{Basis: "Current", Month: 3, Field: "net_amount_at_risk"}: 0,
			{Basis: "Current", Month: 3, Field: "coi_charge"}:         1,
		},
	}

	// Verify resolveTracePolicyWithLoader + ClickHouse-only 503 guard + template link rendering.
	gotBundle, err := resolveTracePolicyWithLoader(
		context.Background(),
		stubConn{},
		runID,
		"P001",
		"abc123",
		func(_ context.Context, _ driver.Conn, _ uuid.UUID, _, _ string) (*catalog.TraceBundle, error) {
			return bundle, nil
		},
	)
	if err != nil || gotBundle == nil {
		t.Fatalf("resolveTracePolicyWithLoader: bundle=%v err=%v", gotBundle, err)
	}

	// Without ClickHouse configured, runTraceField returns 503 (no JSONL fallback).
	errWriter, _ := newRecordedWriter()
	p := &pageHandlers{outputDir: t.TempDir(), errWriter: errWriter}
	r := chi.NewRouter()
	r.Get("/runs/{id}/policy/{pid}/trace/{month}/field/{field}", p.runTraceField)

	req := httptest.NewRequest(http.MethodGet, "/runs/"+runID+"/policy/P001/trace/3/field/coi_charge", nil)
	rec := httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("GET runTraceField with nil chClient status = %d; want 503; body=%s", rec.Code, rec.Body.String())
	}

	// Render the field view template directly with the resolved ClickHouse bundle
	// to verify the drill-down link and resolved calc input value formatting.
	record := gotBundle.Resolve(3, "coi_charge")
	if record == nil {
		t.Fatal("expected coi_charge record at month 3")
	}
	wantLink := fmt.Sprintf("/runs/%s/policy/P001/trace/3/field/net_amount_at_risk", runID)
	tmplRec := httptest.NewRecorder()
	renderTrace(tmplRec, errWriter, req, traceData{
		View:     "field",
		RunID:    runID,
		PolicyID: "P001",
		Month:    3,
		Field:    "coi_charge",
		Record:   record,
		InputRows: []traceInputRow{
			{
				Ref:           record.Inputs[0],
				SourceDisplay: "calc → policy P001 @ month 3",
				Link:          wantLink,
			},
		},
	})
	html := tmplRec.Body.String()
	if !strings.Contains(html, wantLink) {
		t.Errorf("expected drill-down link %q in HTML", wantLink)
	}
	if !strings.Contains(html, "87500.25") && !strings.Contains(html, "87,500.25") {
		t.Errorf("expected resolved calc input value 87500.25 in HTML")
	}
}
