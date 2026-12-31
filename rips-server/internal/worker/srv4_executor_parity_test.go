package worker

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"mime"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

func buildMinimalBundle(t *testing.T) []byte {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	content := []byte("id,val\n1,2\n")
	hdr := &tar.Header{
		Name: "dummy.csv",
		Mode: 0o644,
		Size: int64(len(content)),
	}
	if err := tw.WriteHeader(hdr); err != nil {
		t.Fatalf("tar header: %v", err)
	}
	if _, err := tw.Write(content); err != nil {
		t.Fatalf("tar write: %v", err)
	}
	_ = tw.Close()
	_ = gz.Close()
	return buf.Bytes()
}

func TestExecutor_ValidationErrorCapturedAndReported(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}

	scriptPath := filepath.Join(t.TempDir(), "fake-engine-val.sh")
	script := `#!/bin/sh
printf '{"type":"validation_error","message":"missing mortality rate table cso_2017.csv"}\n'
exit 1
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	bundleBytes := buildMinimalBundle(t)
	var (
		mu       sync.Mutex
		received []engine.ProgressEvent
	)
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/api/internal/data-bundle":
			w.Header().Set("ETag", `"hash1"`)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(bundleBytes)
		case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "progress":
			var batch []engine.ProgressEvent
			if err := json.NewDecoder(r.Body).Decode(&batch); err != nil {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			mu.Lock()
			received = append(received, batch...)
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok"}`))
		default:
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok"}`))
		}
	})

	client := NewClient("http://coordinator.local", "key")
	client.httpClient.Transport = handlerRoundTripper{handler: handler}
	cache := NewDataCache(t.TempDir())

	job := &jobs.Job{
		ID:        uuid.New(),
		RunConfig: json.RawMessage(`{"projection_date":"2026-01-01","projection_months":12}`),
	}
	executeJob(context.Background(), client, cache, scriptPath, job)

	mu.Lock()
	defer mu.Unlock()
	var failedEv *engine.ProgressEvent
	for i := range received {
		if received[i].Type == engine.EventRunFailed {
			failedEv = &received[i]
		}
	}
	if failedEv == nil {
		t.Fatalf("expected synthesized run_failed event, got %+v", received)
	}
	if failedEv.Error != "missing mortality rate table cso_2017.csv" {
		t.Errorf("run_failed Error = %q, want %q", failedEv.Error, "missing mortality rate table cso_2017.csv")
	}
}

func TestExecutor_PassesRunIDAndUploadsPanicJsonAndTraceFilesBeforeFinalFailure(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}

	scriptPath := filepath.Join(t.TempDir(), "fake-engine-panic.sh")
	// Script checks RIPS_RUN_ID and RIPS_PANIC_DIR, writes {RIPS_RUN_ID}_panic.json
	// and {output_dir}/runs/run123_trace/policy_P1.jsonl, then exits 2.
	script := `#!/bin/sh
set -e
out_dir=""
while [ $# -gt 0 ]; do
  case "$1" in
    --output-dir) out_dir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ -z "$RIPS_RUN_ID" ]; then
  echo "missing RIPS_RUN_ID" >&2
  exit 9
fi
mkdir -p "$RIPS_PANIC_DIR"
printf '{"run_id":"%s","occurred_at":"2026-11-18T12:00:00.000Z","message":"simulated panic","location":"src/main.rs:10"}' "$RIPS_RUN_ID" > "$RIPS_PANIC_DIR/${RIPS_RUN_ID}_panic.json"
mkdir -p "${out_dir}/runs/run123_trace"
printf '{"policy_id":"P1","month":1}\n' > "${out_dir}/runs/run123_trace/policy_P1.jsonl"
exit 2
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	bundleBytes := buildMinimalBundle(t)
	var (
		mu              sync.Mutex
		uploadedNames   []string
		uploadBeforeEnd bool
		sawRunFailed    bool
	)

	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/api/internal/data-bundle":
			w.Header().Set("ETag", `"hash1"`)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(bundleBytes)

		case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "output":
			mr, err := r.MultipartReader()
			if err != nil {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			mu.Lock()
			for {
				p, nErr := mr.NextPart()
				if nErr != nil {
					break
				}
				_, params, _ := mime.ParseMediaType(p.Header.Get("Content-Disposition"))
				uploadedNames = append(uploadedNames, params["filename"])
				_ = p.Close()
			}
			if !sawRunFailed {
				uploadBeforeEnd = true
			}
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok","files_saved":2}`))

		case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "progress":
			var batch []engine.ProgressEvent
			_ = json.NewDecoder(r.Body).Decode(&batch)
			mu.Lock()
			for _, ev := range batch {
				if ev.Type == engine.EventRunFailed {
					sawRunFailed = true
				}
			}
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok"}`))
		}
	})

	client := NewClient("http://coordinator.local", "key")
	client.httpClient.Transport = handlerRoundTripper{handler: handler}
	cache := NewDataCache(t.TempDir())

	jobID := uuid.New()
	job := &jobs.Job{
		ID:        jobID,
		RunConfig: json.RawMessage(`{"projection_date":"2026-01-01","projection_months":12}`),
	}
	executeJob(context.Background(), client, cache, scriptPath, job)

	mu.Lock()
	defer mu.Unlock()
	if !uploadBeforeEnd {
		t.Errorf("expected output upload to complete BEFORE final run_failed progress POST")
	}
	wantPanic := jobID.String() + "_panic.json"
	wantTrace := "run123_trace/policy_P1.jsonl"
	foundPanic, foundTrace := false, false
	for _, name := range uploadedNames {
		if name == wantPanic {
			foundPanic = true
		}
		if name == wantTrace {
			foundTrace = true
		}
	}
	if !foundPanic || !foundTrace {
		t.Fatalf("uploadedNames = %v, want both %q and %q", uploadedNames, wantPanic, wantTrace)
	}
}

