package web

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

func boolPtr(b bool) *bool { return &b }

func TestJobsListAndDetailPages_RenderOrthogonalQualityAndPublicationBadges_REQ504(t *testing.T) {
	incID, warnID, resID := uuid.New(), uuid.New(), uuid.New()
	now := time.Date(2026, 12, 13, 14, 0, 0, 0, time.UTC)
	cfg := json.RawMessage(`{"projection_date":"2026-01-01","contract_file":"contracts/ul_simple.csv"}`)

	incJob := jobs.Job{
		ID: incID, Status: jobs.StatusCompleted, RunName: strPtr("q4-ul-two-reserve-errors"),
		Owner: "actuary@example.com", ProjectionDate: "2026-01-01", RunConfig: cfg,
		CreatedAt: now, CompletedAt: &now, PoliciesTotal: intPtr(2), PoliciesCompleted: 2,
		SuccessfulPolicies: intPtr(1), FailedPolicies: intPtr(1), ControlCatalogVersion: strPtr("2026.12.1"),
		ResultQuality: strPtr(engine.ResultQualityIncomplete), PublicationStatus: strPtr(engine.PublicationBlocked),
		AggregationStatus: strPtr(jobs.AggregationBlockedIncomplete), HasControlReport: boolPtr(true),
	}
	warnJob := jobs.Job{
		ID: warnID, Status: jobs.StatusCompleted, RunName: strPtr("q4-ul-warning-only"),
		Owner: "actuary@example.com", ProjectionDate: "2026-01-01", RunConfig: cfg,
		CreatedAt: now, CompletedAt: &now, SuccessfulPolicies: intPtr(5), FailedPolicies: intPtr(0),
		ControlCatalogVersion: strPtr("2026.12.1"), ResultQuality: strPtr(engine.ResultQualityCompletedWithWarnings),
		PublicationStatus: strPtr(engine.PublicationEligibleWithDisclosures), HasControlReport: boolPtr(true),
	}
	resJob := jobs.Job{
		ID: resID, Status: jobs.StatusCompleted, RunName: strPtr("q4-stochastic-research-override"),
		Owner: "research@example.com", ProjectionDate: "2026-01-01", RunConfig: cfg,
		CreatedAt: now, CompletedAt: &now, SuccessfulPolicies: intPtr(5), FailedPolicies: intPtr(1),
		ControlCatalogVersion: strPtr("2026.12.1"), ResultQuality: strPtr(engine.ResultQualityIncomplete),
		PublicationStatus: strPtr(engine.PublicationResearchOnly), AggregationStatus: strPtr(jobs.AggregationBlockedResearch),
		HasControlReport: boolPtr(true),
	}

	attemptV1Report := json.RawMessage(`{"catalog_version":"2026.12.1","catalog_hash":"hash-v1","evaluations":[{"control_id":"QLT-02","owner_role":"valuation_actuary","severity":"required","scope":"run","frequency":"end_of_run","outcome":{"state":"failed","reason":"recorded 2 error(s) across 1 policy-scenario pair(s)"}}],"summary":{"total_due":9,"passed_count":5,"failed_count":2,"not_applicable_count":2,"failed_required_count":2,"applicable_count":7,"executed_applicable_count":7,"passed_of_total_ratio":0.5555555556,"executed_of_applicable_ratio":1.0}}`)
	attemptRollup := json.RawMessage(`{"warning_count":0,"error_count":2,"critical_count":0,"categories":{"ReserveCalculationFailed":{"error_count":2,"affected_blocks":["BLK_UL"],"affected_policy_scenario_pairs":1,"first_example":"basis 'best_estimate' missing month-0 spot curve"}}}`)

	stub := &stubJobReadStore{
		jobs:     []jobs.Job{incJob, warnJob, resJob},
		jobsByID: map[uuid.UUID]*jobs.Job{incID: &incJob, warnID: &warnJob, resID: &resJob},
		controlAttempts: map[uuid.UUID][]jobs.JobControlAttempt{
			incID: {
				{AttemptID: 1, JobID: incID, ControlCatalogVersion: "2026.12.0", ResultQuality: engine.ResultQualityFailed, PublicationStatus: engine.PublicationBlocked, ControlReport: json.RawMessage(`{}`), DiagnosticRollup: json.RawMessage(`{}`), RecordedAt: now.Add(-5 * time.Minute)},
				{AttemptID: 2, JobID: incID, ControlCatalogVersion: "2026.12.1", ResultQuality: engine.ResultQualityIncomplete, PublicationStatus: engine.PublicationBlocked, ControlReport: attemptV1Report, DiagnosticRollup: attemptRollup, RecordedAt: now},
			},
		},
	}

	p := &pageHandlers{store: stub}
	r := chi.NewRouter()
	r.Get("/jobs", p.dashboard)
	r.Get("/jobs/{id}", p.jobDetail)

	listRec := httptest.NewRecorder()
	r.ServeHTTP(listRec, httptest.NewRequest(http.MethodGet, "/jobs", nil))
	if listRec.Code != http.StatusOK {
		t.Fatalf("GET /jobs status = %d", listRec.Code)
	}
	for _, want := range []string{"<th>Execution</th>", "<th>Quality</th>", "<th>Publication</th>", "incomplete", "blocked", "completed_with_warnings", "eligible_with_disclosures", "research_only"} {
		if !strings.Contains(listRec.Body.String(), want) {
			t.Errorf("GET /jobs HTML missing %q", want)
		}
	}

	detRec := httptest.NewRecorder()
	r.ServeHTTP(detRec, httptest.NewRequest(http.MethodGet, "/jobs/"+incID.String(), nil))
	if detRec.Code != http.StatusOK {
		t.Fatalf("GET /jobs/{id} status = %d", detRec.Code)
	}
	for _, want := range []string{`id="status-badge"`, `id="quality-badge"`, `id="publication-badge"`, "quality: incomplete", "pub: blocked", "blocked_incomplete", "2 err", "1 succeeded", "5/9 (55.6%)", "executed 7/7 applicable (100.0%)", "ReserveCalculationFailed", "QLT-02", "Immutable Attempt History (2 attempts)", "2026.12.0", "2026.12.1"} {
		if !strings.Contains(detRec.Body.String(), want) {
			t.Errorf("GET /jobs/{id} HTML missing %q", want)
		}
	}

	// Stored report survives manifest pruning (runsDir == "") without mutating status.
	apiJob := incJob
	apiJob.ControlAttempts = stub.controlAttempts[incID]
	apiJob.EnrichAssurance(context.Background(), "", "")
	rawJSON, _ := json.Marshal(&apiJob)
	var decoded map[string]any
	if err := json.Unmarshal(rawJSON, &decoded); err != nil {
		t.Fatalf("json.Unmarshal: %v", err)
	}
	if decoded["status"] != "completed" || decoded["result_quality"] != "incomplete" || decoded["publication_status"] != "blocked" ||
		decoded["failed_policies"] != float64(1) || decoded["diagnostic_rollup"].(map[string]any)["error_count"] != float64(2) ||
		len(decoded["control_attempts"].([]any)) != 2 || decoded["publication_evidence_unavailable"] == true {
		t.Fatalf("unexpected enriched API JSON: %v", decoded)
	}
}

