package web

import (
	"bytes"
	"encoding/json"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

func TestPostProgress_EmitsSingleSSEAndPopulatesLiveResults(t *testing.T) {
	tmpOut := t.TempDir()
	broker := sse.NewBroker()
	errWriter, _ := newRecordedWriter()
	mgr := jobs.NewManager(nil, nil, 0, broker, true)

	router := NewRouter(RouterConfig{
		Manager:        mgr,
		Broker:         broker,
		OutputDir:      tmpOut,
		InternalAPIKey: "secret-token",
		ErrorWriter:    errWriter,
	})

	jobID := uuid.New()
	sub := broker.Subscribe(jobID.String())
	defer broker.Unsubscribe(jobID.String(), sub)

	month := uint32(1)
	av := 98765.43
	pct := -3.5
	events := []engine.ProgressEvent{
		{
			Type:    engine.EventPhase,
			Phase:   "projection",
			Message: "running outer loop",
		},
		{
			Type:              engine.EventBlockMonthResult,
			BlockID:           "block-va",
			Month:             &month,
			TotalAccountValue: &av,
		},
		{
			Type:             engine.EventDirectionChange,
			Kind:             "cash_flow_flip",
			BlockID:          "block-va",
			Month:            &month,
			PercentageChange: &pct,
			Detail:           "flipped negative",
		},
	}
	payload, _ := json.Marshal(events)

	req := httptest.NewRequest(http.MethodPost, "/api/internal/jobs/"+jobID.String()+"/progress", bytes.NewReader(payload))
	req.Header.Set("Authorization", "Bearer secret-token")
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set(HeaderAttemptID, uuid.New().String())
	rec := httptest.NewRecorder()
	router.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("POST /progress status = %d, body = %s", rec.Code, rec.Body.String())
	}

	// Must emit exactly 3 SSE events (never duplicated by internalHandlers).
	var gotSSE []string
	for len(sub.Ch()) > 0 {
		ev := <-sub.Ch()
		gotSSE = append(gotSSE, ev.Name)
	}
	wantSSE := []string{"phase", "block_month_result", "direction_change"}
	if len(gotSSE) != len(wantSSE) {
		t.Fatalf("SSE count = %d (%v), want %d (%v)", len(gotSSE), gotSSE, len(wantSSE), wantSSE)
	}
	for i := range wantSSE {
		if gotSSE[i] != wantSSE[i] {
			t.Errorf("SSE[%d] = %q, want %q", i, gotSSE[i], wantSSE[i])
		}
	}

	// GET /api/jobs/{id}/live-results must return the cached remote block_month_result and direction_change.
	liveReq := httptest.NewRequest(http.MethodGet, "/api/jobs/"+jobID.String()+"/live-results", nil)
	liveRec := httptest.NewRecorder()
	router.ServeHTTP(liveRec, liveReq)
	if liveRec.Code != http.StatusOK {
		t.Fatalf("GET /live-results status = %d, body = %s", liveRec.Code, liveRec.Body.String())
	}

	var liveResp struct {
		LatestMonth uint32                                  `json:"latest_month"`
		Blocks      map[string][]jobs.BlockMonthResultEntry `json:"blocks"`
	}
	if err := json.Unmarshal(liveRec.Body.Bytes(), &liveResp); err != nil {
		t.Fatalf("unmarshal live-results: %v", err)
	}
	if liveResp.LatestMonth != 1 {
		t.Errorf("live-results latest_month = %d, want 1", liveResp.LatestMonth)
	}
	if len(liveResp.Blocks["block-va"]) != 1 || liveResp.Blocks["block-va"][0].TotalAccountValue != av {
		t.Fatalf("live-results blocks = %+v, want block-va month 1 AV %v", liveResp.Blocks, av)
	}
	dcs := mgr.ResultCache.GetDirectionChanges(jobID.String())
	if len(dcs) != 1 || dcs[0].Kind != "cash_flow_flip" {
		t.Fatalf("ResultCache direction_changes = %+v, want cash_flow_flip", dcs)
	}
}

func buildMultipartUpload(t *testing.T, files map[string]string) (*bytes.Buffer, string) {
	t.Helper()
	var buf bytes.Buffer
	mw := multipart.NewWriter(&buf)
	for relPath, content := range files {
		part, err := mw.CreateFormFile("file", relPath)
		if err != nil {
			t.Fatalf("CreateFormFile(%q): %v", relPath, err)
		}
		if _, err := part.Write([]byte(content)); err != nil {
			t.Fatalf("write part(%q): %v", relPath, err)
		}
	}
	if err := mw.Close(); err != nil {
		t.Fatalf("close multipart: %v", err)
	}
	return &buf, mw.FormDataContentType()
}

func TestUploadOutput_AllowsTraceSubdirAndPanicJson_RejectsTraversal(t *testing.T) {
	tmpOut := t.TempDir()
	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		OutputDir:      tmpOut,
		InternalAPIKey: "secret-token",
		ErrorWriter:    errWriter,
	})

	jobID := uuid.New()
	runID := uuid.New().String()

	validFiles := map[string]string{
		runID + ".json":                      `{"run_id":"` + runID + `"}`,
		jobID.String() + "_panic.json":       `{"run_id":"` + jobID.String() + `","message":"boom"}`,
		runID + "_trace/policy_P001.jsonl":   `{"policy_id":"P001","month":1}` + "\n",
		runID + "_trace/holding_BOND1.jsonl": `{"holding_id":"BOND1","month":1}` + "\n",
	}
	body, contentType := buildMultipartUpload(t, validFiles)

	req := httptest.NewRequest(http.MethodPost, "/api/internal/jobs/"+jobID.String()+"/output", body)
	req.Header.Set("Authorization", "Bearer secret-token")
	req.Header.Set("Content-Type", contentType)
	rec := httptest.NewRecorder()
	router.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("valid upload status = %d, body = %s", rec.Code, rec.Body.String())
	}

	for rel, wantContent := range validFiles {
		full := filepath.Join(tmpOut, "runs", filepath.FromSlash(rel))
		got, err := os.ReadFile(full)
		if err != nil {
			t.Fatalf("expected uploaded file at %s: %v", full, err)
		}
		if string(got) != wantContent {
			t.Errorf("%s content = %q, want %q", rel, string(got), wantContent)
		}
	}

	badPaths := []string{
		"../escape.json",
		runID + "_trace/../../escape.json",
		"/etc/passwd",
		runID + `_trace\policy_P001.jsonl`,
		"arbitrary_subdir/file.json",
		runID + "_trace/nested/file.jsonl",
		"_trace/policy_P001.jsonl",
		runID + "_trace/",
	}
	for _, bad := range badPaths {
		t.Run(bad, func(t *testing.T) {
			badBody, badCT := buildMultipartUpload(t, map[string]string{bad: "malicious"})
			badReq := httptest.NewRequest(http.MethodPost, "/api/internal/jobs/"+jobID.String()+"/output", badBody)
			badReq.Header.Set("Authorization", "Bearer secret-token")
			badReq.Header.Set("Content-Type", badCT)
			badRec := httptest.NewRecorder()
			router.ServeHTTP(badRec, badReq)
			if badRec.Code != http.StatusBadRequest {
				t.Errorf("path %q status = %d, want 400; body = %s", bad, badRec.Code, badRec.Body.String())
			}
		})
	}

	// Ensure ../escape.json was never written outside runs/.
	if _, err := os.Stat(filepath.Join(tmpOut, "escape.json")); !os.IsNotExist(err) {
		t.Errorf("traversal file escaped into %s", filepath.Join(tmpOut, "escape.json"))
	}
}