func TestExecutor_WarmPoolPanicPreservesPanicFileForUpload(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}

	scriptPath := filepath.Join(t.TempDir(), "fake-warm-panic.sh")
	script := `#!/bin/sh
if [ "$1" != "serve-jobs" ]; then
  echo "expected serve-jobs, got $1" >&2
  exit 2
fi
printf '{"type":"worker_ready","protocol_version":1,"stderr_fence":true,"pid":%d}\n' "$$"
IFS= read -r line
outdir=$(printf '%s' "$line" | sed -n 's/.*"output_dir":"\([^"]*\)".*/\1/p')
jobid=$(printf '%s' "$line" | sed -n 's/.*"job_id":"\([^"]*\)".*/\1/p')
mkdir -p "$outdir/runs"
printf '{"run_id":"%s","occurred_at":"2026-05-11T12:00:00.000Z","message":"warm worker panic","location":"src/alm/mod.rs:99"}' "$jobid" > "$outdir/runs/${jobid}_panic.json"
echo "thread main panicked at src/alm/mod.rs:99: warm worker panic" >&2
exit 101
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	bundleBytes := buildMinimalBundle(t)
	var (
		mu            sync.Mutex
		uploadedNames []string
		sawRunFailed  bool
		sawCompleted  bool
	)
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/api/internal/data-bundle":
			w.Header().Set("ETag", `"hash-warm-panic"`)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(bundleBytes)
		case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "output":
			mr, err := r.MultipartReader()
			if err != nil {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			mu.Lock()
			for {
				p, nErr := mr.NextPart()
				if nErr != nil {
					break
				}
				_, params, _ := mime.ParseMediaType(p.Header.Get("Content-Disposition"))
				uploadedNames = append(uploadedNames, params["filename"])
				_ = p.Close()
			}
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok","files_saved":1}`))
		case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "progress":
			var batch []engine.ProgressEvent
			_ = json.NewDecoder(r.Body).Decode(&batch)
			mu.Lock()
			for _, ev := range batch {
				if ev.Type == engine.EventRunFailed {
					sawRunFailed = true
				}
				if ev.Type == engine.EventRunCompleted {
					sawCompleted = true
				}
			}
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok"}`))
		default:
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok"}`))
		}
	})

	client := NewClient("http://coordinator.local", "key")
	client.httpClient.Transport = handlerRoundTripper{handler: handler}
	cache := NewDataCache(t.TempDir())
	pool := engine.NewWarmPool(scriptPath, 1)
	defer pool.Close()

	jobID := uuid.New()
	job := &jobs.Job{
		ID:        jobID,
		RunConfig: json.RawMessage(`{"projection_date":"2026-01-01","projection_months":12}`),
	}
	executeJobWithPool(context.Background(), client, cache, scriptPath, pool, job)

	mu.Lock()
	defer mu.Unlock()
	if sawCompleted {
		t.Fatalf("expected warm worker panic NOT to report run_completed")
	}
	if !sawRunFailed {
		t.Fatalf("expected warm worker panic to report run_failed")
	}
	wantPanic := jobID.String() + "_panic.json"
	foundPanic := false
	for _, name := range uploadedNames {
		if name == wantPanic {
			foundPanic = true
		}
	}
	if !foundPanic {
		t.Fatalf("uploadedNames = %v, want panic file %q preserved for upload", uploadedNames, wantPanic)
	}
}

