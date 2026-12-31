package worker

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

type handlerRoundTripper struct {
	handler http.Handler
}

func (rt handlerRoundTripper) RoundTrip(req *http.Request) (*http.Response, error) {
	rec := httptest.NewRecorder()
	rt.handler.ServeHTTP(rec, req)
	return rec.Result(), nil
}

func TestClientClaimJob_HTTP200And204AndAuth(t *testing.T) {
	ctx := context.Background()
	workerID := uuid.New()
	expectedJobID := uuid.New()

	var callCount atomic.Int32
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost || r.URL.Path != "/api/internal/jobs/claim" {
			t.Errorf("unexpected request %s %s", r.Method, r.URL.Path)
			w.WriteHeader(http.StatusNotFound)
			return
		}
		if r.Header.Get("Authorization") != "Bearer test-api-key" {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		var body struct {
			WorkerID uuid.UUID `json:"worker_id"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.WorkerID != workerID {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		if callCount.Add(1) == 1 {
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(&jobs.Job{
				ID:     expectedJobID,
				Status: jobs.StatusRunning,
			})
			return
		}
		w.WriteHeader(http.StatusNoContent)
	})

	client := NewClient("http://coordinator.local", "test-api-key")
	client.httpClient.Transport = handlerRoundTripper{handler: handler}

	claimed, err := client.ClaimJob(ctx, workerID)
	if err != nil {
		t.Fatalf("first ClaimJob: %v", err)
	}
	if claimed == nil || claimed.ID != expectedJobID {
		t.Fatalf("first ClaimJob = %v, want %s", claimed, expectedJobID)
	}

	none, err := client.ClaimJob(ctx, workerID)
	if err != nil {
		t.Fatalf("second ClaimJob (204): %v", err)
	}
	if none != nil {
		t.Fatalf("expected nil job on 204 No Content, got %+v", none)
	}

	unauthClient := NewClient("http://coordinator.local", "wrong-key")
	unauthClient.httpClient.Transport = handlerRoundTripper{handler: handler}
	if _, err := unauthClient.ClaimJob(ctx, workerID); err == nil {
		t.Fatal("expected error on 401 Unauthorized")
	}
}

func TestAgentTryClaimJobs_RespectsLocalMode204Rejection(t *testing.T) {
	ctx := context.Background()
	var claims int32
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		atomic.AddInt32(&claims, 1)
		// Coordinator in local mode returns 204 No Content.
		w.WriteHeader(http.StatusNoContent)
	})

	agent := NewAgent(&Config{
		WorkerName: "remote-1",
		Capacity:   2,
		ServerURL:  "http://coordinator.local",
		CacheDir:   t.TempDir(),
	}, nil)
	agent.client.httpClient.Transport = handlerRoundTripper{handler: handler}

	agent.tryClaimJobs(ctx)
	if got := atomic.LoadInt32(&claims); got != 1 {
		t.Fatalf("expected 1 HTTP claim attempt before stopping on 204, got %d", got)
	}
	if got := agent.activeJobs.Load(); got != 0 {
		t.Fatalf("expected 0 active jobs in local mode, got %d", got)
	}
}

type fakeListenConn struct {
	mu               sync.Mutex
	listenCalls      int
	closedAndRelease int
	released         int
	waitFn           func(ctx context.Context) error
}

func (f *fakeListenConn) ExecListen(_ context.Context) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.listenCalls++
	return nil
}

func (f *fakeListenConn) WaitForNotification(ctx context.Context) error {
	return f.waitFn(ctx)
}

func (f *fakeListenConn) Release() {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.released++
}

func (f *fakeListenConn) CloseAndRelease() {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.closedAndRelease++
}

func TestAgentListenLoop_ReconnectsAfterConnectionDrop(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	var conn1Notified atomic.Bool
	conn1 := &fakeListenConn{
		waitFn: func(_ context.Context) error {
			if !conn1Notified.Swap(true) {
				return nil // first notification succeeds
			}
			return errors.New("broken TCP pipe")
		},
	}

	conn2Delivered := make(chan struct{})
	var conn2Once sync.Once
	conn2 := &fakeListenConn{
		waitFn: func(ctx context.Context) error {
			var delivered bool
			conn2Once.Do(func() {
				delivered = true
				close(conn2Delivered)
			})
			if delivered {
				return nil
			}
			<-ctx.Done()
			return ctx.Err()
		},
	}

	var acquires atomic.Int32
	agent := &Agent{
		cfg:              &Config{WorkerName: "listen-test"},
		listenRetryDelay: 5 * time.Millisecond,
		acquireListen: func(_ context.Context) (listenConn, error) {
			n := acquires.Add(1)
			if n == 1 {
				return conn1, nil
			}
			return conn2, nil
		},
	}

	notifyCh := make(chan struct{}, 8)
	done := make(chan struct{})
	go func() {
		defer close(done)
		agent.listenLoop(ctx, notifyCh)
	}()

	select {
	case <-conn2Delivered:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for listenLoop to reconnect and receive on conn2")
	}

	cancel()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("listenLoop did not exit on ctx cancel")
	}

	if got := acquires.Load(); got != 2 {
		t.Fatalf("expected 2 pool.Acquire calls, got %d", got)
	}
	conn1.mu.Lock()
	c1Listen, c1Closed := conn1.listenCalls, conn1.closedAndRelease
	conn1.mu.Unlock()
	if c1Listen != 1 || c1Closed != 1 {
		t.Fatalf("conn1 listen=%d closedAndRelease=%d, want 1 and 1", c1Listen, c1Closed)
	}
	conn2.mu.Lock()
	c2Listen := conn2.listenCalls
	conn2.mu.Unlock()
	if c2Listen != 1 {
		t.Fatalf("conn2 listen=%d, want 1", c2Listen)
	}
	if len(notifyCh) == 0 {
		t.Fatal("expected notifications delivered to notifyCh")
	}
}
