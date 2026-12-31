package engine

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"testing"

	"github.com/google/uuid"
)

func repoRootForEngineTests(t *testing.T) string {
	t.Helper()
	_, thisFile, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("runtime.Caller failed")
	}
	return filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
}

func generateRealManifest(t *testing.T, bin string) (string, []byte) {
	t.Helper()
	root := repoRootForEngineTests(t)
	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "out")
	csvPath := filepath.Join(tmp, "term.csv")
	if err := os.WriteFile(csvPath, []byte("policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n101,TERM_20,35,M,NS,200000,450,2026-01-01\n"), 0o644); err != nil {
		t.Fatalf("write csv: %v", err)
	}
	months := 3
	cfg := RunConfig{
		ProjectionDate:   "2026-01-01",
		ContractFile:     csvPath,
		Products:         []string{"TERM_20"},
		ProjectionMonths: &months,
		AssetModel:       "simple",
		Tracestore:       DisabledServerTracestore(),
	}
	cfgPath := filepath.Join(tmp, "cfg.json")
	rawCfg, err := json.Marshal(&cfg)
	if err != nil {
		t.Fatalf("marshal cfg: %v", err)
	}
	if err := os.WriteFile(cfgPath, rawCfg, 0o644); err != nil {
		t.Fatalf("write cfg: %v", err)
	}
	cmd := exec.Command(bin, "run", "--config", cfgPath, "--data-dir", filepath.Join(root, "starter", "data"), "--output-dir", outDir, "--dry-run", "--write-monthly-json")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		t.Fatalf("rips-engine run failed: %v\nstderr:\n%s", err, stderr.String())
	}
	var runID, manifestPath string
	sc := bufio.NewScanner(&stdout)
	for sc.Scan() {
		var ev struct {
			Type         EventType `json:"type"`
			RunID        string    `json:"run_id"`
			ManifestPath string    `json:"manifest_path"`
		}
		if json.Unmarshal(sc.Bytes(), &ev) == nil && ev.Type == EventRunCompleted {
			runID = ev.RunID
			manifestPath = ev.ManifestPath
		}
	}
	if runID == "" || manifestPath == "" {
		t.Fatalf("run_completed missing run_id/manifest_path; stdout:\n%s", stdout.String())
	}
	raw, err := os.ReadFile(manifestPath)
	if err != nil {
		t.Fatalf("read generated manifest %q: %v", manifestPath, err)
	}
	return runID, raw
}

func withRunID(t *testing.T, base []byte, runID string) []byte {
	t.Helper()
	var doc map[string]any
	if err := json.Unmarshal(base, &doc); err != nil {
		t.Fatalf("unmarshal base manifest: %v", err)
	}
	doc["run_id"] = runID
	out, err := json.Marshal(doc)
	if err != nil {
		t.Fatalf("marshal manifest: %v", err)
	}
	return out
}

func mutateManifestJSON(t *testing.T, base []byte, runID string, mut func(map[string]any)) []byte {
	t.Helper()
	var doc map[string]any
	if err := json.Unmarshal(base, &doc); err != nil {
		t.Fatalf("unmarshal base manifest: %v", err)
	}
	doc["run_id"] = runID
	mut(doc)
	out, err := json.Marshal(doc)
	if err != nil {
		t.Fatalf("marshal manifest: %v", err)
	}
	return out
}

func TestControlCatalogVersionParity(t *testing.T) {
	root := repoRootForEngineTests(t)
	raw, err := os.ReadFile(filepath.Join(root, "actuarial-math", "src", "common", "controls.rs"))
	if err != nil {
		t.Fatalf("read controls.rs: %v", err)
	}
	m := regexp.MustCompile(`pub const CURRENT_CONTROL_CATALOG_VERSION:\s*&str\s*=\s*"([^"]+)"`).FindSubmatch(raw)
	if len(m) != 2 || string(m[1]) != CurrentControlCatalogVersion {
		t.Fatalf("Go CurrentControlCatalogVersion=%q vs Rust=%q", CurrentControlCatalogVersion, m)
	}
}

