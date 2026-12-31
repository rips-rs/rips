package web

import (
	"bytes"
	"fmt"
	"html/template"
	"math"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

func TestRunDetailAndRunsList_ConcurrentNoRace(t *testing.T) {
	tmpOut := t.TempDir()
	runID := uuid.New().String()
	traceDir := filepath.Join(tmpOut, "runs", runID+"_trace")
	if err := os.MkdirAll(traceDir, 0755); err != nil {
		t.Fatalf("mkdir traceDir: %v", err)
	}
	if err := os.WriteFile(filepath.Join(traceDir, "policy_POL-1.jsonl"), []byte(`{"month":1}`+"\n"), 0644); err != nil {
		t.Fatalf("write policy trace: %v", err)
	}

	cat := &catalog.InspectCatalog{
		Runs: []catalog.Run{
			{
				RunID:               runID,
				RunName:             "race-check-run",
				CreatedAt:           "2026-01-01T00:00:00Z",
				ProjectionStartDate: "2025-12-31",
				Status:              "completed",
				HasTraceData:        false,
			},
		},
	}

	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		Catalog:     cat,
		OutputDir:   tmpOut,
		ErrorWriter: errWriter,
	})

	const workers = 20
	var wg sync.WaitGroup
	wg.Add(workers)
	for i := 0; i < workers; i++ {
		i := i
		go func() {
			defer wg.Done()
			for iter := 0; iter < 15; iter++ {
				path := "/runs/" + runID
				if i%2 == 1 {
					path = "/runs"
				}
				req := httptest.NewRequest(http.MethodGet, path, nil)
				rec := httptest.NewRecorder()
				router.ServeHTTP(rec, req)
				if rec.Code != http.StatusOK {
					t.Errorf("GET %s status = %d, want 200", path, rec.Code)
					return
				}
			}
		}()
	}
	wg.Wait()

	if cat.Runs[0].HasTraceData {
		t.Errorf("shared InspectCatalog entry was mutated in place (HasTraceData = true)")
	}
}

func TestArchiveRunCardEnablesAuditFromClickHouseTraceWithoutJsonl(t *testing.T) {
	r := &catalog.Run{
		RunID:               "00000000-0000-0000-0000-000000000099",
		RunName:             "ch-tracestore-only",
		ProjectionStartDate: "2026-01-01",
		Status:              "completed",
		HasAuditData:        false,
		HasTraceData:        true,
	}
	card := shapeArchiveRunCard(r)
	if !card.HasAudit {
		t.Fatalf("expected HasAudit=true when ClickHouse HasTraceData=true without local JSONL")
	}
}

type failWriteResponseWriter struct {
	hdr    http.Header
	status int
}

func (f *failWriteResponseWriter) Header() http.Header {
	if f.hdr == nil {
		f.hdr = make(http.Header)
	}
	return f.hdr
}

func (f *failWriteResponseWriter) WriteHeader(code int) {
	if f.status == 0 {
		f.status = code
	}
}

func (f *failWriteResponseWriter) Write(_ []byte) (int, error) {
	return 0, fmt.Errorf("simulated broken client pipe")
}

func TestRenderTrace_RoutesTemplateErrorToWriteTemplateError(t *testing.T) {
	errWriter, sink := newRecordedWriter()
	fw := &failWriteResponseWriter{}
	req := httptest.NewRequest(http.MethodGet, "/runs/r1/trace", nil)

	renderTrace(fw, errWriter, req, traceData{
		View:  "index",
		RunID: "r1",
	})

	sink.mu.Lock()
	defer sink.mu.Unlock()
	if len(sink.sysRows) != 1 {
		t.Fatalf("expected 1 system_errors row from renderTrace failure, got %d", len(sink.sysRows))
	}
	if sink.sysRows[0].Source != ledger.SysErrSrcTemplateRender {
		t.Errorf("source = %q, want %q", sink.sysRows[0].Source, ledger.SysErrSrcTemplateRender)
	}
	if !strings.Contains(sink.sysRows[0].Details, "run_trace.html") {
		t.Errorf("details = %q, expected template run_trace.html", sink.sysRows[0].Details)
	}
}