func TestClient_TransferClientUsesStreamingTimeout(t *testing.T) {
	c := NewClient("http://coordinator.local", "key")
	if c.httpClient == nil || c.transferClient == nil {
		t.Fatalf("expected both httpClient and transferClient to be initialized")
	}
	if c.httpClient.Timeout != controlRPCTimeout {
		t.Errorf("httpClient.Timeout = %v, want %v", c.httpClient.Timeout, controlRPCTimeout)
	}
	if c.transferClient.Timeout <= c.httpClient.Timeout {
		t.Errorf("transferClient.Timeout = %v must exceed control RPC timeout %v", c.transferClient.Timeout, c.httpClient.Timeout)
	}
	tr, ok := c.transferClient.Transport.(*http.Transport)
	if !ok || tr == nil {
		t.Fatalf("expected *http.Transport on transferClient, got %T", c.transferClient.Transport)
	}
	if tr.ResponseHeaderTimeout <= 0 {
		t.Errorf("expected positive ResponseHeaderTimeout on transferClient, got %v", tr.ResponseHeaderTimeout)
	}
}

func TestExecutor_UploadFailureRetriesAndRefusesRunCompleted(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}
	origBackoffs := workerRetryBackoffs
	workerRetryBackoffs = []time.Duration{time.Millisecond, time.Millisecond}
	defer func() { workerRetryBackoffs = origBackoffs }()

	scriptPath := filepath.Join(t.TempDir(), "fake-engine-ok.sh")
	script := `#!/bin/sh
set -e
out_dir=""
while [ $# -gt 0 ]; do
  case "$1" in
    --output-dir) out_dir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "${out_dir}/runs"
printf '{"run_id":"run-upload-test"}\n' > "${out_dir}/runs/run-upload-test.json"
printf '{"type":"run_started","run_id":"run-upload-test","total_policies":1,"total_blocks":1}\n'
printf '{"type":"run_completed","run_id":"run-upload-test","status":"completed","total_policies":1,"successful_policies":1}\n'
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	bundleBytes := buildMinimalBundle(t)

	t.Run("transient_upload_failure_retries_and_completes", func(t *testing.T) {
		var (
			mu             sync.Mutex
			uploadAttempts int
			received       []engine.ProgressEvent
		)
		handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch {
			case r.Method == http.MethodGet && r.URL.Path == "/api/internal/data-bundle":
				w.Header().Set("ETag", `"hash-retry"`)
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write(bundleBytes)
			case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "output":
				mu.Lock()
				uploadAttempts++
				attempt := uploadAttempts
				mu.Unlock()
				if attempt == 1 {
					w.WriteHeader(http.StatusBadGateway)
					_, _ = w.Write([]byte("transient 502"))
					return
				}
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte(`{"status":"ok","files_saved":1}`))
			case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "progress":
				var batch []engine.ProgressEvent
				_ = json.NewDecoder(r.Body).Decode(&batch)
				mu.Lock()
				received = append(received, batch...)
				mu.Unlock()
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte(`{"status":"ok"}`))
			}
		})

		client := NewClient("http://coordinator.local", "key")
		client.httpClient.Transport = handlerRoundTripper{handler: handler}
		cache := NewDataCache(t.TempDir())
		job := &jobs.Job{
			ID:        uuid.New(),
			RunConfig: json.RawMessage(`{"projection_date":"2026-01-01","projection_months":12}`),
		}
		executeJob(context.Background(), client, cache, scriptPath, job)

		mu.Lock()
		defer mu.Unlock()
		if uploadAttempts != 2 {
			t.Fatalf("uploadAttempts = %d, want 2", uploadAttempts)
		}
		sawCompleted := false
		for _, ev := range received {
			if ev.Type == engine.EventRunCompleted {
				sawCompleted = true
			}
			if ev.Type == engine.EventRunFailed {
				t.Errorf("unexpected run_failed after upload retry succeeded: %+v", ev)
			}
		}
		if !sawCompleted {
			t.Fatalf("expected run_completed after upload retry succeeded, got %+v", received)
		}
	})

	t.Run("permanent_upload_failure_converts_run_completed_to_run_failed", func(t *testing.T) {
		var (
			mu             sync.Mutex
			uploadAttempts int
			received       []engine.ProgressEvent
		)
		handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch {
			case r.Method == http.MethodGet && r.URL.Path == "/api/internal/data-bundle":
				w.Header().Set("ETag", `"hash-fail"`)
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write(bundleBytes)
			case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "output":
				mu.Lock()
				uploadAttempts++
				mu.Unlock()
				w.WriteHeader(http.StatusInternalServerError)
				_, _ = w.Write([]byte("disk full"))
			case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "progress":
				var batch []engine.ProgressEvent
				_ = json.NewDecoder(r.Body).Decode(&batch)
				mu.Lock()
				received = append(received, batch...)
				mu.Unlock()
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte(`{"status":"ok"}`))
			}
		})

		client := NewClient("http://coordinator.local", "key")
		client.httpClient.Transport = handlerRoundTripper{handler: handler}
		cache := NewDataCache(t.TempDir())
		job := &jobs.Job{
			ID:        uuid.New(),
			RunConfig: json.RawMessage(`{"projection_date":"2026-01-01","projection_months":12}`),
		}
		executeJob(context.Background(), client, cache, scriptPath, job)

		mu.Lock()
		defer mu.Unlock()
		if uploadAttempts != 1+len(workerRetryBackoffs) {
			t.Fatalf("uploadAttempts = %d, want %d", uploadAttempts, 1+len(workerRetryBackoffs))
		}
		var failedEv *engine.ProgressEvent
		for i := range received {
			if received[i].Type == engine.EventRunCompleted {
				t.Fatalf("run_completed must NOT be sent when output upload fails")
			}
			if received[i].Type == engine.EventRunFailed {
				failedEv = &received[i]
			}
		}
		if failedEv == nil {
			t.Fatalf("expected run_failed when output upload fails, got %+v", received)
		}
		if !strings.Contains(failedEv.Error, "output upload failed") {
			t.Errorf("run_failed Error = %q, want mention of output upload failed", failedEv.Error)
		}
	})
}

func TestExecutor_PostProgressFailureRetainsEventsAndRetriesTerminalEvent(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}
	origBackoffs := workerRetryBackoffs
	workerRetryBackoffs = []time.Duration{time.Millisecond, time.Millisecond}
	defer func() { workerRetryBackoffs = origBackoffs }()

	scriptPath := filepath.Join(t.TempDir(), "fake-engine-progress.sh")
	script := `#!/bin/sh