func testCatalog(ver, hash string) *ControlCatalog {
	return &ControlCatalog{
		CatalogVersion: ver,
		CatalogHash:    hash,
		Controls: []ControlDefinition{
			{ControlID: "QLT-01", Severity: ControlSeverityRequired},
			{ControlID: "QLT-02", Severity: ControlSeverityRequired},
			{ControlID: "ADV-01", Severity: ControlSeverityAdvisory},
		},
	}
}

func buildTestReport(cat *ControlCatalog, states map[string]string, disclosures []string) *ControlEvaluationReport {
	var evals []ControlEvaluation
	var passed, failed, warning, na, notEval, failedReq, notEvalReq int
	for _, def := range cat.Controls {
		st := states[def.ControlID]
		if st == "" {
			st = ControlStatePassed
		}
		evals = append(evals, ControlEvaluation{ControlID: def.ControlID, Severity: def.Severity, Outcome: ControlOutcome{State: st}})
		switch st {
		case ControlStatePassed:
			passed++
		case ControlStateFailed:
			failed++
			if def.Severity == ControlSeverityRequired {
				failedReq++
			}
		case ControlStateWarning:
			warning++
		case ControlStateNotApplicable:
			na++
		case ControlStateNotEvaluated:
			notEval++
			if def.Severity == ControlSeverityRequired {
				notEvalReq++
			}
		}
	}
	total := len(cat.Controls)
	app := total - na
	execApp := app - notEval
	execRatio := 0.0
	if app > 0 {
		execRatio = float64(execApp) / float64(app)
	}
	return &ControlEvaluationReport{
		CatalogVersion:      cat.CatalogVersion,
		CatalogHash:         cat.CatalogHash,
		Evaluations:         evals,
		AdvisoryDisclosures: disclosures,
		Summary: ControlSummaryMetrics{
			TotalDue: total, PassedCount: passed, FailedCount: failed, WarningCount: warning,
			NotApplicableCount: na, NotEvaluatedCount: notEval, FailedRequiredCount: failedReq,
			NotEvaluatedRequiredCount: notEvalReq, ApplicableCount: app, ExecutedApplicableCount: execApp,
			PassedOfTotalRatio: float64(passed) / float64(total), ExecutedOfApplicableRatio: execRatio,
		},
	}
}

