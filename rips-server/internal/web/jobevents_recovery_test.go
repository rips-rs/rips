package web

import (
	"bytes"
	"context"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

// fakeFlusher implements http.Flusher with a no-op Flush so we can
// invoke synthesizeTerminalEvents without a live HTTP connection.
type fakeFlusher struct{ buf *bytes.Buffer }

func (f *fakeFlusher) Flush() {}

func intPtr(v int) *int       { return &v }
func int64Ptr(v int64) *int64 { return &v }
func strPtr(s string) *string { return &s }
func uuidPtr(u uuid.UUID) *uuid.UUID {
	return &u
}

// Race-recovery: a fast run finishes before the SSE connection
// establishes, so the worker's terminal event was published to a
// (now empty) broker entry. synthesizeTerminalEvents reads the
// stored Job and emits the same shape of events the live path
// would have. Browser converges on the real status instead of
// staying stuck on "in progress".
func TestSynthesizeTerminalEvents(t *testing.T) {
	runID := uuid.New()

	cases := []struct {
		name        string
		job         *jobs.Job
		wantHandled bool
		mustContain []string // substrings expected in the SSE payload
		mustNotHave []string // strings that must NOT appear (avoids false matches)
	}{
		{
			name: "completed run emits run_completed + completed",
			job: &jobs.Job{
				Status:             jobs.StatusCompleted,
				RunID:              uuidPtr(runID),
				PoliciesTotal:      intPtr(10000),
				SuccessfulPolicies: intPtr(10000),
				FailedPolicies:     intPtr(0),
				BlocksTotal:        intPtr(252),
				TotalTransactions:  int64Ptr(19819),
				ElapsedMs:          int64Ptr(1873),
				ManifestPath:       strPtr("output/runs/abc.json"),
			},
			wantHandled: true,
			mustContain: []string{
				"event: run_completed",
				"event: completed",
				`"successful_policies":10000`,
				`"elapsed_ms":1873`,
				`"manifest_path":"output/runs/abc.json"`,
			},
		},
		{
			name: "failed run emits run_failed + failed with error message",
			job: &jobs.Job{
				Status:       jobs.StatusFailed,
				ErrorMessage: strPtr("ClickHouse: connection refused"),
			},
			wantHandled: true,
			mustContain: []string{
				"event: run_failed",
				"event: failed",
				`"error":"ClickHouse: connection refused"`,
			},
		},
		{
			name:        "cancelled run emits cancelled",
			job:         &jobs.Job{Status: jobs.StatusCancelled},
			wantHandled: true,
			mustContain: []string{"event: cancelled", `"status":"cancelled"`},
			mustNotHave: []string{"event: run_completed", "event: run_failed"},
		},
		{
			name:        "running run is left to the live event loop",
			job:         &jobs.Job{Status: jobs.StatusRunning},
			wantHandled: false,
		},
		{
			name:        "queued run is left to the live event loop",
			job:         &jobs.Job{Status: jobs.StatusQueued},
			wantHandled: false,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rec := httptest.NewRecorder()
			flusher := &fakeFlusher{buf: rec.Body}

			handled := synthesizeTerminalEvents(rec, flusher, tc.job)
			if handled != tc.wantHandled {
				t.Fatalf("synthesizeTerminalEvents handled=%v, want %v", handled, tc.wantHandled)
			}
			body := rec.Body.String()
			for _, s := range tc.mustContain {
				if !strings.Contains(body, s) {
					t.Errorf("payload missing %q\nfull body:\n%s", s, body)
				}
			}
			for _, s := range tc.mustNotHave {
				if strings.Contains(body, s) {
					t.Errorf("payload should not contain %q\nfull body:\n%s", s, body)
				}
			}
			if !tc.wantHandled && body != "" {
				t.Errorf("non-terminal job should write nothing, got: %q", body)
			}
		})
	}
}

type memPipeListener struct {
	conns  chan net.Conn
	closed chan struct{}
	once   sync.Once
}

func newMemPipeListener() *memPipeListener {
	return &memPipeListener{
		conns:  make(chan net.Conn),
		closed: make(chan struct{}),
	}
}

func (l *memPipeListener) Accept() (net.Conn, error) {
	select {
	case c := <-l.conns:
		return c, nil
	case <-l.closed:
		return nil, net.ErrClosed
	}
}