func TestCreateJobAndRegisterWorker_OversizedBodyReturns400(t *testing.T) {
	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		InternalAPIKey: "secret-test-key",
		ErrorWriter:    errWriter,
	})

	oversized := `{"owner":"alice","projection_date":"2025-12-31","contract_file":"` +
		strings.Repeat("x", maxJSONBodyBytes+1024) + `"}`

	// 1. POST /api/jobs > 4 MiB -> HTTP 400
	reqJob := httptest.NewRequest(http.MethodPost, "/api/jobs", strings.NewReader(oversized))
	reqJob.Header.Set("Content-Type", "application/json")
	recJob := httptest.NewRecorder()
	router.ServeHTTP(recJob, reqJob)
	if recJob.Code != http.StatusBadRequest {
		t.Fatalf("POST /api/jobs oversized status = %d, want 400; body=%s", recJob.Code, recJob.Body.String())
	}
	if !strings.Contains(recJob.Body.String(), "exceeds") {
		t.Errorf("expected body size limit message, got %q", recJob.Body.String())
	}

	// 2. POST /api/internal/workers/register > 4 MiB -> HTTP 400
	oversizedWorker := `{"id":"` + uuid.New().String() + `","name":"` +
		strings.Repeat("w", maxJSONBodyBytes+1024) + `"}`
	reqWorker := httptest.NewRequest(http.MethodPost, "/api/internal/workers/register", strings.NewReader(oversizedWorker))
	reqWorker.Header.Set("Content-Type", "application/json")
	reqWorker.Header.Set("Authorization", "Bearer secret-test-key")
	recWorker := httptest.NewRecorder()
	router.ServeHTTP(recWorker, reqWorker)
	if recWorker.Code != http.StatusBadRequest {
		t.Fatalf("POST /api/internal/workers/register oversized status = %d, want 400; body=%s", recWorker.Code, recWorker.Body.String())
	}
}

func TestRequireAPIKey_ConstantTimeCompare(t *testing.T) {
	ih := &internalHandlers{apiKey: "super-secret-token"}
	called := false
	protected := ih.requireAPIKey(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		called = true
		w.WriteHeader(http.StatusOK)
	}))

	for _, bad := range []string{
		"",
		"Bearer wrong",
		"Bearer super-secret-tokeN", // equal length, 1-byte mismatch
		"Basic super-secret-token",
	} {
		called = false
		req := httptest.NewRequest(http.MethodGet, "/api/internal/data-bundle", nil)
		if bad != "" {
			req.Header.Set("Authorization", bad)
		}
		rec := httptest.NewRecorder()
		protected.ServeHTTP(rec, req)
		if rec.Code != http.StatusUnauthorized || called {
			t.Errorf("auth=%q: got code=%d called=%v, want 401/false", bad, rec.Code, called)
		}
	}

	reqOK := httptest.NewRequest(http.MethodGet, "/api/internal/data-bundle", nil)
	reqOK.Header.Set("Authorization", "Bearer super-secret-token")
	recOK := httptest.NewRecorder()
	protected.ServeHTTP(recOK, reqOK)
	if recOK.Code != http.StatusOK || !called {
		t.Errorf("valid token: got code=%d called=%v, want 200/true", recOK.Code, called)
	}
}

func TestValidateWorkerHostname_RejectsMalformedAndSSRFHosts(t *testing.T) {
	validHosts := []string{
		"",
		"localhost",
		"worker-01",
		"worker-01.internal.example",
		"192.0.2.10",
		"127.0.0.1",
	}
	for _, h := range validHosts {
		if err := validateWorkerHostname(h); err != nil {
			t.Errorf("validateWorkerHostname(%q) unexpected error: %v", h, err)
		}
	}

	malformedHosts := []string{
		"127.0.0.1:8080",
		"127.0.0.1/api/internal/data-bundle#",
		"worker.local/admin",
		"worker.local?foo=bar",
		"worker.local#frag",
		"user@127.0.0.1",
		"[::1]",
		"::1",
		"host%2fwith%2fslash",
		"host with spaces",
		" leadingspace.local",
	}

	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		InternalAPIKey: "test-key",
		ErrorWriter:    errWriter,
	})

	for _, bad := range malformedHosts {
		if err := validateWorkerHostname(bad); err == nil {
			t.Errorf("validateWorkerHostname(%q) = nil, expected rejection", bad)
		}

		payload := fmt.Sprintf(`{"id":%q,"name":"w1","hostname":%q}`, uuid.New().String(), bad)
		req := httptest.NewRequest(http.MethodPost, "/api/internal/workers/register", bytes.NewBufferString(payload))
		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("Authorization", "Bearer test-key")
		rec := httptest.NewRecorder()
		router.ServeHTTP(rec, req)
		if rec.Code != http.StatusBadRequest {
			t.Errorf("registerWorker(hostname=%q) status = %d, want 400; body=%s", bad, rec.Code, rec.Body.String())
		}
	}
}