func TestReadManifestAssurance_LocalRemoteAndErrorPaths(t *testing.T) {
	ctx := context.Background()
	bin, err := FindCompiledBinary(repoRootForEngineTests(t))
	if err != nil {
		t.Fatalf("find rips-engine: %v", err)
	}
	runID, baseManifest := generateRealManifest(t, bin)

	tmp := t.TempDir()
	runsDir := filepath.Join(tmp, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}
	outsideFile := filepath.Join(tmp, "secret.json")
	if err := os.WriteFile(outsideFile, baseManifest, 0o644); err != nil {
		t.Fatalf("write outside file: %v", err)
	}
	if err := os.WriteFile(filepath.Join(runsDir, runID+".json"), baseManifest, 0o644); err != nil {
		t.Fatalf("write valid manifest: %v", err)
	}

	ma, err := ReadManifestAssurance(ctx, bin, runsDir, "/var/tmp/rips-worker-99/runs/"+runID+".json", runID)
	if err != nil {
		t.Fatalf("expected success on remote-remapped valid manifest, got err: %v", err)
	}
	if ma.RunID != runID || ma.ResultQuality != ResultQualityCompleted || ma.PublicationStatus != PublicationEligible || ma.ControlReport == nil || ma.DiagnosticRollup == nil {
		t.Fatalf("unexpected assurance: %+v", ma)
	}
	if ma.CatalogVersion != CurrentControlCatalogVersion || ma.CatalogHash == "" || ma.CatalogVersion != ma.ControlReport.CatalogVersion || ma.CatalogHash != ma.ControlReport.CatalogHash {
		t.Fatalf("catalog identity mismatch: ver=%q hash=%q report=%+v", ma.CatalogVersion, ma.CatalogHash, ma.ControlReport)
	}
	if ma.PolicyCoverageComplete == nil || !*ma.PolicyCoverageComplete || ma.ScenarioCoverageComplete == nil || !*ma.ScenarioCoverageComplete {
		t.Fatalf("expected complete coverage flags on valid manifest: %+v", ma)
	}

	// Local and remote `_scenarios.json` emitted by run-scenarios / run-dirsa must map to `<runID>.json`.
	if ma, err := ReadManifestAssurance(ctx, bin, runsDir, filepath.Join(runsDir, runID+"_scenarios.json"), runID); err != nil || ma.ControlReport == nil {
		t.Fatalf("expected local _scenarios.json to map to canonical manifest, got ma=%+v err=%v", ma, err)
	}
	if ma, err := ReadManifestAssurance(ctx, bin, runsDir, "/var/tmp/rips-worker-99/runs/"+runID+"_scenarios.json", runID); err != nil || ma.ControlReport == nil {
		t.Fatalf("expected remote _scenarios.json to map to canonical manifest, got ma=%+v err=%v", ma, err)
	}
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, runsDir+string(os.PathSeparator)+".."+string(os.PathSeparator)+runID+"_scenarios.json", runID); err == nil {
		t.Fatal("expected error for traversal _scenarios.json path")
	}

	// Empty engineBinary / empty or invalid expectedRunID / traversal / missing / malformed / directory.
	if _, err := ReadManifestAssurance(ctx, "", runsDir, "", runID); err == nil {
		t.Fatal("expected error for empty engineBinary")
	}
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", ""); err == nil {
		t.Fatal("expected error for empty expectedRunID")
	}
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", "not-a-uuid"); err == nil {
		t.Fatal("expected error for non-UUID expectedRunID")
	}
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, filepath.Join(runsDir, "..", "secret.json"), runID); err == nil {
		t.Fatal("expected error for path traversal")
	}
	otherID := uuid.New().String()
	_ = os.WriteFile(filepath.Join(runsDir, otherID+".json"), baseManifest, 0o644)
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", otherID); err == nil {
		t.Fatal("expected error for swapped run_id")
	}
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", uuid.New().String()); err == nil {
		t.Fatal("expected error for missing manifest")
	}
	badID := uuid.New().String()
	_ = os.WriteFile(filepath.Join(runsDir, badID+".json"), []byte(`{not json`), 0o644)
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", badID); err == nil {
		t.Fatal("expected error for malformed JSON")
	}
	badRepID := uuid.New().String()
	_ = os.WriteFile(filepath.Join(runsDir, badRepID+".json"), mutateManifestJSON(t, baseManifest, badRepID, func(doc map[string]any) {
		doc["control_report"] = "oops"
	}), 0o644)
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", badRepID); err == nil {
		t.Fatal("expected error for malformed control_report")
	}
	badExcID := uuid.New().String()
	_ = os.WriteFile(filepath.Join(runsDir, badExcID+".json"), mutateManifestJSON(t, baseManifest, badExcID, func(doc map[string]any) {
		doc["research_exception"] = map[string]any{"actor": "a", "reason": "b", "scope": "all", "approved_at": "2026-12-01T00:00:00Z", "bogus": true}
	}), 0o644)
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", badExcID); err == nil {
		t.Fatal("expected error for unknown research_exception field")
	}
	dirID := uuid.New().String()
	_ = os.Mkdir(filepath.Join(runsDir, dirID+".json"), 0o755)
	if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", dirID); err == nil {
		t.Fatal("expected error for directory manifest path")
	}

	// Tampered real manifests rejected by canonical `rips-engine verify-manifest`.
	tamperCases := []struct {
		name string
		body func(t *testing.T, id string) []byte
	}{
		{
			name: "dup_pub_blocked_then_eligible",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				return []byte(strings.Replace(raw, "{", `{"publication_status":"blocked",`, 1))
			},
		},
		{
			name: "dup_pub_eligible_then_blocked",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				return []byte(raw[:len(raw)-1] + `,"publication_status":"blocked"}`)
			},
		},
		{
			name: "case_variant_pub_status",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				return []byte(strings.Replace(raw, "{", `{"Publication_Status":"blocked",`, 1))
			},
		},
		{
			name: "unicode_alias_dup_pub_status",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				raw = strings.Replace(raw, `"publication_status":"eligible"`, `"publication_`+"\u017f"+`tatus":"eligible"`, 1)
				return []byte(strings.Replace(raw, "{", `{"publication_status":"blocked",`, 1))
			},
		},
		{
			name: "unicode_alias_standalone_pub_status",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				replaced := strings.Replace(raw, `"publication_status":"eligible"`, `"publication_`+"\u017f"+`tatus":"eligible"`, 1)
				if replaced == raw {
					t.Fatal("failed to rewrite publication_status")
				}
				return []byte(replaced)
			},
		},
		{
			name: "dup_catalog_hash_in_control_report",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				replaced := strings.Replace(raw, `"catalog_hash":"`, `"catalog_hash":"bad","catalog_hash":"`, 1)
				if replaced == raw {
					t.Fatal("failed to inject duplicate catalog_hash")
				}
				return []byte(replaced)
			},
		},
		{
			name: "unicode_alias_catalog_hash_in_control_report",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				replaced := strings.Replace(raw, `"catalog_hash":"`, `"catalog_ha`+"\u017f"+`h":"`, 1)
				if replaced == raw {
					t.Fatal("failed to rewrite catalog_hash")
				}
				return []byte(replaced)
			},
		},
		{
			name: "dup_key_in_research_exception",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				return []byte(raw[:len(raw)-1] + `,"research_exception":{"actor":"a","actor":"b","reason":"r","scope":"all","approved_at":"2026-12-28T10:00:00Z"}}`)
			},
		},
		{
			name: "unicode_alias_reason_in_research_exception",
			body: func(t *testing.T, id string) []byte {
				raw := string(withRunID(t, baseManifest, id))
				return []byte(raw[:len(raw)-1] + `,"research_exception":{"actor":"a","rea` + "\u017f" + `on":"r","scope":"all","approved_at":"2026-12-28T10:00:00Z"}}`)
			},
		},
		{
			name: "scenario_coverage_retried_ids_string_instead_of_int",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					sc := doc["scenario_coverage"].(map[string]any)
					sc["total_attempts_received"] = 2
					sc["retry_count"] = 1
					sc["retried_ids"] = []string{"1"}
				})
			},
		},
		{
			name: "policy_coverage_retried_ids_int_instead_of_string",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					pc := doc["policy_coverage"].(map[string]any)
					run := pc["run"].(map[string]any)
					run["total_attempts_received"] = 2
					run["retry_count"] = 1
					run["retried_ids"] = []int{1}
				})
			},
		},
		{
			name: "missing_failed_required_count",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					rep := doc["control_report"].(map[string]any)
					delete(rep["summary"].(map[string]any), "failed_required_count")
				})
			},
		},
		{
			name: "null_failed_required_count",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					rep := doc["control_report"].(map[string]any)
					rep["summary"].(map[string]any)["failed_required_count"] = nil
				})
			},
		},
		{
			name: "null_summary",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					doc["control_report"].(map[string]any)["summary"] = nil
				})
			},
		},
		{
			name: "null_evaluations",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					doc["control_report"].(map[string]any)["evaluations"] = nil
				})
			},
		},
		{
			name: "null_diagnostic_rollup",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					doc["diagnostic_rollup"] = nil
				})
			},
		},
		{
			name: "subreport_control_summary_passed_count_mismatch",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					sum := doc["control_report"].(map[string]any)["summary"].(map[string]any)
					sum["passed_count"] = sum["passed_count"].(float64) + 1
				})
			},
		},
		{
			name: "subreport_population_verification_mismatch",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					pv, ok := doc["population_verification"].(map[string]any)
					if !ok {
						t.Fatal("generated manifest missing population_verification")
					}
					port := pv["portfolio"].(map[string]any)
					port["policy_month_count"] = 0
				})
			},
		},
		{
			name: "negative_failed_policies",
			body: func(t *testing.T, id string) []byte {
				return mutateManifestJSON(t, baseManifest, id, func(doc map[string]any) {
					doc["failed_policies"] = -1
				})
			},
		},
	}
	for _, tc := range tamperCases {
		t.Run(tc.name, func(t *testing.T) {
			id := uuid.New().String()
			p := filepath.Join(runsDir, id+".json")
			if err := os.WriteFile(p, tc.body(t, id), 0o644); err != nil {
				t.Fatalf("write tampered manifest: %v", err)
			}
			if _, err := ReadManifestAssurance(ctx, bin, runsDir, "", id); err == nil {
				t.Fatalf("expected verify-manifest error for %s", tc.name)
			}
		})
	}

	// Defense-in-depth on exit-0 verifier stdout anomalies.
	if runtime.GOOS != "windows" {
		fakeCases := []struct {
			name   string
			stdout string
		}{
			{"empty_stdout", ""},
			{"invalid_json", "{broken"},
			{"trailing_json", `{"ok":true} {"ok":true}`},
			{"ok_false_exit_zero", `{"ok":false,"reason":"contradiction"}`},
			{"wrong_run_id", `{"ok":true,"run_id":"` + uuid.New().String() + `","result_quality":"completed","publication_status":"eligible","control_report":{"catalog_version":"` + CurrentControlCatalogVersion + `","catalog_hash":"h","evaluations":[],"summary":{"total_due":0}}}`},
		}
		for _, fc := range fakeCases {
			t.Run("verifier_"+fc.name, func(t *testing.T) {
				fakeBin := filepath.Join(tmp, "fake-"+fc.name+".sh")
				script := "#!/bin/sh\nprintf '%s\\n' '" + fc.stdout + "'\nexit 0\n"
				if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
					t.Fatalf("write fake verifier: %v", err)
				}
				if _, err := ReadManifestAssurance(ctx, fakeBin, runsDir, "", runID); err == nil {
					t.Fatalf("expected error for fake verifier case %s", fc.name)
				}
			})
		}
	}
}

