package web

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// stubJobReadStore is an in-memory jobReadStore for Postgres-free web handler tests (#603).
type stubJobReadStore struct {
	jobs             []jobs.Job
	jobsByID         map[uuid.UUID]*jobs.Job
	jobsByRunID      map[uuid.UUID]*jobs.Job
	childJobs        map[uuid.UUID][]jobs.Job
	searchHits       []jobs.JobSearchHit
	snapshotJobs     map[string][]jobs.Job
	workers          []jobs.Worker
	workersByID      map[uuid.UUID]*jobs.Worker
	blocks           []jobs.BlockSummary
	blockLoads       map[string][]jobs.InforceLoadRef
	inforceLoads     []jobs.InforceLoad
	inforceLoadsByID map[int64]*jobs.InforceLoad
	controlAttempts  map[uuid.UUID][]jobs.JobControlAttempt

	listJobsErr    error
	getJobErr      error
	listWorkersErr error
	listBlocksErr  error
	listLoadsErr   error
}

var _ jobReadStore = (*stubJobReadStore)(nil)

func (s *stubJobReadStore) ListJobs(_ context.Context, status, _ string, limit int) ([]jobs.Job, error) {
	if s.listJobsErr != nil {
		return nil, s.listJobsErr
	}
	var out []jobs.Job
	for _, j := range s.jobs {
		if status != "" && string(j.Status) != status {
			continue
		}
		out = append(out, j)
		if limit > 0 && len(out) >= limit {
			break
		}
	}
	return out, nil
}

func (s *stubJobReadStore) GetJob(_ context.Context, id uuid.UUID) (*jobs.Job, error) {
	if s.getJobErr != nil {
		return nil, s.getJobErr
	}
	if j, ok := s.jobsByID[id]; ok {
		return j, nil
	}
	return nil, errors.New("job not found")
}

func (s *stubJobReadStore) GetJobByRunID(_ context.Context, runID uuid.UUID) (*jobs.Job, error) {
	if j, ok := s.jobsByRunID[runID]; ok {
		return j, nil
	}
	return nil, errors.New("job not found for run")
}

func (s *stubJobReadStore) ListChildJobs(_ context.Context, parentID uuid.UUID) ([]jobs.Job, error) {
	return s.childJobs[parentID], nil
}

func (s *stubJobReadStore) JobIDsByRunID(_ context.Context, runIDs []uuid.UUID) (map[uuid.UUID]uuid.UUID, error) {
	out := make(map[uuid.UUID]uuid.UUID, len(runIDs))
	for _, rid := range runIDs {
		if j, ok := s.jobsByRunID[rid]; ok {
			out[rid] = j.ID
		}
	}
	return out, nil
}

func (s *stubJobReadStore) SearchJobs(_ context.Context, _ string, limit int) ([]jobs.JobSearchHit, error) {
	if limit > 0 && len(s.searchHits) > limit {
		return s.searchHits[:limit], nil
	}
	return s.searchHits, nil
}

func (s *stubJobReadStore) ListJobsByContractSnapshot(_ context.Context, snapshotID string, _ int) ([]jobs.Job, error) {
	return s.snapshotJobs[snapshotID], nil
}

func (s *stubJobReadStore) ListWorkers(_ context.Context) ([]jobs.Worker, error) {
	if s.listWorkersErr != nil {
		return nil, s.listWorkersErr
	}
	return s.workers, nil
}

func (s *stubJobReadStore) GetWorker(_ context.Context, id uuid.UUID) (*jobs.Worker, error) {
	if w, ok := s.workersByID[id]; ok {
		return w, nil
	}
	return nil, errors.New("worker not found")
}

func (s *stubJobReadStore) ListBlocks(_ context.Context) ([]jobs.BlockSummary, error) {
	if s.listBlocksErr != nil {
		return nil, s.listBlocksErr
	}
	return s.blocks, nil
}

func (s *stubJobReadStore) GetBlockLoads(_ context.Context, productType string) ([]jobs.InforceLoadRef, error) {
	return s.blockLoads[productType], nil
}

func (s *stubJobReadStore) ListInforceLoads(_ context.Context) ([]jobs.InforceLoad, error) {
	if s.listLoadsErr != nil {
		return nil, s.listLoadsErr
	}
	return s.inforceLoads, nil
}