func TestJSONHandlers_EnforceMaxBytesReader(t *testing.T) {
	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		InternalAPIKey: "secret-test-key",
		ErrorWriter:    errWriter,
	})

	jobID := uuid.New().String()
	workerID := uuid.New().String()

	oversizedJSON := `{"pad":"` + strings.Repeat("a", maxJSONBodyBytes+1024) + `"}`
	oversizedProgress := `[{"type":"progress","phase":"` + strings.Repeat("p", maxProgressBodyBytes+1024) + `"}]`

	cases := []struct {
		name   string
		method string
		path   string
		body   string
		auth   bool
	}{
		{
			name:   "heartbeatWorker",
			method: http.MethodPut,
			path:   "/api/internal/workers/" + workerID + "/heartbeat",
			body:   oversizedJSON,
			auth:   true,
		},
		{
			name:   "postProgress",
			method: http.MethodPost,
			path:   "/api/internal/jobs/" + jobID + "/progress",
			body:   oversizedProgress,
			auth:   true,
		},
		{
			name:   "setJobPreserve",
			method: http.MethodPost,
			path:   "/api/jobs/" + jobID + "/preserve",
			body:   oversizedJSON,
		},
		{
			name:   "createSensitivities",
			method: http.MethodPost,
			path:   "/api/jobs/" + jobID + "/sensitivities",
			body:   oversizedJSON,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.body))
			req.Header.Set("Content-Type", "application/json")
			if tc.auth {
				req.Header.Set("Authorization", "Bearer secret-test-key")
			}
			if tc.name == "postProgress" {
				req.Header.Set(HeaderAttemptID, uuid.New().String())
			}
			rec := httptest.NewRecorder()
			router.ServeHTTP(rec, req)
			if rec.Code != http.StatusBadRequest {
				t.Fatalf("%s oversized status = %d, want 400; body=%s", tc.name, rec.Code, rec.Body.String())
			}
			if !strings.Contains(rec.Body.String(), "exceeds") {
				t.Errorf("%s expected size-limit message, got %q", tc.name, rec.Body.String())
			}
		})
	}
}

func TestUploadOutput_AtomicWriteCleansTempAndLeavesNoPartials(t *testing.T) {
	outDir := t.TempDir()
	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		InternalAPIKey: "secret-test-key",
		OutputDir:      outDir,
		ErrorWriter:    errWriter,
	})
	jobID := uuid.New().String()

	// 1. Valid upload writes atomically and leaves no .upload-* temp files.
	var okBuf bytes.Buffer
	mw := multipart.NewWriter(&okBuf)
	part, err := mw.CreateFormFile("file", "run-atomic.json")
	if err != nil {
		t.Fatalf("CreateFormFile: %v", err)
	}
	_, _ = part.Write([]byte(`{"run_id":"run-atomic"}`))
	_ = mw.Close()

	reqOK := httptest.NewRequest(http.MethodPost, "/api/internal/jobs/"+jobID+"/output", &okBuf)
	reqOK.Header.Set("Content-Type", mw.FormDataContentType())
	reqOK.Header.Set("Authorization", "Bearer secret-test-key")
	recOK := httptest.NewRecorder()
	router.ServeHTTP(recOK, reqOK)
	if recOK.Code != http.StatusOK {
		t.Fatalf("valid upload status = %d, want 200; body=%s", recOK.Code, recOK.Body.String())
	}

	runsDir := filepath.Join(outDir, "runs")
	entries, err := os.ReadDir(runsDir)
	if err != nil {
		t.Fatalf("ReadDir: %v", err)
	}
	for _, e := range entries {
		if strings.HasPrefix(e.Name(), ".upload-") {
			t.Errorf("leftover temp file after successful upload: %s", e.Name())
		}
	}

	// 2. Truncated multipart upload must fail without creating target or leaving temp files.
	var truncBuf bytes.Buffer
	mw2 := multipart.NewWriter(&truncBuf)
	part2, err := mw2.CreateFormFile("file", "run-partial.json")
	if err != nil {
		t.Fatalf("CreateFormFile: %v", err)
	}
	_, _ = part2.Write([]byte(`{"incomplete":true`))
	// Deliberately omit mw2.Close() so the multipart stream terminates unexpectedly mid-part.

	reqTrunc := httptest.NewRequest(http.MethodPost, "/api/internal/jobs/"+jobID+"/output", &truncBuf)
	reqTrunc.Header.Set("Content-Type", mw2.FormDataContentType())
	reqTrunc.Header.Set("Authorization", "Bearer secret-test-key")
	recTrunc := httptest.NewRecorder()
	router.ServeHTTP(recTrunc, reqTrunc)
	if recTrunc.Code == http.StatusOK {
		t.Fatalf("truncated upload unexpectedly succeeded: %s", recTrunc.Body.String())
	}
	if _, err := os.Stat(filepath.Join(runsDir, "run-partial.json")); !os.IsNotExist(err) {
		t.Fatalf("truncated upload left partial destination file behind")
	}
	entries, err = os.ReadDir(runsDir)
	if err != nil {
		t.Fatalf("ReadDir: %v", err)
	}
	for _, e := range entries {
		if strings.HasPrefix(e.Name(), ".upload-") {
			t.Errorf("leftover temp file after failed upload: %s", e.Name())
		}
	}
}