func TestLegacyAndBlockedAssuranceLabels_DashboardDetailAndAPI(t *testing.T) {
	legacyID, blockedID := uuid.New(), uuid.New()
	now := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	cfg := json.RawMessage(`{"projection_date":"2026-01-01","contract_file":"contracts/ul_simple.csv"}`)

	// Historical completed job whose DB row says eligible, but has no usable control evidence.
	legacyJob := jobs.Job{
		ID: legacyID, Status: jobs.StatusCompleted, RunName: strPtr("old-run-no-evidence"),
		Owner: "legacy@example.com", ProjectionDate: "2026-01-01", RunConfig: cfg,
		CreatedAt: now, CompletedAt: &now,
		ResultQuality: strPtr(engine.ResultQualityCompleted), PublicationStatus: strPtr(engine.PublicationEligible),
		HasControlReport: boolPtr(false),
	}
	// Current controlled job blocked with persisted assurance_reason (manifest missing on disk).
	blockedReason := "unreadable or invalid manifest assurance: manifest file not found"
	blockedJob := jobs.Job{
		ID: blockedID, Status: jobs.StatusCompleted, RunName: strPtr("current-blocked-run"),
		Owner: "actuary@example.com", ProjectionDate: "2026-01-01", RunConfig: cfg,
		CreatedAt: now, CompletedAt: &now, ControlCatalogVersion: strPtr(engine.CurrentControlCatalogVersion),
		ResultQuality: strPtr(engine.ResultQualityIncomplete), PublicationStatus: strPtr(engine.PublicationBlocked),
		AssuranceReason: strPtr(blockedReason), HasControlReport: boolPtr(false),
	}

	stub := &stubJobReadStore{
		jobs:     []jobs.Job{legacyJob, blockedJob},
		jobsByID: map[uuid.UUID]*jobs.Job{legacyID: &legacyJob, blockedID: &blockedJob},
	}
	p := &pageHandlers{store: stub}
	r := chi.NewRouter()
	r.Get("/jobs", p.dashboard)
	r.Get("/jobs/{id}", p.jobDetail)

	// Dashboard must label legacy job unavailable and NOT show eligible badge.
	dashRec := httptest.NewRecorder()
	r.ServeHTTP(dashRec, httptest.NewRequest(http.MethodGet, "/jobs", nil))
	if dashRec.Code != http.StatusOK {
		t.Fatalf("GET /jobs status = %d", dashRec.Code)
	}
	dashHTML := dashRec.Body.String()
	if !strings.Contains(dashHTML, jobs.LegacyEvidenceUnavailableReason) {
		t.Errorf("dashboard missing %q", jobs.LegacyEvidenceUnavailableReason)
	}
	if strings.Contains(dashHTML, `title="Publication status">eligible</span>`) {
		t.Errorf("dashboard rendered legacy job as eligible")
	}

	// Legacy detail page keeps exec completed and displays unavailable label (never pub: eligible).
	legRec := httptest.NewRecorder()
	r.ServeHTTP(legRec, httptest.NewRequest(http.MethodGet, "/jobs/"+legacyID.String(), nil))
	if legRec.Code != http.StatusOK {
		t.Fatalf("GET /jobs/{legacy} status = %d", legRec.Code)
	}
	legHTML := legRec.Body.String()
	if !strings.Contains(legHTML, jobs.LegacyEvidenceUnavailableReason) || !strings.Contains(legHTML, "exec: completed") {
		t.Errorf("legacy detail missing unavailable label or exec: completed")
	}
	if strings.Contains(legHTML, "pub: eligible") {
		t.Errorf("legacy detail rendered pub: eligible")
	}

	// Blocked current job keeps exec: completed, pub: blocked, and persisted reason.
	blkRec := httptest.NewRecorder()
	r.ServeHTTP(blkRec, httptest.NewRequest(http.MethodGet, "/jobs/"+blockedID.String(), nil))
	if blkRec.Code != http.StatusOK {
		t.Fatalf("GET /jobs/{blocked} status = %d", blkRec.Code)
	}
	blkHTML := blkRec.Body.String()
	for _, want := range []string{"exec: completed", "pub: blocked", blockedReason} {
		if !strings.Contains(blkHTML, want) {
			t.Errorf("blocked detail missing %q", want)
		}
	}

	// API serialization exposes unavailable flag & reason without mutating DB rows.
	legAPI := legacyJob
	legAPI.ApplyLegacyAssuranceState()
	blkAPI := blockedJob
	blkAPI.ApplyLegacyAssuranceState()
	if !legAPI.PublicationEvidenceUnavailable || legAPI.AssuranceReason == nil || *legAPI.AssuranceReason != jobs.LegacyEvidenceUnavailableReason {
		t.Fatalf("unexpected legacy API state: %+v", legAPI)
	}
	if blkAPI.PublicationEvidenceUnavailable || blkAPI.AssuranceReason == nil || *blkAPI.AssuranceReason != blockedReason {
		t.Fatalf("unexpected blocked API state: %+v", blkAPI)
	}
	// Verify JSON payload includes publication_evidence_unavailable & assurance_reason.
	rawLeg, _ := json.Marshal(&legAPI)
	var legDecoded map[string]any
	if err := json.Unmarshal(rawLeg, &legDecoded); err != nil {
		t.Fatalf("decode legacy API JSON: %v", err)
	}
	if legDecoded["publication_evidence_unavailable"] != true || legDecoded["assurance_reason"] != jobs.LegacyEvidenceUnavailableReason {
		t.Fatalf("unexpected legacy API JSON: %v", legDecoded)
	}
}
