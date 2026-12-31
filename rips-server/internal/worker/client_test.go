package worker

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

func TestClient_RegisterHeartbeatAndFetchDataBundle(t *testing.T) {
	var gotRegisterMethod, gotHeartbeatMethod string
	var gotActiveJobs int
	const bundleHash = "abc123hash"
	const bundleBody = "fake-tar-gz-bytes"

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer secret-key" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		switch {
		case r.URL.Path == "/api/internal/workers/register":
			gotRegisterMethod = r.Method
			w.WriteHeader(http.StatusOK)
		case len(r.URL.Path) > len("/api/internal/workers/") && r.Method == http.MethodPut:
			gotHeartbeatMethod = r.Method
			var payload struct {
				ActiveJobs int `json:"active_jobs"`
			}
			_ = json.NewDecoder(r.Body).Decode(&payload)
			gotActiveJobs = payload.ActiveJobs
			w.WriteHeader(http.StatusOK)
		case r.URL.Path == "/api/internal/data-bundle":
			if r.Header.Get("If-None-Match") == `"`+bundleHash+`"` {
				w.WriteHeader(http.StatusNotModified)
				return
			}
			w.Header().Set("ETag", `"`+bundleHash+`"`)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(bundleBody))
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	client := NewClient(srv.URL, "secret-key")
	workerID := uuid.New()

	if err := client.Register(&jobs.Worker{ID: workerID, Name: "w1"}); err != nil {
		t.Fatalf("Register: %v", err)
	}
	if gotRegisterMethod != http.MethodPost {
		t.Errorf("Register method = %q, want POST", gotRegisterMethod)
	}

	if err := client.Heartbeat(workerID, 3); err != nil {
		t.Fatalf("Heartbeat: %v", err)
	}
	if gotHeartbeatMethod != http.MethodPut || gotActiveJobs != 3 {
		t.Errorf("Heartbeat method=%q active_jobs=%d, want PUT/3", gotHeartbeatMethod, gotActiveJobs)
	}

	// Fresh fetch -> 200 with ETag and body.
	res, err := client.FetchDataBundle("")
	if err != nil {
		t.Fatalf("FetchDataBundle(fresh): %v", err)
	}
	if !res.Changed || res.Hash != bundleHash || string(res.Data) != bundleBody {
		t.Fatalf("FetchDataBundle(fresh) = %+v, want changed=true hash=%q data=%q", res, bundleHash, bundleBody)
	}

	// Cached fetch -> 304 Not Modified.
	res304, err := client.FetchDataBundle(bundleHash)
	if err != nil {
		t.Fatalf("FetchDataBundle(304): %v", err)
	}
	if res304.Changed || res304.Hash != bundleHash || len(res304.Data) != 0 {
		t.Fatalf("FetchDataBundle(304) = %+v, want changed=false hash=%q data=nil", res304, bundleHash)
	}
}