func (l *memPipeListener) Close() error {
	l.once.Do(func() { close(l.closed) })
	return nil
}

func (l *memPipeListener) Addr() net.Addr { return &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1), Port: 1} }

func (l *memPipeListener) DialContext(ctx context.Context, _, _ string) (net.Conn, error) {
	client, server := net.Pipe()
	select {
	case l.conns <- server:
		return client, nil
	case <-l.closed:
		_ = client.Close()
		_ = server.Close()
		return nil, net.ErrClosed
	case <-ctx.Done():
		_ = client.Close()
		_ = server.Close()
		return nil, ctx.Err()
	}
}

func canDialLoopback() bool {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return false
	}
	defer ln.Close()
	c, err := net.DialTimeout("tcp", ln.Addr().String(), 100*time.Millisecond)
	if err != nil {
		return false
	}
	_ = c.Close()
	return true
}

func startWriteTimeoutServer(handler http.Handler, writeTimeout time.Duration) (*httptest.Server, *http.Client) {
	if canDialLoopback() {
		ts := httptest.NewUnstartedServer(handler)
		ts.Config.WriteTimeout = writeTimeout
		ts.Start()
		return ts, ts.Client()
	}
	pl := newMemPipeListener()
	ts := &httptest.Server{
		Listener: pl,
		Config: &http.Server{
			Handler:      handler,
			WriteTimeout: writeTimeout,
		},
	}
	ts.Start()
	client := &http.Client{
		Transport: &http.Transport{
			DialContext: pl.DialContext,
		},
	}
	return ts, client
}

func TestJobEventsSurvivesServerWriteTimeout(t *testing.T) {
	broker := sse.NewBroker()
	errWriter, _ := newRecordedWriter()
	router := NewRouter(RouterConfig{
		Broker:      broker,
		ErrorWriter: errWriter,
	})

	// Sanity check: an ordinary streaming handler that does NOT clear the
	// write deadline fails to deliver late chunks under WriteTimeout=100ms.
	unprotected := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		flusher := w.(http.Flusher)
		w.WriteHeader(http.StatusOK)
		flusher.Flush()
		time.Sleep(250 * time.Millisecond)
		_, _ = w.Write([]byte("late\n"))
		flusher.Flush()
	})
	badTS, badClient := startWriteTimeoutServer(errorCaptureRecoverer(errWriter)(unprotected), 100*time.Millisecond)
	badResp, badErr := badClient.Get(badTS.URL + "/slow")
	if badErr == nil {
		lateBody, readErr := io.ReadAll(badResp.Body)
		_ = badResp.Body.Close()
		if readErr == nil && strings.Contains(string(lateBody), "late") {
			t.Fatalf("expected WriteTimeout=100ms to abort unprotected stream, got body=%q", string(lateBody))
		}
	}
	badTS.Close()

	ts, client := startWriteTimeoutServer(router, 100*time.Millisecond)
	defer ts.Close()

	jobID := uuid.New()
	respCh := make(chan *http.Response, 1)
	errCh := make(chan error, 1)

	go func() {
		resp, err := client.Get(ts.URL + "/api/jobs/" + jobID.String() + "/events")
		if err != nil {
			errCh <- err
			return
		}
		respCh <- resp
	}()

	var resp *http.Response
	select {
	case err := <-errCh:
		t.Fatalf("GET /api/jobs/{id}/events failed: %v", err)
	case resp = <-respCh:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for SSE response headers")
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		t.Fatalf("status = %d, want 200", resp.StatusCode)
	}

	// Wait well past the 100ms server WriteTimeout (> 350ms) before publishing.
	time.Sleep(400 * time.Millisecond)

	broker.Publish(jobID.String(), sse.NewEvent("progress", map[string]int{"blocks_completed": 5}))
	broker.PublishComplete(jobID.String(), sse.NewEvent("completed", map[string]string{"status": "completed"}))

	bodyBytes, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatalf("failed reading SSE stream past WriteTimeout: %v", err)
	}
	body := string(bodyBytes)
	if !strings.Contains(body, "event: completed") {
		t.Errorf("SSE stream missing terminal event after >350ms wait; body:\n%s", body)
	}
	if !strings.Contains(body, ": stream closed") {
		t.Errorf("SSE stream missing close marker; body:\n%s", body)
	}
}
