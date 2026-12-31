package web

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/go-chi/chi/v5"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/engine"
)

func repoRootFor629Acceptance() string {
	_, thisFile, _, _ := runtime.Caller(0)
	return filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
}

func findRipsEngineFor629(t *testing.T) string {
	t.Helper()
	bin, err := engine.FindCompiledBinary(repoRootFor629Acceptance())
	if err != nil {
		t.Fatalf("find rips-engine: %v", err)
	}
	return bin
}

func runCLILastJSON(t *testing.T, bin string, args ...string) (bool, map[string]any, string) {
	t.Helper()
	cmd := exec.Command(bin, args...)
	var outBuf, errBuf bytes.Buffer
	cmd.Stdout = &outBuf
	cmd.Stderr = &errBuf
	err := cmd.Run()
	ok := err == nil
	lines := strings.Split(strings.TrimSpace(outBuf.String()), "\n")
	last := ""
	for i := len(lines) - 1; i >= 0; i-- {
		if strings.TrimSpace(lines[i]) != "" {
			last = lines[i]
			break
		}
	}
	if last == "" {
		t.Fatalf("empty stdout for %v (ok=%v): stderr=%s", args, ok, errBuf.String())
	}
	var parsed map[string]any
	if uerr := json.Unmarshal([]byte(last), &parsed); uerr != nil {
		t.Fatalf("unmarshal last line %q: %v", last, uerr)
	}
	return ok, parsed, outBuf.String()
}

func copyDirForWeb(t *testing.T, src, dst string) {
	t.Helper()
	if err := os.MkdirAll(dst, 0o755); err != nil {
		t.Fatalf("mkdir %s: %v", dst, err)
	}
	entries, err := os.ReadDir(src)
	if err != nil {
		t.Fatalf("readdir %s: %v", src, err)
	}
	for _, e := range entries {
		sp := filepath.Join(src, e.Name())
		dp := filepath.Join(dst, e.Name())
		if e.IsDir() {
			copyDirForWeb(t, sp, dp)
		} else {
			b, err := os.ReadFile(sp)
			if err != nil {
				t.Fatalf("read %s: %v", sp, err)
			}
			if err := os.WriteFile(dp, b, 0o600); err != nil {
				t.Fatalf("write %s: %v", dp, err)
			}
		}
	}
}