func (s *stubJobReadStore) ListControlAttempts(_ context.Context, jobID uuid.UUID) ([]jobs.JobControlAttempt, error) {
	if s.controlAttempts == nil {
		return nil, nil
	}
	return s.controlAttempts[jobID], nil
}

func (s *stubJobReadStore) GetInforceLoad(_ context.Context, loadID int64) (*jobs.InforceLoad, error) {
	if l, ok := s.inforceLoadsByID[loadID]; ok {
		return l, nil
	}
	return nil, errors.New("inforce load not found")
}

func withChiParam(r *http.Request, key, val string) *http.Request {
	rctx := chi.NewRouteContext()
	rctx.URLParams.Add(key, val)
	return r.WithContext(context.WithValue(r.Context(), chi.RouteCtxKey, rctx))
}

func TestDashboardHandlerWithStubStore(t *testing.T) {
	now := time.Now().UTC()
	wkID := uuid.New()
	jobID := uuid.New()
	completedAt := now.Add(-2 * time.Minute)
	startedAt := now.Add(-3 * time.Minute)

	store := &stubJobReadStore{
		jobs: []jobs.Job{
			{
				ID:          jobID,
				Owner:       "actuary-alice",
				Status:      jobs.StatusCompleted,
				WorkerID:    &wkID,
				CreatedAt:   now.Add(-4 * time.Minute),
				StartedAt:   &startedAt,
				CompletedAt: &completedAt,
			},
		},
		workers: []jobs.Worker{
			{
				ID:          wkID,
				Name:        "gpu-node-1",
				Status:      jobs.WorkerOnline,
				HeartbeatAt: now,
			},
		},
	}

	p := &pageHandlers{store: store}
	p.catalog.Store(&catalog.InspectCatalog{
		Products: []catalog.Product{{ID: "UL_STD", FileName: "ul.toml"}},
	})

	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/", nil)
	p.dashboard(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200, got %d: %s", rec.Code, rec.Body.String())
	}
	body := rec.Body.String()
	if !strings.Contains(body, "actuary-alice") {
		t.Errorf("dashboard HTML missing job owner 'actuary-alice'")
	}
	if !strings.Contains(body, "gpu-node-1") {
		t.Errorf("dashboard HTML missing worker name 'gpu-node-1'")
	}

	// Worker query failure degrades gracefully to HTTP 200.
	store.listWorkersErr = errors.New("workers unavailable")
	recWarn := httptest.NewRecorder()
	p.dashboard(recWarn, httptest.NewRequest(http.MethodGet, "/", nil))
	if recWarn.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200 on worker warning, got %d", recWarn.Code)
	}

	// Job list failure returns HTTP 500.
	store.listJobsErr = errors.New("db down")
	recErr := httptest.NewRecorder()
	p.dashboard(recErr, httptest.NewRequest(http.MethodGet, "/", nil))
	if recErr.Code != http.StatusInternalServerError {
		t.Fatalf("expected HTTP 500 on ListJobs error, got %d", recErr.Code)
	}
}