func TestVerifyCompletionAssurance_FailClosedMatrix(t *testing.T) {
	cat := testCatalog("2026.12.19", "hash-ok")
	runID := uuid.New().String()
	cleanRep := buildTestReport(cat, nil, nil)
	warnRep := buildTestReport(cat, map[string]string{"ADV-01": ControlStateWarning}, nil)
	failReqRep := buildTestReport(cat, map[string]string{"QLT-02": ControlStateFailed}, nil)
	validExc := &ResearchExceptionConfig{Actor: "actuary", Reason: "research", Scope: "QLT-02", ApprovedAt: "2026-12-28T10:00:00Z"}
	excJSON, _ := json.Marshal(validExc)
	cfgWithExc := json.RawMessage(`{"research_exception":` + string(excJSON) + `}`)

	baseIn := func(rq, ps string, rep *ControlEvaluationReport) AssuranceVerificationInput {
		return AssuranceVerificationInput{
			EventRunID: runID, ExpectedRunID: runID, EventResultQuality: rq, EventPublication: ps,
			FrozenCatalogVersion: cat.CatalogVersion, TrustedCatalog: cat,
			Manifest: &ManifestAssurance{
				RunID: runID, ResultQuality: rq, PublicationStatus: ps,
				CatalogVersion: rep.CatalogVersion, CatalogHash: rep.CatalogHash,
				ControlReport:    rep,
				DiagnosticRollup: &DiagnosticRollup{},
			},
		}
	}

	// Happy paths.
	if d := VerifyCompletionAssurance(baseIn(ResultQualityCompleted, PublicationEligible, cleanRep)); d.PublicationStatus != PublicationEligible || !d.AttachReport || d.Reason != "" {
		t.Fatalf("clean eligible failed: %+v", d)
	}
	chTxIn := baseIn(ResultQualityCompleted, PublicationEligible, cleanRep)
	zeroTx := int64(0)
	chTxIn.Manifest.TotalTransactions = &zeroTx
	chTxIn.EventTotalTransactions = 42
	if d := VerifyCompletionAssurance(chTxIn); d.PublicationStatus != PublicationEligible || !d.AttachReport || d.Reason != "" {
		t.Fatalf("post-manifest ClickHouse total_transactions failed: %+v", d)
	}
	if d := VerifyCompletionAssurance(baseIn(ResultQualityCompletedWithWarnings, PublicationEligibleWithDisclosures, warnRep)); d.PublicationStatus != PublicationEligibleWithDisclosures || !d.AttachReport {
		t.Fatalf("warning eligible_with_disclosures failed: %+v", d)
	}
	resIn := baseIn(ResultQualityIncomplete, PublicationResearchOnly, failReqRep)
	resIn.RunConfigRaw = cfgWithExc
	resIn.Manifest.ResearchException, resIn.Manifest.HasResearchException = validExc, true
	if d := VerifyCompletionAssurance(resIn); d.PublicationStatus != PublicationResearchOnly || !d.AttachReport || d.Reason == "" {
		t.Fatalf("valid research_only failed: %+v", d)
	}
	if d := VerifyCompletionAssurance(baseIn(ResultQualityIncomplete, PublicationBlocked, failReqRep)); d.PublicationStatus != PublicationBlocked || !d.AttachReport || d.Reason == "" {
		t.Fatalf("coherent blocked failed: %+v", d)
	}

	// Go control-plane fail-closed cases.
	cases := []struct {
		name         string
		mutate       func(*AssuranceVerificationInput)
		wantNoReport bool
		wantSubstr   string
	}{
		{"missing_trusted_catalog", func(i *AssuranceVerificationInput) { i.TrustedCatalog = nil }, true, "unavailable"},
		{"catalog_version_mismatch", func(i *AssuranceVerificationInput) { i.Manifest.ControlReport.CatalogVersion = "2026.12.1" }, true, "catalog_version"},
		{"catalog_hash_mismatch", func(i *AssuranceVerificationInput) { i.Manifest.ControlReport.CatalogHash = "wrong" }, true, "catalog_hash"},
		{"manifest_catalog_version_disagrees_report", func(i *AssuranceVerificationInput) { i.Manifest.CatalogVersion = "2026.12.1" }, true, "catalog_version"},
		{"manifest_catalog_hash_disagrees_report", func(i *AssuranceVerificationInput) { i.Manifest.CatalogHash = "other" }, true, "catalog_hash"},
		{"manifest_err", func(i *AssuranceVerificationInput) { i.ManifestErr = os.ErrNotExist }, true, "unreadable or invalid"},
		{"event_pub_disagrees_manifest", func(i *AssuranceVerificationInput) {
			i.Manifest.ResultQuality, i.Manifest.PublicationStatus = ResultQualityIncomplete, PublicationBlocked
			i.EventPublication = PublicationEligible
		}, true, "disagrees"},
		{"event_rq_disagrees_manifest", func(i *AssuranceVerificationInput) {
			i.EventResultQuality = ResultQualityIncomplete
		}, true, "disagrees"},
		{"started_run_id_mismatch", func(i *AssuranceVerificationInput) { i.ExpectedRunID = uuid.New().String() }, true, "disagrees"},
		{"research_exc_with_prod_eligible", func(i *AssuranceVerificationInput) {
			i.RunConfigRaw = cfgWithExc
			i.Manifest.ResearchException, i.Manifest.HasResearchException = validExc, true
		}, false, "contradicts active research_exception"},
		{"research_exc_missing_in_manifest", func(i *AssuranceVerificationInput) {
			i.RunConfigRaw = cfgWithExc
		}, true, "missing from manifest"},
		{"research_exc_absent_in_config", func(i *AssuranceVerificationInput) {
			i.Manifest.ResearchException, i.Manifest.HasResearchException = validExc, true
		}, true, "absent from job run_config"},
		{"research_exc_disagrees_config", func(i *AssuranceVerificationInput) {
			other := *validExc
			other.Reason = "different"
			i.RunConfigRaw = cfgWithExc
			i.Manifest.ResearchException, i.Manifest.HasResearchException = &other, true
		}, true, "disagrees with job run_config"},
		{"research_exc_bad_timestamp", func(i *AssuranceVerificationInput) {
			badExc := &ResearchExceptionConfig{Actor: "a", Reason: "r", Scope: "all", ApprovedAt: "not-a-date"}
			b, _ := json.Marshal(badExc)
			i.RunConfigRaw = json.RawMessage(`{"research_exception":` + string(b) + `}`)
			i.Manifest.ResearchException, i.Manifest.HasResearchException = badExc, true
		}, true, "approved_at"},
		{"dup_research_exception_in_run_config", func(i *AssuranceVerificationInput) {
			i.RunConfigRaw = json.RawMessage(`{"research_exception":` + string(excJSON) + `,"research_exception":` + string(excJSON) + `}`)
		}, true, "duplicate JSON key"},
		{"unicode_alias_research_exception_in_run_config", func(i *AssuranceVerificationInput) {
			i.RunConfigRaw = json.RawMessage(`{"re` + "\u017f" + `earch_exception":` + string(excJSON) + `}`)
		}, true, "non-canonical JSON key"},
		{"failed_policies_with_completed", func(i *AssuranceVerificationInput) { i.FailedPolicies = 1 }, true, "failed policies"},
		{"failed_policies_with_completed_with_warnings", func(i *AssuranceVerificationInput) {
			i.FailedPolicies = 1
			i.Manifest.ResultQuality, i.EventResultQuality = ResultQualityCompletedWithWarnings, ResultQualityCompletedWithWarnings
			i.Manifest.PublicationStatus, i.EventPublication = PublicationEligibleWithDisclosures, PublicationEligibleWithDisclosures
		}, true, "failed policies"},
		{"manifest_failed_policies_disagrees_event", func(i *AssuranceVerificationInput) {
			fp := 2
			i.Manifest.FailedPolicies = &fp
			i.FailedPolicies = 0
		}, true, "failed_policies"},
		{"unrecognized_enum", func(i *AssuranceVerificationInput) { i.Manifest.PublicationStatus = "totally_fine" }, true, "unrecognized"},
		{"manifest_status_failed", func(i *AssuranceVerificationInput) {
			i.Manifest.Status = "failed"
		}, true, "manifest status"},
		{"event_status_failed", func(i *AssuranceVerificationInput) {
			i.EventStatus = "failed"
		}, true, "completion event status"},
		{"unaccounted_event_total_policies", func(i *AssuranceVerificationInput) {
			i.EventTotalPolicies, i.EventSuccessfulPolicies, i.FailedPolicies = 10, 1, 0
		}, true, "event policy counts inconsistent"},
		{"event_successful_policies_disagrees_manifest", func(i *AssuranceVerificationInput) {
			tot, suc, fail := 1, 1, 0
			i.Manifest.TotalPolicies, i.Manifest.SuccessfulPolicies, i.Manifest.FailedPolicies = &tot, &suc, &fail
			i.EventTotalPolicies, i.EventSuccessfulPolicies, i.FailedPolicies = 1, 2, 0
		}, true, "event successful_policies"},
		{"event_total_policies_disagrees_manifest", func(i *AssuranceVerificationInput) {
			tot, suc, fail := 1, 1, 0
			i.Manifest.TotalPolicies, i.Manifest.SuccessfulPolicies, i.Manifest.FailedPolicies = &tot, &suc, &fail
			i.EventTotalPolicies, i.EventSuccessfulPolicies, i.FailedPolicies = 2, 2, 0
		}, true, "event total_policies"},
		{"event_blocks_processed_disagrees_manifest", func(i *AssuranceVerificationInput) {
			blks := 2
			i.Manifest.BlocksProcessed = &blks
			i.EventBlocksProcessed = 1
		}, true, "event blocks_processed"},
		{"event_total_transactions_disagrees_manifest", func(i *AssuranceVerificationInput) {
			tx := int64(10)
			i.Manifest.TotalTransactions = &tx
			i.EventTotalTransactions = 5
		}, true, "event total_transactions"},
		{"negative_event_successful_policies", func(i *AssuranceVerificationInput) {
			i.EventSuccessfulPolicies = -1
		}, true, "negative event successful_policies"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			freshClean := buildTestReport(cat, nil, nil)
			in := baseIn(ResultQualityCompleted, PublicationEligible, freshClean)
			tc.mutate(&in)
			d := VerifyCompletionAssurance(in)
			if d.PublicationStatus != PublicationBlocked {
				t.Fatalf("expected blocked, got %+v", d)
			}
			if tc.wantNoReport && d.AttachReport {
				t.Fatalf("expected AttachReport=false, got %+v", d)
			}
			if !strings.Contains(d.Reason, tc.wantSubstr) {
				t.Fatalf("reason %q missing %q", d.Reason, tc.wantSubstr)
			}
		})
	}
}