printf '{"type":"run_started","run_id":"run-prog-retry","total_policies":1,"total_blocks":1}\n'
printf '{"type":"run_completed","run_id":"run-prog-retry","status":"completed","total_policies":1,"successful_policies":1}\n'
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	bundleBytes := buildMinimalBundle(t)
	var (
		mu               sync.Mutex
		progressAttempts int
		received         []engine.ProgressEvent
	)
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/api/internal/data-bundle":
			w.Header().Set("ETag", `"hash-prog"`)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(bundleBytes)
		case r.Method == http.MethodPost && filepath.Base(r.URL.Path) == "progress":
			mu.Lock()
			progressAttempts++
			attempt := progressAttempts
			mu.Unlock()
			if attempt == 1 {
				w.WriteHeader(http.StatusServiceUnavailable)
				_, _ = w.Write([]byte("coordinator restarting"))
				return
			}
			var batch []engine.ProgressEvent
			_ = json.NewDecoder(r.Body).Decode(&batch)
			mu.Lock()
			received = append(received, batch...)
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok"}`))
		default:
			w.WriteHeader(http.StatusOK)
		}
	})

	client := NewClient("http://coordinator.local", "key")
	client.httpClient.Transport = handlerRoundTripper{handler: handler}
	cache := NewDataCache(t.TempDir())
	job := &jobs.Job{
		ID:        uuid.New(),
		RunConfig: json.RawMessage(`{"projection_date":"2026-01-01","projection_months":12}`),
	}
	executeJob(context.Background(), client, cache, scriptPath, job)

	mu.Lock()
	defer mu.Unlock()
	if progressAttempts < 2 {
		t.Fatalf("expected at least 2 progress POST attempts, got %d", progressAttempts)
	}
	var sawStarted, sawCompleted bool
	for _, ev := range received {
		if ev.Type == engine.EventRunStarted {
			sawStarted = true
		}
		if ev.Type == engine.EventRunCompleted {
			sawCompleted = true
		}
	}
	if !sawStarted || !sawCompleted {
		t.Fatalf("expected both run_started and run_completed after transient POST failure, got %+v", received)
	}
}