func TestJobDetailHandlerWithStubStore(t *testing.T) {
	now := time.Now().UTC()
	wkID := uuid.New()
	parentID := uuid.New()
	childID := uuid.New()
	startedAt := now.Add(-5 * time.Minute)
	completedAt := now.Add(-1 * time.Minute)

	parentJob := &jobs.Job{
		ID:          parentID,
		Owner:       "bob",
		Status:      jobs.StatusCompleted,
		WorkerID:    &wkID,
		RunConfig:   json.RawMessage(`{"job_type":"scenario","owner":"bob"}`),
		CreatedAt:   now.Add(-6 * time.Minute),
		StartedAt:   &startedAt,
		CompletedAt: &completedAt,
	}
	childJob := &jobs.Job{
		ID:          childID,
		Owner:       "bob",
		Status:      jobs.StatusCompleted,
		ParentJobID: &parentID,
		RunConfig:   json.RawMessage(`{"job_type":"scenario","owner":"bob"}`),
		CreatedAt:   now.Add(-3 * time.Minute),
		StartedAt:   &startedAt,
		CompletedAt: &completedAt,
	}

	store := &stubJobReadStore{
		jobsByID: map[uuid.UUID]*jobs.Job{
			parentID: parentJob,
			childID:  childJob,
		},
		childJobs: map[uuid.UUID][]jobs.Job{
			parentID: {*childJob},
		},
		workersByID: map[uuid.UUID]*jobs.Worker{
			wkID: {ID: wkID, Name: "worker-alpha", Status: jobs.WorkerOnline, HeartbeatAt: now},
		},
	}
	p := &pageHandlers{store: store, outputDir: t.TempDir()}

	// Invalid UUID -> 400.
	recBad := httptest.NewRecorder()
	p.jobDetail(recBad, withChiParam(httptest.NewRequest(http.MethodGet, "/jobs/not-a-uuid", nil), "id", "not-a-uuid"))
	if recBad.Code != http.StatusBadRequest {
		t.Fatalf("expected HTTP 400 for invalid UUID, got %d", recBad.Code)
	}

	// Missing job -> 404.
	missingID := uuid.New().String()
	recMiss := httptest.NewRecorder()
	p.jobDetail(recMiss, withChiParam(httptest.NewRequest(http.MethodGet, "/jobs/"+missingID, nil), "id", missingID))
	if recMiss.Code != http.StatusNotFound {
		t.Fatalf("expected HTTP 404 for unknown job, got %d", recMiss.Code)
	}

	// Parent job -> 200 with worker + child reference.
	recParent := httptest.NewRecorder()
	p.jobDetail(recParent, withChiParam(httptest.NewRequest(http.MethodGet, "/jobs/"+parentID.String(), nil), "id", parentID.String()))
	if recParent.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200 for parent job, got %d: %s", recParent.Code, recParent.Body.String())
	}
	if !strings.Contains(recParent.Body.String(), "worker-alpha") {
		t.Errorf("job detail missing worker name 'worker-alpha'")
	}
	if !strings.Contains(recParent.Body.String(), childID.String()) {
		t.Errorf("parent job detail missing child job ID %s", childID)
	}

	// Child job -> 200 with parent link.
	recChild := httptest.NewRecorder()
	p.jobDetail(recChild, withChiParam(httptest.NewRequest(http.MethodGet, "/jobs/"+childID.String(), nil), "id", childID.String()))
	if recChild.Code != http.StatusOK {
		t.Fatalf("expected HTTP 200 for child job, got %d: %s", recChild.Code, recChild.Body.String())
	}
	if !strings.Contains(recChild.Body.String(), parentID.String()) {
		t.Errorf("child job detail missing parent job ID %s", parentID)
	}
}

func TestCreateJobFormValidationErrorsWithoutPostgres(t *testing.T) {
	p := &pageHandlers{dataDir: t.TempDir()}

	cases := []struct {
		name     string
		form     url.Values
		wantText string
	}{
		{
			name:     "missing owner and projection date",
			form:     url.Values{"job_type": {"projection"}},
			wantText: "Owner and projection date are required.",
		},
		{
			name: "csv source without contract file",
			form: url.Values{
				"job_type":        {"projection"},
				"owner":           {"alice"},
				"projection_date": {"2025-12-31"},
				"contract_source": {"csv"},
			},
			wantText: "Contract file is required when using CSV source.",
		},
		{
			name: "database source without snapshot",
			form: url.Values{
				"job_type":        {"projection"},
				"owner":           {"alice"},
				"projection_date": {"2025-12-31"},
				"contract_source": {"database"},
			},
			wantText: "Database snapshot is required when using database source.",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodPost, "/jobs", strings.NewReader(tc.form.Encode()))
			req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
			rec := httptest.NewRecorder()
			p.createJobForm(rec, req)
			if rec.Code != http.StatusBadRequest {
				t.Fatalf("expected HTTP 400, got %d: %s", rec.Code, rec.Body.String())
			}
			if !strings.Contains(rec.Body.String(), tc.wantText) {
				t.Errorf("expected body to contain %q, got %q", tc.wantText, rec.Body.String())
			}
		})
	}
}