func TestMarshalChartJSON_FallsBackToValidJSOnMarshalError(t *testing.T) {
	got := marshalChartJSON("test_chart", math.NaN(), "[]")
	if string(got) != "[]" {
		t.Fatalf("marshalChartJSON(NaN) = %q, want %q", got, "[]")
	}
}

func TestRenderTemplate_MidRenderErrorWritesClean500WithNoPartialHTML(t *testing.T) {
	errWriter, sink := newRecordedWriter()
	tmpl := template.Must(template.New("broken").Parse(`{{define "page"}}<html><body>partial-prefix{{.MissingField}}</body></html>{{end}}`))

	req := httptest.NewRequest(http.MethodGet, "/broken", nil)
	rec := httptest.NewRecorder()
	renderTemplate(rec, errWriter, req, tmpl, "page", "broken.html", struct{}{})

	if rec.Code != http.StatusInternalServerError {
		t.Fatalf("status = %d, want 500", rec.Code)
	}
	if strings.Contains(rec.Body.String(), "partial-prefix") {
		t.Fatalf("mid-render failure leaked partial HTML into response body: %q", rec.Body.String())
	}
	sink.mu.Lock()
	defer sink.mu.Unlock()
	if len(sink.sysRows) != 1 || sink.sysRows[0].Source != ledger.SysErrSrcTemplateRender {
		t.Fatalf("expected 1 template_render_failure row, got %+v", sink.sysRows)
	}
}

func TestRenderTemplate_SuccessWritesContentTypeAndBody(t *testing.T) {
	errWriter, _ := newRecordedWriter()
	tmpl := template.Must(template.New("ok").Parse(`{{define "page"}}<p>hello {{.Name}}</p>{{end}}`))

	req := httptest.NewRequest(http.MethodGet, "/ok", nil)
	rec := httptest.NewRecorder()
	renderTemplate(rec, errWriter, req, tmpl, "page", "ok.html", struct{ Name string }{"world"})

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", rec.Code)
	}
	if ct := rec.Header().Get("Content-Type"); ct != "text/html; charset=utf-8" {
		t.Errorf("Content-Type = %q, want text/html; charset=utf-8", ct)
	}
	if got := rec.Body.String(); got != "<p>hello world</p>" {
		t.Errorf("body = %q, want %q", got, "<p>hello world</p>")
	}
}

func TestJobDetailTemplate_SSEHardening(t *testing.T) {
	var buf bytes.Buffer
	data := jobDetailData{
		Job: &jobs.Job{
			ID:     uuid.New(),
			Status: jobs.StatusRunning,
			Owner:  "alice",
		},
		IsActive: true,
	}
	if err := jobDetailTmpl.ExecuteTemplate(&buf, "layout", data); err != nil {
		t.Fatalf("render job_detail.html: %v", err)
	}
	html := buf.String()

	if !strings.Contains(html, "function appendEvent") {
		t.Fatalf("expected active job SSE script to render in job_detail.html")
	}
	if strings.Contains(html, "row.innerHTML") {
		t.Errorf("job_detail.html appendEvent must not use unescaped row.innerHTML")
	}
	if strings.Contains(html, "catch(err) {}") {
		t.Errorf("job_detail.html must not contain empty catch(err) {} blocks")
	}
	if strings.Contains(html, "es.onerror = function() { es.close(); }") {
		t.Errorf("job_detail.html must not unconditionally call es.close() in es.onerror")
	}
	if !strings.Contains(html, "d.error") {
		t.Errorf("job_detail.html failed SSE listener must surface d.error from e.data")
	}
}