func TestExecutor_PreservesPresenceExplicitFalseZeroAndU64SeedsInEngineConfig(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}

	capturedPath := filepath.Join(t.TempDir(), "captured_config.json")
	scriptPath := filepath.Join(t.TempDir(), "fake-engine-cfg.sh")
	script := `#!/bin/sh
cfg=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--config" ]; then
    cfg="$2"
    shift 2
  else
    shift
  fi
done
cp "$cfg" "` + capturedPath + `"
printf '{"type":"run_completed","elapsed_ms":1,"total_transactions":0,"failed_policies":0}\n'
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	bundleBytes := buildMinimalBundle(t)
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/api/internal/data-bundle":
			w.Header().Set("ETag", `"hash-cfg"`)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(bundleBytes)
		default:
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"status":"ok"}`))
		}
	})

	client := NewClient("http://coordinator.local", "key")
	client.httpClient.Transport = handlerRoundTripper{handler: handler}
	cache := NewDataCache(t.TempDir())
	job := &jobs.Job{
		ID: uuid.New(),
		RunConfig: json.RawMessage(`{
			"projection_date": "2026-01-01",
			"job_type": "scenario",
			"scenario_dir": "scenarios/airg",
			"max_scenarios": 12,
			"parallel": false,
			"use_gpu": false,
			"premium_factor": 0.0,
			"credit_spread_grading_months": 0,
			"full_mechanics_horizon_months": 0,
			"direction_change_detection": {"enabled": false},
			"tracestore": {"write_monthly_periods": false},
			"decrement_mode": {"mode": "discrete_stochastic", "seed": 0},
			"audit": {"sample_rate": 0.05, "sample_seed": 9007199254740993},
			"inner_loop": {"frequency": "annual", "monthly_until": 0, "stochastic": {"num_scenarios": 5, "seed": 18446744073709551615}}
		}`),
	}
	executeJob(context.Background(), client, cache, scriptPath, job)

	emitted, err := os.ReadFile(capturedPath)
	if err != nil {
		t.Fatalf("read captured config: %v", err)
	}
	body := string(emitted)
	for _, want := range []string{
		`"parallel": false`,
		`"use_gpu": false`,
		`"premium_factor": 0.0`,
		`"credit_spread_grading_months": 0`,
		`"full_mechanics_horizon_months": 0`,
		`"enabled": false`,
		`"write_monthly_periods": false`,
		`"seed": 0`,
		`"monthly_until": 0`,
		`"sample_seed": 9007199254740993`,
		`"seed": 18446744073709551615`,
	} {
		if !strings.Contains(body, want) {
			t.Errorf("worker config missing %q:\n%s", want, body)
		}
	}
	for _, absent := range []string{`"job_type"`, `"scenario_dir"`, `"max_scenarios"`, `"mortality_multiplier"`} {
		if strings.Contains(body, absent) {
			t.Errorf("worker config unexpectedly contains %q:\n%s", absent, body)
		}
	}
}