func TestWorkersPerformanceBlocksExtractsAndCmdkWithStubStore(t *testing.T) {
	now := time.Now().UTC()
	wkID := uuid.New()
	jobID := uuid.New()
	elapsedMs := int64(2000)
	successPols := 500
	startedAt := now.Add(-5 * time.Minute)
	completedAt := now.Add(-4 * time.Minute)

	store := &stubJobReadStore{
		jobs: []jobs.Job{
			{
				ID:                 jobID,
				Owner:              "carol",
				Status:             jobs.StatusCompleted,
				WorkerID:           &wkID,
				ElapsedMs:          &elapsedMs,
				SuccessfulPolicies: &successPols,
				CreatedAt:          now.Add(-6 * time.Minute),
				StartedAt:          &startedAt,
				CompletedAt:        &completedAt,
			},
		},
		searchHits: []jobs.JobSearchHit{
			{ID: jobID, Owner: "carol", Status: jobs.StatusCompleted},
		},
		workers: []jobs.Worker{
			{ID: wkID, Name: "wk-perf-1", Status: jobs.WorkerOnline, HeartbeatAt: now},
		},
		blocks: []jobs.BlockSummary{
			{ProductType: "universal_life", TotalCount: 1200, LoadCount: 1, LoadIDs: []int64{7}},
		},
		blockLoads: map[string][]jobs.InforceLoadRef{
			"universal_life": {{LoadID: 7, Name: "ul_2025.csv", ValuationDate: now, PolicyCount: 1200}},
		},
		inforceLoads: []jobs.InforceLoad{
			{LoadID: 7, Name: "ul_2025.csv", ValuationDate: now, CreatedAt: now, RecordCount: 1200},
		},
		inforceLoadsByID: map[int64]*jobs.InforceLoad{
			7: {LoadID: 7, Name: "ul_2025.csv", ValuationDate: now, CreatedAt: now, RecordCount: 1200},
		},
		snapshotJobs: map[string][]jobs.Job{
			"7": {{ID: jobID, Owner: "carol", Status: jobs.StatusCompleted}},
		},
	}

	p := &pageHandlers{store: store}

	// Workers page.
	recWk := httptest.NewRecorder()
	p.workersPage(recWk, httptest.NewRequest(http.MethodGet, "/workers", nil))
	if recWk.Code != http.StatusOK || !strings.Contains(recWk.Body.String(), "wk-perf-1") {
		t.Fatalf("workersPage unexpected response: %d", recWk.Code)
	}

	// Performance page.
	recPerf := httptest.NewRecorder()
	p.performancePage(recPerf, httptest.NewRequest(http.MethodGet, "/performance", nil))
	if recPerf.Code != http.StatusOK || !strings.Contains(recPerf.Body.String(), "wk-perf-1") {
		t.Fatalf("performancePage unexpected response: %d", recPerf.Code)
	}

	// Blocks page (with selected block).
	recBlk := httptest.NewRecorder()
	p.blocks(recBlk, httptest.NewRequest(http.MethodGet, "/blocks?id=universal_life", nil))
	if recBlk.Code != http.StatusOK || !strings.Contains(recBlk.Body.String(), "ul_2025.csv") {
		t.Fatalf("blocks unexpected response: %d", recBlk.Code)
	}

	// Extracts page (with selected load).
	recExt := httptest.NewRecorder()
	p.extracts(recExt, httptest.NewRequest(http.MethodGet, "/extracts?id=7", nil))
	if recExt.Code != http.StatusOK || !strings.Contains(recExt.Body.String(), "ul_2025.csv") {
		t.Fatalf("extracts unexpected response: %d", recExt.Code)
	}

	// Command-palette search includes stub SearchJobs hits.
	recSearch := httptest.NewRecorder()
	p.cmdkSearch(recSearch, httptest.NewRequest(http.MethodGet, "/api/search?q=carol", nil))
	if recSearch.Code != http.StatusOK || !strings.Contains(recSearch.Body.String(), jobID.String()) {
		t.Fatalf("cmdkSearch unexpected response: %d body=%s", recSearch.Code, recSearch.Body.String())
	}

	// Blocks store failure -> 503.
	store.listBlocksErr = errors.New("pg timeout")
	recBlkErr := httptest.NewRecorder()
	p.blocks(recBlkErr, httptest.NewRequest(http.MethodGet, "/blocks", nil))
	if recBlkErr.Code != http.StatusServiceUnavailable {
		t.Fatalf("expected HTTP 503 on ListBlocks error, got %d", recBlkErr.Code)
	}
}
