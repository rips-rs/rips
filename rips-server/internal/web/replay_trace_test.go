package web

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

func repoRootForWebTests() string {
	_, thisFile, _, _ := runtime.Caller(0)
	return filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
}

func findRipsEngineForWebTests(t *testing.T) string {
	t.Helper()
	bin, err := engine.FindCompiledBinary(repoRootForWebTests())
	if err != nil {
		t.Fatalf("find rips-engine: %v", err)
	}
	return bin
}

// TestReplayTracePortal_EndToEndTriggerAndDrillThrough exercises #314:
// POST /runs/{id}/replay-trace invokes `rips-engine replay-trace` on an
// un-audited run, redirects 303 into `/runs/{id}/policy/{pid}/trace`,
// and renders month and field DAG drill-through pages cleanly from disk.
func TestReplayTracePortal_EndToEndTriggerAndDrillThrough(t *testing.T) {
	bin := findRipsEngineForWebTests(t)
	root := repoRootForWebTests()
	dataDir := filepath.Join(root, "starter", "data")
	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "out")

	csvPath := filepath.Join(tmp, "contracts.csv")
	csvBody := "policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n" +
		"101,ul_starter,35,M,NS,100000,2400,2026-01-01\n" +
		"102,ul_starter,36,F,NS,150000,3000,2026-01-01\n"
	if err := os.WriteFile(csvPath, []byte(csvBody), 0o644); err != nil {
		t.Fatalf("write contracts csv: %v", err)
	}
	cfgPath := filepath.Join(tmp, "cfg.json")
	cfgBody, _ := json.Marshal(map[string]any{
		"projection_date":   "2026-01-01",
		"contract_file":     csvPath,
		"projection_months": 3,
		"products":          []string{"ul_starter"},
		"inner_loop":        map[string]any{"frequency": "Annual", "bases": []string{"guaranteed_gpv"}},
	})
	if err := os.WriteFile(cfgPath, cfgBody, 0o644); err != nil {
		t.Fatalf("write cfg: %v", err)
	}

	out, err := exec.Command(
		bin, "run",
		"--config", cfgPath,
		"--data-dir", dataDir,
		"--output-dir", outDir,
		"--dry-run", "--write-monthly-json",
	).CombinedOutput()
	if err != nil {
		t.Fatalf("seed rips-engine run failed: %v\n%s", err, string(out))
	}
	var runID string
	for _, line := range strings.Split(string(out), "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		var ev map[string]any
		if json.Unmarshal([]byte(line), &ev) == nil && ev["type"] == "run_completed" {
			if s, ok := ev["run_id"].(string); ok {
				runID = s
			}
		}
	}
	if runID == "" {
		t.Fatalf("no run_completed run_id in stdout:\n%s", string(out))
	}

	router := NewRouter(RouterConfig{
		EngineBinary: bin,
		DataDir:      dataDir,
		OutputDir:    outDir,
	})

	// 1. Trigger POST /runs/{id}/replay-trace -> 303 redirect to policy trace page.
	form := url.Values{"policy_id": {"101"}}
	req := httptest.NewRequest(http.MethodPost, "/runs/"+runID+"/replay-trace", strings.NewReader(form.Encode()))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	rr := httptest.NewRecorder()
	router.ServeHTTP(rr, req)
	if rr.Code != http.StatusSeeOther {
		t.Fatalf("POST /replay-trace status=%d want 303 body=%s", rr.Code, rr.Body.String())
	}
	wantLoc := "/runs/" + runID + "/policy/101/trace"
	if got := rr.Header().Get("Location"); got != wantLoc {
		t.Fatalf("redirect Location=%q want %q", got, wantLoc)
	}

	// 2. Drill-through GET /trace, /policy/101/trace, /trace/1, and /field/eom_account_value.
	for _, path := range []string{
		"/runs/" + runID + "/trace",
		wantLoc,
		wantLoc + "/1",
		wantLoc + "/1/field/eom_account_value",
	} {
		greq := httptest.NewRequest(http.MethodGet, path, nil)
		grr := httptest.NewRecorder()
		router.ServeHTTP(grr, greq)
		if grr.Code != http.StatusOK {
			t.Fatalf("GET %s status=%d want 200 body=%s", path, grr.Code, grr.Body.String())
		}
	}
	fieldRec := httptest.NewRecorder()
	router.ServeHTTP(fieldRec, httptest.NewRequest(http.MethodGet, wantLoc+"/1/field/coi_charge", nil))
	if fieldRec.Code != http.StatusOK || !strings.Contains(fieldRec.Body.String(), wantLoc+"/1/field/") {
		t.Fatalf("expected HTTP 200 and clickable DAG link on coi_charge field page, status=%d body:\n%s", fieldRec.Code, fieldRec.Body.String())
	}

	// 3. Invalid policy_id -> 400; missing policy -> 404.
	for _, badPID := range []string{"", "../etc/passwd", "-bad"} {
		badForm := url.Values{"policy_id": {badPID}}
		breq := httptest.NewRequest(http.MethodPost, "/runs/"+runID+"/replay-trace", strings.NewReader(badForm.Encode()))
		breq.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		brr := httptest.NewRecorder()
		router.ServeHTTP(brr, breq)
		if brr.Code != http.StatusBadRequest {
			t.Fatalf("bad policy_id %q status=%d want 400", badPID, brr.Code)
		}
	}
	unkForm := url.Values{"policy_id": {"999999"}}
	ureq := httptest.NewRequest(http.MethodPost, "/runs/"+runID+"/replay-trace", strings.NewReader(unkForm.Encode()))
	ureq.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	urr := httptest.NewRecorder()
	router.ServeHTTP(urr, ureq)
	if urr.Code != http.StatusNotFound {
		t.Fatalf("unknown policy_id status=%d want 404 body=%s", urr.Code, urr.Body.String())
	}
}