// TestAcceptance629_EngineToPortalParity executes the complete #629 acceptance
// workflow against the real `rips-engine` binary and verifies end-to-end
// Rust -> `inspect` -> Go Audit Portal parity.
func TestAcceptance629_EngineToPortalParity(t *testing.T) {
	bin := findRipsEngineFor629(t)
	root := repoRootFor629Acceptance()
	fixture := t.TempDir()
	dataDir := filepath.Join(fixture, "data")
	copyDirForWeb(t, filepath.Join(root, "starter", "data"), dataDir)
	cfgDir := filepath.Join(fixture, "config")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatalf("mkdir config: %v", err)
	}
	pmBytes, err := os.ReadFile(filepath.Join(root, "starter", "config", "product_mappings.toml"))
	if err != nil {
		t.Fatalf("read starter product_mappings.toml: %v", err)
	}
	if err := os.WriteFile(filepath.Join(cfgDir, "product_mappings.toml"), pmBytes, 0o600); err != nil {
		t.Fatalf("write product_mappings.toml: %v", err)
	}
	// Short lapse table + bundle whose coverage (issue_age 99) misses the age-35 cohort -> ASM-02 refusal.
	if err := os.WriteFile(filepath.Join(dataDir, "tables", "lapse", "lapse_short.csv"), []byte("Issue_Age,Policy_Year,Rate\n99,1,5.0\n"), 0o600); err != nil {
		t.Fatalf("write lapse_short.csv: %v", err)
	}
	shortBundle := `
bundle_id = "short_lapse_bundle"
effective_start = "2025-01-01"
description = "Synthetic bundle with intentionally mismatched lapse table coverage."

[discount]
rate = 0.045

[inflation]
mode = "Flat"
rate = 0.0

[mortality]
table = "synth_mort"

[behavior.lapse.base]
table = "lapse_short"
`
	if err := os.WriteFile(filepath.Join(dataDir, "assumptions", "use-cases", "short_lapse_bundle.toml"), []byte(shortBundle), 0o600); err != nil {
		t.Fatalf("write short_lapse_bundle.toml: %v", err)
	}

	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "out")
	runsDir := filepath.Join(outDir, "runs")

	csvPath := filepath.Join(tmp, "contracts.csv")
	if err := os.WriteFile(csvPath, []byte("policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n301,TERM_20,35,M,NS,100000,450,2026-01-01\n"), 0o600); err != nil {
		t.Fatalf("write contracts csv: %v", err)
	}
	cfgPath := filepath.Join(tmp, "clean_cfg.json")
	cfgRaw, _ := json.Marshal(map[string]any{
		"projection_date":   "2026-01-01",
		"contract_file":     csvPath,
		"projection_months": 3,
		"products":          []string{"TERM_20"},
	})
	if err := os.WriteFile(cfgPath, cfgRaw, 0o600); err != nil {
		t.Fatalf("write cfg: %v", err)
	}

	// 1. Clean valuation + verify-run + export-assurance.
	cleanOK, cleanEvt, _ := runCLILastJSON(t, bin, "run", "--config", cfgPath, "--data-dir", dataDir, "--output-dir", outDir, "--dry-run", "--write-monthly-json")
	if !cleanOK {
		t.Fatalf("clean run failed: %v", cleanEvt)
	}
	cleanID, _ := cleanEvt["run_id"].(string)
	if cleanID == "" {
		t.Fatalf("missing clean run_id: %v", cleanEvt)
	}
	repOK, repJS, _ := runCLILastJSON(t, bin, "verify-run", "--run-id", cleanID, "--output-dir", outDir, "--verify-run-id", "62900000-0000-4000-8000-000000000010")
	if !repOK || repJS["outcome"] != "exact_reproduction" {
		t.Fatalf("verify-run failed: ok=%v js=%v", repOK, repJS)
	}
	audCleanID := "62900000-0000-4000-8000-000000000011"
	audCleanOK, audCleanJS, _ := runCLILastJSON(t, bin, "export-assurance", "--run-id", cleanID, "--output-dir", outDir, "--assurance-id", audCleanID)
	if !audCleanOK || audCleanJS["publication_status"] != "eligible" {
		t.Fatalf("clean export-assurance failed: ok=%v js=%v", audCleanOK, audCleanJS)
	}

	// 2. Unsupported assumption bundle fails preflight.
	unsupCfgPath := filepath.Join(tmp, "unsup_cfg.json")
	unsupRaw, _ := json.Marshal(map[string]any{
		"projection_date":              "2026-01-01",
		"contract_file":                csvPath,
		"projection_months":            3,
		"products":                     []string{"TERM_20"},
		"outer_loop_assumption_bundle": "short_lapse_bundle",
	})
	if err := os.WriteFile(unsupCfgPath, unsupRaw, 0o600); err != nil {
		t.Fatalf("write unsup cfg: %v", err)
	}
	unsupCmd := exec.Command(bin, "run", "--config", unsupCfgPath, "--data-dir", dataDir, "--output-dir", outDir, "--dry-run")
	unsupBytes, _ := unsupCmd.Output()
	if unsupCmd.ProcessState.ExitCode() != 1 || !strings.Contains(string(unsupBytes), "assumption coverage gap (ASM-02)") {
		t.Fatalf("expected ASM-02 preflight refusal exit=1, code=%d out=%s", unsupCmd.ProcessState.ExitCode(), string(unsupBytes))
	}

	// 3. Duplicate AIRG scenario ID fails preflight.
	dupDir := filepath.Join(tmp, "dup_airg")
	if err := os.MkdirAll(dupDir, 0o755); err != nil {
		t.Fatalf("mkdir dup_airg: %v", err)
	}
	dupCSV := []byte("Scenario,Period1,Period2,Period3,Period4\n1,0.04,0.04,0.04,0.04\n1,0.05,0.05,0.05,0.05\n")
	if err := os.WriteFile(filepath.Join(dupDir, "UST_3m.csv"), dupCSV, 0o600); err != nil {
		t.Fatalf("write UST_3m: %v", err)
	}
	if err := os.WriteFile(filepath.Join(dupDir, "UST_10y.csv"), dupCSV, 0o600); err != nil {
		t.Fatalf("write UST_10y: %v", err)
	}
	dupOut, _ := exec.Command(bin, "run-scenarios", "--config", cfgPath, "--scenario-dir", dupDir, "--data-dir", dataDir, "--output-dir", outDir).CombinedOutput()
	if !strings.Contains(string(dupOut), "Duplicate scenario ID '1'") {
		t.Fatalf("expected duplicate scenario ID refusal, got: %s", string(dupOut))
	}

	// 4. Clone clean manifest JSON into blocked failRunID with RSV-02 missing-reserve exception.
	failRunID := "62900000-0000-4000-8000-000000000001"
	cleanBytes, err := os.ReadFile(filepath.Join(runsDir, cleanID+".json"))
	if err != nil {
		t.Fatalf("read clean manifest: %v", err)
	}
	var failMan map[string]any
	if err := json.Unmarshal(cleanBytes, &failMan); err != nil {
		t.Fatalf("unmarshal clean manifest: %v", err)
	}
	failMan["run_id"] = failRunID
	failMan["result_quality"] = "incomplete"
	failMan["publication_status"] = "blocked"
	delete(failMan, "replay_provenance")

	ctrlReport := failMan["control_report"].(map[string]any)
	evals := ctrlReport["evaluations"].([]any)
	failedReq := 0
	for _, item := range evals {
		ev := item.(map[string]any)
		if ev["control_id"] == "RSV-02" || ev["control_id"] == "CTL-03" {
			ev["outcome"] = map[string]any{
				"state":  "failed",
				"reason": "policy 301 missing statutory reserve in month 3",
			}
			failedReq++
		}
	}
	ctrlSummary := ctrlReport["summary"].(map[string]any)
	ctrlSummary["passed_count"] = int(ctrlSummary["passed_count"].(float64)) - failedReq
	ctrlSummary["failed_count"] = int(ctrlSummary["failed_count"].(float64)) + failedReq
	ctrlSummary["failed_required_count"] = int(ctrlSummary["failed_required_count"].(float64)) + failedReq

	rsvCov := failMan["reserve_coverage_verification"].(map[string]any)
	rsvCov["produced_observations_checked"] = int(rsvCov["expected_units_checked"].(float64)) - 1
	rsvCov["total_exception_count"] = 1
	rsvCov["rsv02_passed"] = false
	rsvCov["rsv03_passed"] = false
	rsvCov["exceptions"] = []any{map[string]any{
		"scenario_id": 0,
		"block_id":    "UL_STD",
		"month":       3,
		"policy_id":   "301",
		"basis":       "statutory",
		"kind":        "missing_policy_reserve",
		"expected":    9250.0,
		"actual":      0.0,
		"abs_diff":    9250.0,
		"reason":      "missing policy 301 statutory reserve in month 3",
	}}
	failRaw, _ := json.MarshalIndent(failMan, "", "  ")
	if err := os.WriteFile(filepath.Join(runsDir, failRunID+".json"), failRaw, 0o600); err != nil {
		t.Fatalf("write fail manifest: %v", err)
	}

	failAudOK, failAudJS, _ := runCLILastJSON(
		t, bin, "export-assurance",
		"--run-id", failRunID,
		"--output-dir", outDir,
		"--assurance-id", "62900000-0000-4000-8000-000000000012",
		"--filter-control", "RSV-02",
		"--filter-contract", "301",
		"--filter-basis", "statutory",
		"--filter-period", "3",
	)
	if failAudOK || failAudJS["publication_status"] != "blocked" || int(failAudJS["filtered_exception_count"].(float64)) != 1 {
		t.Fatalf("expected blocked filtered export, got ok=%v js=%v", failAudOK, failAudJS)
	}

	// 5. Corrected clean rerun + corrective link without mutating failRunID.
	corrOK, corrEvt, _ := runCLILastJSON(t, bin, "run", "--config", cfgPath, "--data-dir", dataDir, "--output-dir", outDir, "--dry-run", "--write-monthly-json")
	if !corrOK {
		t.Fatalf("corrected run failed: %v", corrEvt)
	}
	correctedID := corrEvt["run_id"].(string)
	corrAudID := "62900000-0000-4000-8000-000000000002"
	rationale := "restored missing policy 301 statutory reserve and reran"
	linkOK, linkJS, _ := runCLILastJSON(
		t, bin, "export-assurance",
		"--run-id", correctedID,
		"--output-dir", outDir,
		"--assurance-id", corrAudID,
		"--link-original-run-id", failRunID,
		"--rationale", rationale,
	)
	if !linkOK || linkJS["publication_status"] != "eligible" || int(linkJS["corrective_links_count"].(float64)) != 1 {
		t.Fatalf("corrective link failed: ok=%v js=%v", linkOK, linkJS)
	}

	// 6. Independently reviewed benchmark & release report (`verify-operations`).
	opsOK, opsJS, _ := runCLILastJSON(
		t, bin, "verify-operations",
		"--ops-id", "ops-629-release",
		"--output-dir", outDir,
		"--worker-counts", "1,4",
		"--sample-size", "4",
		"--release-id", "rel-2026.12-final",
		"--reviewer-role", "independent_model_validation",
		"--reviewer-actor", "validator@carrier.example",
		"--release-disposition", "approved",
		"--release-rationale", "independent review of 61-control valuation assurance and production benchmarks",
	)
	if !opsOK || opsJS["publication_status"] != "eligible" || opsJS["worker_selection_invariant"] != true {
		t.Fatalf("verify-operations failed: ok=%v js=%v", opsOK, opsJS)
	}

	// 7. Real `inspect` deserializes into Go catalog.Catalog with zero sidecar warnings & digest parity.
	inspBytes, err := exec.Command(bin, "inspect", "--data-dir", dataDir, "--output-dir", outDir).Output()
	if err != nil {
		t.Fatalf("inspect failed: %v", err)
	}
	var cat catalog.InspectCatalog
	if err := json.Unmarshal(inspBytes, &cat); err != nil {
		t.Fatalf("unmarshal inspect catalog: %v", err)
	}
	for _, w := range cat.Warnings {
		if strings.Contains(w, "_assurance") || strings.Contains(w, "_operations") {
			t.Fatalf("unexpected sidecar warning from inspect: %s", w)
		}
	}
	foundOps := false
	for _, r := range cat.Runs {
		if r.RunID == "ops-629-release" && r.OperationsGovernance != nil {
			foundOps = true
			if r.OperationsGovernance.ReportDigest != opsJS["report_digest"] || !r.OperationsGovernance.WorkerSelectionInvariant {
				t.Fatalf("inspect ops mismatch: %+v vs %v", r.OperationsGovernance, opsJS["report_digest"])
			}
		}
	}
	if !foundOps {
		t.Fatalf("inspect missing ops-629-release OperationsGovernance")
	}

	// 8. Go Audit Portal HTTP handlers render filtered blocked evidence, Trace action, and matching JSON digest.
	p := &pageHandlers{outputDir: outDir}
	r := chi.NewRouter()
	r.Get("/runs/{id}/assurance", p.runAssurance)
	r.Get("/runs/{id}/assurance.json", p.runAssuranceJSON)

	htmlRec := httptest.NewRecorder()
	r.ServeHTTP(htmlRec, httptest.NewRequest(http.MethodGet, "/runs/"+failRunID+"/assurance?control=RSV-02&contract=301&basis=statutory&period=3", nil))
	if htmlRec.Code != http.StatusOK {
		t.Fatalf("portal HTML status=%d body=%s", htmlRec.Code, htmlRec.Body.String())
	}
	htmlBody := htmlRec.Body.String()
	for _, want := range []string{"blocked", "2026.12.19", "301", "Trace 301", correctedID, rationale} {
		if !strings.Contains(htmlBody, want) {
			t.Errorf("portal HTML missing %q", want)
		}
	}

	jsonRec := httptest.NewRecorder()
	r.ServeHTTP(jsonRec, httptest.NewRequest(http.MethodGet, "/runs/"+failRunID+"/assurance.json", nil))
	if jsonRec.Code != http.StatusOK {
		t.Fatalf("portal assurance.json status=%d", jsonRec.Code)
	}
	var portalFail catalog.AssuranceEvidenceSummary
	if err := json.Unmarshal(jsonRec.Body.Bytes(), &portalFail); err != nil {
		t.Fatalf("unmarshal portal fail json: %v", err)
	}
	if portalFail.SummaryDigest != failAudJS["summary_digest"] ||
		portalFail.ManifestSha256 != failAudJS["manifest_sha256"] ||
		portalFail.CatalogVersion != "2026.12.19" ||
		portalFail.PublicationStatus != "blocked" ||
		portalFail.ChecksCount != 61 {
		t.Fatalf("portal vs engine mismatch: portal=%+v engine=%v", portalFail, failAudJS)
	}

	cleanJSONRec := httptest.NewRecorder()
	r.ServeHTTP(cleanJSONRec, httptest.NewRequest(http.MethodGet, "/runs/"+cleanID+"/assurance.json", nil))
	if cleanJSONRec.Code != http.StatusOK {
		t.Fatalf("portal clean assurance.json status=%d", cleanJSONRec.Code)
	}
	var portalClean catalog.AssuranceEvidenceSummary
	if err := json.Unmarshal(cleanJSONRec.Body.Bytes(), &portalClean); err != nil {
		t.Fatalf("unmarshal portal clean json: %v", err)
	}
	if portalClean.SummaryDigest != audCleanJS["summary_digest"] ||
		portalClean.PublicationStatus != "eligible" ||
		portalClean.ChecksCount != 61 {
		t.Fatalf("portal clean mismatch: portal=%+v engine=%v", portalClean, audCleanJS)
	}
}
