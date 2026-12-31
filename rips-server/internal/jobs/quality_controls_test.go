package jobs

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
	"github.com/rips-rs/rips/rips-server/internal/sse"
)

type spyLedgerAggregator struct {
	mu     sync.Mutex
	runIDs []uuid.UUID
}

func (s *spyLedgerAggregator) AggregateRun(_ context.Context, runID uuid.UUID, _, _, _ string) (string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.runIDs = append(s.runIDs, runID)
	return ledger.AggregationCompleted, nil
}

func (s *spyLedgerAggregator) callCount() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.runIDs)
}

func derefStr(p *string) string {
	if p == nil {
		return ""
	}
	return *p
}

func makeTestCatalog(ver, hash string) *engine.ControlCatalog {
	return &engine.ControlCatalog{
		CatalogVersion: ver,
		CatalogHash:    hash,
		Controls: []engine.ControlDefinition{
			{ControlID: "QLT-01", Severity: engine.ControlSeverityRequired},
			{ControlID: "QLT-02", Severity: engine.ControlSeverityRequired},
			{ControlID: "ADV-01", Severity: engine.ControlSeverityAdvisory},
		},
	}
}

func buildSyntheticAssurance(runID string, cat *engine.ControlCatalog, rq, ps string, states map[string]string, exc *engine.ResearchExceptionConfig, rollup string) *engine.ManifestAssurance {
	var evals []engine.ControlEvaluation
	var passed, failed, warning, na, notEval, failedReq, notEvalReq int
	for _, def := range cat.Controls {
		st := states[def.ControlID]
		if st == "" {
			st = engine.ControlStatePassed
		}
		evals = append(evals, engine.ControlEvaluation{ControlID: def.ControlID, Severity: def.Severity, Outcome: engine.ControlOutcome{State: st}})
		switch st {
		case engine.ControlStatePassed:
			passed++
		case engine.ControlStateFailed:
			failed++
			if def.Severity == engine.ControlSeverityRequired {
				failedReq++
			}
		case engine.ControlStateWarning:
			warning++
		case engine.ControlStateNotApplicable:
			na++
		case engine.ControlStateNotEvaluated:
			notEval++
			if def.Severity == engine.ControlSeverityRequired {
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
	rep := &engine.ControlEvaluationReport{
		CatalogVersion: cat.CatalogVersion, CatalogHash: cat.CatalogHash, Evaluations: evals,
		Summary: engine.ControlSummaryMetrics{
			TotalDue: total, PassedCount: passed, FailedCount: failed, WarningCount: warning,
			NotApplicableCount: na, NotEvaluatedCount: notEval, FailedRequiredCount: failedReq,
			NotEvaluatedRequiredCount: notEvalReq, ApplicableCount: app, ExecutedApplicableCount: execApp,
			PassedOfTotalRatio: float64(passed) / float64(total), ExecutedOfApplicableRatio: execRatio,
		},
	}
	repRaw, _ := json.Marshal(rep)
	roll := &engine.DiagnosticRollup{}
	rollRaw := json.RawMessage(`{}`)
	if rollup != "" {
		_ = json.Unmarshal([]byte(rollup), roll)
		rollRaw = json.RawMessage(rollup)
	}
	return &engine.ManifestAssurance{
		RunID:                runID,
		ResultQuality:        rq,
		PublicationStatus:    ps,
		CatalogVersion:       cat.CatalogVersion,
		CatalogHash:          cat.CatalogHash,
		ControlReport:        rep,
		ControlReportRaw:     repRaw,
		DiagnosticRollup:     roll,
		DiagnosticRollupRaw:  rollRaw,
		ResearchException:    exc,
		HasResearchException: exc != nil,
	}
}

func generateRealBaselineManifest(t *testing.T, bin string) ([]byte, string, int, int, int) {
	t.Helper()
	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "out")
	csvPath := filepath.Join(tmp, "term.csv")
	if err := os.WriteFile(csvPath, []byte("policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n101,TERM_20,35,M,NS,200000,450,2026-01-01\n"), 0o644); err != nil {
		t.Fatalf("write csv: %v", err)
	}
	months := 3
	cfg := engine.RunConfig{
		ProjectionDate:   "2026-01-01",
		ContractFile:     csvPath,
		Products:         []string{"TERM_20"},
		ProjectionMonths: &months,
		AssetModel:       "simple",
		Tracestore:       engine.DisabledServerTracestore(),
	}
	rawCfg, err := json.Marshal(&cfg)
	if err != nil {
		t.Fatalf("marshal cfg: %v", err)
	}
	cfgPath := filepath.Join(tmp, "cfg.json")
	if err := os.WriteFile(cfgPath, rawCfg, 0o644); err != nil {
		t.Fatalf("write cfg: %v", err)
	}
	cmd := exec.Command(bin, "run", "--config", cfgPath, "--data-dir", filepath.Join(workspaceRoot(), "starter", "data"), "--output-dir", outDir, "--dry-run", "--write-monthly-json")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		t.Fatalf("rips-engine run failed: %v\nstderr:\n%s", err, stderr.String())
	}
	var manifestPath, runID string
	var totalPol, succPol, blocks int
	sc := bufio.NewScanner(&stdout)
	for sc.Scan() {
		var ev engine.ProgressEvent
		if json.Unmarshal(sc.Bytes(), &ev) == nil && ev.Type == engine.EventRunCompleted {
			manifestPath = ev.ManifestPath
			runID = ev.RunID
			totalPol = ev.TotalPolicies
			succPol = ev.SuccessfulPolicies
			blocks = ev.BlocksProcessed
		}
	}
	if manifestPath == "" || runID == "" {
		t.Fatalf("run_completed missing manifest_path/run_id; stdout:\n%s", stdout.String())
	}
	raw, err := os.ReadFile(manifestPath)
	if err != nil {
		t.Fatalf("read manifest %q: %v", manifestPath, err)
	}
	return raw, runID, totalPol, succPol, blocks
}

func cloneManifestWithRunID(t *testing.T, base []byte, runID string, mut func(map[string]any)) []byte {
	t.Helper()
	var doc map[string]any
	if err := json.Unmarshal(base, &doc); err != nil {
		t.Fatalf("unmarshal base manifest: %v", err)
	}
	doc["run_id"] = runID
	if mut != nil {
		mut(doc)
	}
	out, err := json.Marshal(doc)
	if err != nil {
		t.Fatalf("marshal manifest: %v", err)
	}
	return out
}

func TestCatalogFreezeAndRetryImmutability_REQ502(t *testing.T) {
	ctx := context.Background()
	catV1 := makeTestCatalog("2026.12.1", "hash-v1")
	catV2 := makeTestCatalog("2026.12.2", "hash-v2")

	store := newMemJobStore()
	mgr := NewManager(nil, nil, 0, nil, true)
	mgr.store = store
	mgr.SetControlCatalog(catV1)
	byRun := map[string]*engine.ManifestAssurance{}
	mgr.verifyManifestFn = func(_ context.Context, _, _, expectedRunID string) (*engine.ManifestAssurance, error) {
		if ma, ok := byRun[expectedRunID]; ok {
			return ma, nil
		}
		return nil, os.ErrNotExist
	}

	req1 := &CreateJobRequest{RunName: "q4-val-v1", Owner: "actuary@example.com", ProjectionDate: "2026-01-01", ContractFile: "c.csv"}
	job1, err := mgr.Enqueue(ctx, req1)
	if err != nil || derefStr(job1.ControlCatalogVersion) != "2026.12.1" {
		t.Fatalf("Enqueue(job1): err=%v ver=%q", err, derefStr(job1.ControlCatalogVersion))
	}

	run1ID := uuid.New().String()
	byRun[run1ID] = buildSyntheticAssurance(run1ID, catV1, engine.ResultQualityIncomplete, engine.PublicationBlocked, map[string]string{"QLT-02": engine.ControlStateFailed}, nil, `{"warning_count":0,"error_count":2,"critical_count":0}`)
	_, _ = store.markJobRunning(ctx, job1.ID)
	job1Running, _ := store.GetJob(ctx, job1.ID)
	_, _ = mgr.finalizeCompletion(ctx, job1.ID, nil, job1Running.ActiveAttemptID, "", &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: run1ID, SuccessfulPolicies: 0, FailedPolicies: 1,
		ResultQuality: engine.ResultQualityIncomplete, PublicationStatus: engine.PublicationBlocked,
	})

	// Upgrade active catalog to v2 ("2026.12.2"); re-claim Job 1 as a new execution attempt
	// (strict single-commit per attempt, #848) + submit Job 2 & Run-Set under v2.
	mgr.SetControlCatalog(catV2)
	_, _ = store.markJobRunning(ctx, job1.ID)
	job1Retry, _ := store.GetJob(ctx, job1.ID)
	_, _ = mgr.finalizeFailure(ctx, job1.ID, nil, job1Retry.ActiveAttemptID, &engine.ProgressEvent{Type: engine.EventRunFailed, RunID: uuid.New().String(), Error: "retry failed", ElapsedMs: 42}, "worker_dispatch", nil, false)

	req2 := *req1
	req2.RunName = "q4-val-v1 (1)"
	job2, err := mgr.Enqueue(ctx, &req2)
	if err != nil || derefStr(job2.ControlCatalogVersion) != "2026.12.2" {
		t.Fatalf("Enqueue(job2): err=%v ver=%q", err, derefStr(job2.ControlCatalogVersion))
	}
	if _, rsJobs, err := mgr.EnqueueRunSet(ctx, "q4-set-v2", "actuary@example.com", []*CreateJobRequest{&req2}); err != nil || len(rsJobs) != 1 || derefStr(rsJobs[0].ControlCatalogVersion) != "2026.12.2" {
		t.Fatalf("EnqueueRunSet: err=%v jobs=%+v", err, rsJobs)
	}

	run2ID := uuid.New().String()
	byRun[run2ID] = buildSyntheticAssurance(run2ID, catV2, engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, "")
	_, _ = store.markJobRunning(ctx, job2.ID)
	job2Running, _ := store.GetJob(ctx, job2.ID)
	_, _ = mgr.finalizeCompletion(ctx, job2.ID, nil, job2Running.ActiveAttemptID, "", &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: run2ID, SuccessfulPolicies: 1,
		ResultQuality: engine.ResultQualityCompleted, PublicationStatus: engine.PublicationEligible,
	})

	stored1, _ := store.GetJob(ctx, job1.ID)
	if derefStr(stored1.ControlCatalogVersion) != "2026.12.1" {
		t.Fatalf("job1 ControlCatalogVersion mutated to %q", derefStr(stored1.ControlCatalogVersion))
	}
	att1, _ := store.ListControlAttempts(ctx, job1.ID)
	if len(att1) != 2 || att1[0].ControlCatalogVersion != "2026.12.1" || derefStr(att1[0].ControlCatalogHash) != "hash-v1" ||
		att1[0].ResultQuality != engine.ResultQualityIncomplete || att1[1].ControlCatalogVersion != "2026.12.1" || att1[1].ResultQuality != engine.ResultQualityFailed {
		t.Fatalf("job1 attempts corrupted: %+v", att1)
	}
	var rep1 engine.ControlEvaluationReport
	if json.Unmarshal(att1[0].ControlReport, &rep1) != nil || rep1.Summary.TotalDue != 3 {
		t.Fatalf("job1 attempt[0] control_report corrupted: %+v", rep1)
	}
	att2, _ := store.ListControlAttempts(ctx, job2.ID)
	if len(att2) != 1 || att2[0].ControlCatalogVersion != "2026.12.2" || derefStr(att2[0].ControlCatalogHash) != "hash-v2" {
		t.Fatalf("job2 attempt[0] unexpected: %+v", att2)
	}
}

func TestMaybeAggregate_PublicationStatusGate_REQ403(t *testing.T) {
	ctx := context.Background()
	cat := makeTestCatalog("2026.12.19", "hash-req403")
	validExc := &engine.ResearchExceptionConfig{Actor: "actuary", Reason: "sensitivity", Scope: "QLT-02", ApprovedAt: "2026-12-28T10:00:00Z"}
	excRaw, _ := json.Marshal(validExc)

	cases := []struct {
		name, rq, ps  string
		states        map[string]string
		exc           *engine.ResearchExceptionConfig
		failed, calls int
		wantAgg       string
	}{
		{"eligible_runs_etl", engine.ResultQualityCompleted, engine.PublicationEligible, nil, nil, 0, 1, ledger.AggregationCompleted},
		{"eligible_with_disclosures_runs_etl", engine.ResultQualityCompletedWithWarnings, engine.PublicationEligibleWithDisclosures, map[string]string{"ADV-01": engine.ControlStateWarning}, nil, 0, 1, ledger.AggregationCompleted},
		{"blocked_incomplete_skips_etl", engine.ResultQualityIncomplete, engine.PublicationBlocked, map[string]string{"QLT-02": engine.ControlStateFailed}, nil, 1, 0, AggregationBlockedIncomplete},
		{"research_only_skips_etl", engine.ResultQualityIncomplete, engine.PublicationResearchOnly, map[string]string{"QLT-02": engine.ControlStateFailed}, validExc, 1, 0, AggregationBlockedResearch},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			store := newMemJobStore()
			spy := &spyLedgerAggregator{}
			mgr := NewManager(nil, nil, 0, nil, true)
			mgr.store, mgr.aggregator = store, spy
			mgr.SetControlCatalog(cat)

			runID := uuid.New().String()
			ma := buildSyntheticAssurance(runID, cat, tc.rq, tc.ps, tc.states, tc.exc, "")
			mgr.verifyManifestFn = func(_ context.Context, _, _, _ string) (*engine.ManifestAssurance, error) {
				return ma, nil
			}

			req := &CreateJobRequest{RunName: tc.name, Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"}
			if tc.exc != nil {
				req.ResearchException = excRaw
			}
			job, _ := mgr.Enqueue(ctx, req)
			claimed, _ := store.ClaimJob(ctx, uuid.New())
			_, _ = mgr.finalizeCompletion(ctx, job.ID, nil, claimed.ActiveAttemptID, "", &engine.ProgressEvent{
				Type: engine.EventRunCompleted, RunID: runID, SuccessfulPolicies: 1 - tc.failed,
				FailedPolicies: tc.failed, ResultQuality: tc.rq, PublicationStatus: tc.ps,
			})
			mgr.WaitForAggregations()
			got, _ := store.GetJob(ctx, job.ID)
			if spy.callCount() != tc.calls || derefStr(got.AggregationStatus) != tc.wantAgg || (tc.calls == 0 && derefStr(got.AggregationError) == "") {
				t.Fatalf("calls=%d agg=%q err=%q, want calls=%d agg=%q", spy.callCount(), derefStr(got.AggregationStatus), derefStr(got.AggregationError), tc.calls, tc.wantAgg)
			}
		})
	}
}

func TestFailClosedPublicationEvidence_LocalAndRemoteSinks(t *testing.T) {
	ctx := context.Background()
	bin := findEngineBinary(t)
	dataDir := filepath.Join(workspaceRoot(), "starter", "data")
	inspected, err := catalog.LoadCatalog(ctx, bin, dataDir, t.TempDir())
	if err != nil || inspected.ControlCatalog == nil {
		t.Fatalf("LoadCatalog control_catalog: err=%v cat=%v", err, inspected)
	}
	cat := inspected.ControlCatalog
	otherCat := makeTestCatalog("2026.12.1", "hash-other")
	baseManifest, _, totalPol, succPol, blocks := generateRealBaselineManifest(t, bin)

	validEvent := func(runID, manifestPath string) *engine.ProgressEvent {
		return &engine.ProgressEvent{
			Type:               engine.EventRunCompleted,
			RunID:              runID,
			TotalPolicies:      totalPol,
			SuccessfulPolicies: succPol,
			FailedPolicies:     0,
			BlocksProcessed:    blocks,
			ResultQuality:      engine.ResultQualityCompleted,
			PublicationStatus:  engine.PublicationEligible,
			ManifestPath:       manifestPath,
		}
	}

	for _, sinkMode := range []string{"remote", "local"} {
		t.Run(sinkMode, func(t *testing.T) {
			cases := []struct {
				name       string
				setup      func(t *testing.T, runsDir, runID string, mgr *Manager, store *memJobStore, job *Job) (*engine.ProgressEvent, bool)
				wantPub    string
				wantReason bool
				wantNoRep  bool
				wantCalls  int
			}{
				{
					name: "missing_manifest",
					setup: func(_ *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						return validEvent(runID, filepath.Join(runsDir, runID+".json")), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "malformed_json",
					setup: func(_ *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, []byte(`{broken`), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "swapped_run_id",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, uuid.New().String(), nil), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "contradictory_event_vs_manifest",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, nil), 0o644)
						ev := validEvent(runID, p)
						ev.PublicationStatus = engine.PublicationBlocked
						return ev, true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "mismatched_catalog_version",
					setup: func(t *testing.T, runsDir, runID string, mgr *Manager, store *memJobStore, job *Job) (*engine.ProgressEvent, bool) {
						mgr.RegisterControlCatalog(otherCat)
						otherVer := otherCat.CatalogVersion
						job.ControlCatalogVersion = &otherVer
						store.mu.Lock()
						if sj := store.jobs[job.ID]; sj != nil {
							sj.ControlCatalogVersion = &otherVer
						}
						store.mu.Unlock()
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, nil), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "mismatched_catalog_hash",
					setup: func(t *testing.T, runsDir, runID string, mgr *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						mgr.SetControlCatalog(makeTestCatalog(cat.CatalogVersion, "hash-forged"))
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, nil), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "duplicate_contradictory_publication_status",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						raw := string(cloneManifestWithRunID(t, baseManifest, runID, nil))
						tampered := strings.Replace(raw, "{", `{"publication_status":"blocked",`, 1)
						_ = os.WriteFile(p, []byte(tampered), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "unicode_alias_contradictory_publication_status",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						raw := string(cloneManifestWithRunID(t, baseManifest, runID, nil))
						tampered := strings.Replace(raw, `"publication_status":"eligible"`, `"publication_`+"\u017f"+`tatus":"eligible"`, 1)
						tampered = strings.Replace(tampered, "{", `{"publication_status":"blocked",`, 1)
						_ = os.WriteFile(p, []byte(tampered), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "scenario_coverage_retried_ids_wrong_type",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, func(doc map[string]any) {
							sc := doc["scenario_coverage"].(map[string]any)
							sc["total_attempts_received"] = 2
							sc["retry_count"] = 1
							sc["retried_ids"] = []string{"1"}
						}), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "policy_coverage_retried_ids_wrong_type",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, func(doc map[string]any) {
							run := doc["policy_coverage"].(map[string]any)["run"].(map[string]any)
							run["total_attempts_received"] = 2
							run["retry_count"] = 1
							run["retried_ids"] = []int{1}
						}), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "missing_failed_required_count",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, func(doc map[string]any) {
							delete(doc["control_report"].(map[string]any)["summary"].(map[string]any), "failed_required_count")
						}), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "null_failed_required_count",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, func(doc map[string]any) {
							doc["control_report"].(map[string]any)["summary"].(map[string]any)["failed_required_count"] = nil
						}), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "subreport_population_verification_contradiction",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, func(doc map[string]any) {
							doc["population_verification"].(map[string]any)["portfolio"].(map[string]any)["policy_month_count"] = 0
						}), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "contradictory_successful_policies_event_vs_manifest",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, nil), 0o644)
						ev := validEvent(runID, p)
						ev.SuccessfulPolicies++
						return ev, true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "unavailable_trusted_catalog",
					setup: func(t *testing.T, runsDir, runID string, mgr *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						mgr.catalogVersionMu.Lock()
						mgr.trustedCatalogs = nil
						mgr.catalogVersionMu.Unlock()
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, nil), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "path_traversal",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						outside := filepath.Join(filepath.Dir(runsDir), "evil.json")
						_ = os.WriteFile(outside, cloneManifestWithRunID(t, baseManifest, runID, nil), 0o644)
						return validEvent(runID, filepath.Join(runsDir, "..", "evil.json")), true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "completion_db_failure_skips_etl",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, store *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						store.failCompletionErr = errors.New("pg down")
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, nil), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: "", wantCalls: 0,
				},
				{
					name: "attempt_db_failure_skips_etl",
					setup: func(t *testing.T, runsDir, runID string, _ *Manager, store *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						store.failAttemptErr = errors.New("attempt insert failed")
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, nil), 0o644)
						return validEvent(runID, p), true
					},
					wantPub: "", wantCalls: 0,
				},
				{
					name: "missing_local_terminal_event",
					setup: func(_ *testing.T, _ string, _ string, _ *Manager, _ *memJobStore, _ *Job) (*engine.ProgressEvent, bool) {
						return nil, false
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
				{
					name: "raw_sse_suppressed_and_resolved",
					setup: func(t *testing.T, runsDir, runID string, mgr *Manager, _ *memJobStore, job *Job) (*engine.ProgressEvent, bool) {
						p := filepath.Join(runsDir, runID+".json")
						_ = os.WriteFile(p, cloneManifestWithRunID(t, baseManifest, runID, func(doc map[string]any) {
							doc["publication_status"] = engine.PublicationBlocked
						}), 0o644)
						ev := validEvent(runID, p)
						mgr.handleEvent(ctx, job.ID, ev)
						return ev, true
					},
					wantPub: engine.PublicationBlocked, wantReason: true, wantNoRep: true,
				},
			}
			for _, tc := range cases {
				t.Run(tc.name, func(t *testing.T) {
					if sinkMode == "remote" && tc.name == "missing_local_terminal_event" {
						return
					}
					tmp := t.TempDir()
					runsDir := filepath.Join(tmp, "runs")
					_ = os.MkdirAll(runsDir, 0o755)
					store := newMemJobStore()
					spy := &spyLedgerAggregator{}
					broker := sse.NewBroker()
					mgr := NewManager(nil, nil, 0, broker, true)
					mgr.store, mgr.aggregator = store, spy
					mgr.SetOutputDir(tmp)
					mgr.SetEngineBinary(bin)
					mgr.SetControlCatalog(cat)

					job, err := mgr.Enqueue(ctx, &CreateJobRequest{RunName: tc.name, Owner: "alice", ProjectionDate: "2026-01-01", ContractFile: "c.csv"})
					if err != nil {
						t.Fatalf("Enqueue: %v", err)
					}
					claimed, err := store.ClaimJob(ctx, uuid.New())
					if err != nil || claimed == nil || claimed.ActiveAttemptID == nil {
						t.Fatalf("ClaimJob: err=%v job=%+v", err, claimed)
					}
					job = claimed
					sub := broker.Subscribe(job.ID.String())
					defer broker.Unsubscribe(job.ID.String(), sub)

					runID := uuid.New().String()
					ev, hasEv := tc.setup(t, runsDir, runID, mgr, store, job)
					if sinkMode == "remote" {
						_ = mgr.HandleRemoteCompletionForAttempt(ctx, job.ID, claimed.ActiveAttemptID, ev)
					} else {
						sink := &localJobSink{mgr: mgr, job: job, logger: slog.Default()}
						outcome := &engine.ExecutionOutcome{Kind: engine.OutcomeCompleted}
						if hasEv {
							outcome.FinalEvent = ev
							outcome.StartedRunID = ev.RunID
						}
						sink.OnComplete(ctx, outcome)
					}
					mgr.WaitForAggregations()

					if gotCalls := spy.callCount(); gotCalls != tc.wantCalls {
						t.Fatalf("aggregation calls = %d, want %d", gotCalls, tc.wantCalls)
					}
					if tc.name == "raw_sse_suppressed_and_resolved" {
						closeWait := time.NewTimer(200 * time.Millisecond)
						defer closeWait.Stop()
						sawCompleted := false
						for !sawCompleted {
							select {
							case msg, ok := <-sub.Ch():
								if !ok {
									sawCompleted = true
									break
								}
								if msg.Name == "completed" {
									sawCompleted = true
									if len(msg.Data) > 0 && json.Valid(msg.Data) {
										var payload map[string]any
										_ = json.Unmarshal(msg.Data, &payload)
										if payload["publication_status"] != engine.PublicationBlocked {
											t.Fatalf("SSE completed leaked %v", payload)
										}
									}
								}
							case <-closeWait.C:
								t.Fatal("timed out waiting for resolved SSE completed event")
							}
						}
					}
					if tc.wantPub == "" {
						return
					}
					got, _ := store.GetJob(ctx, job.ID)
					if derefStr(got.PublicationStatus) != tc.wantPub {
						t.Fatalf("publication_status = %q, want %q (reason=%q)", derefStr(got.PublicationStatus), tc.wantPub, derefStr(got.AssuranceReason))
					}
					if tc.wantReason && derefStr(got.AssuranceReason) == "" {
						t.Fatalf("expected non-empty assurance_reason")
					}
					if tc.wantNoRep && tc.name != "attempt_db_failure_skips_etl" {
						atts, _ := store.ListControlAttempts(ctx, job.ID)
						if len(atts) == 1 && len(atts[0].ControlReport) > 2 {
							t.Fatalf("foreign/unverified report attached to attempt: %s", string(atts[0].ControlReport))
						}
					}
				})
			}
		})
	}
}

func TestRealEngineThroughManager_AssuranceAndETLGate(t *testing.T) {
	bin := findEngineBinary(t)
	extraRila := `
[products.RILA_BUFFER]
kind = "rila"
inforce_types = []
[products.RILA_BUFFER.params]
strategy = "buffer_cap"
cap = 0.12
buffer = 0.10
term_years = 1
rop_death = true
rop_max_age = 80
ag54_interim = false
gmsv_rate = 0.01
surrender_charge = [0.09, 0.08, 0.07, 0.06, 0.05, 0.04]
free_withdrawal_pct = 0.10
index_returns = [0.15, -0.15, -0.05, 0.20]
[products.RILA_BUFFER.accounts]
cash = "00110100"
suspense = "00110190"
policy_liability = "40214010"
PremiumReceived = "40411001"
first_year_premium = "40411001"
renewal_premium = "40411001"
DeathClaim = "40516020"
SurrenderBenefit = "40516530"
death_claims = "40516020"
surrender_benefits = "40516530"
maturity_benefit = "40516532"
withdrawal_amount = "40516530"
withdrawal_surrender_charge = "40417543"
interest_credited = "40517540"
av_released_at_death = "40514050"
av_released_at_lapse = "40514050"
av_released_at_maturity = "40514050"
memo_account_value = "40614000"
memo_face_amount = "40616020"
memo_surrender_value = "40616530"
memo_lives_in_force = "40619500"
[[products.RILA_BUFFER.valuation_bases]]
name = "best_estimate"
assumption_set = "starter_ul_best_estimate"
`
	_, dataDir := starterRunRootWithAirg(t, workspaceRoot(), 12, extraRila)
	outDir := t.TempDir()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	inspected, err := catalog.LoadCatalog(ctx, bin, dataDir, outDir)
	if err != nil || inspected.ControlCatalog == nil {
		t.Fatalf("LoadCatalog control_catalog: err=%v cat=%v", err, inspected)
	}

	store := newMemJobStore()
	spy := &spyLedgerAggregator{}
	mgr := NewManager(nil, &engine.Runner{EngineBinary: bin, DataDir: dataDir, OutputDir: outDir}, 1, nil, false)
	mgr.store, mgr.aggregator = store, spy
	mgr.SetOutputDir(outDir)
	mgr.SetEngineBinary(bin)
	mgr.SetControlCatalog(inspected.ControlCatalog)

	mgr.Start(ctx)
	defer mgr.Stop()

	waitTerminal := func(id uuid.UUID) *Job {
		t.Helper()
		for deadline := time.Now().Add(20 * time.Second); time.Now().Before(deadline); time.Sleep(25 * time.Millisecond) {
			if j, err := store.GetJob(ctx, id); err == nil && (j.Status == StatusCompleted || j.Status == StatusFailed) {
				if j.Status == StatusCompleted && derefStr(j.AggregationStatus) == "" {
					continue
				}
				return j
			}
		}
		t.Fatalf("timed out waiting for job %s", id)
		return nil
	}

	cleanCSV := filepath.Join(outDir, "clean_term.csv")
	_ = os.WriteFile(cleanCSV, []byte("policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,issue_date\n101,TERM_20,35,M,NS,200000,450,2026-01-01\n"), 0o644)
	months := 3
	maxScen := 2
	shocks := []engine.TreasuryRateShock{{Label: "base", Shifts: map[uint32]float64{12: 0.0}}, {Label: "up", Shifts: map[uint32]float64{12: 0.005}}}

	// 1. Valid single-projection `run` (dry-run with manifest written, since CI has no ClickHouse)
	//    fed through Manager's real completion verifier -> eligible, 1 aggregation call.
	singleManifest, singleRunID, singleTotalPol, singleSuccPol, singleBlocks := generateRealBaselineManifest(t, bin)
	singleJob, err := mgr.Enqueue(ctx, &CreateJobRequest{
		RunName: "real-clean-term-single", Owner: "actuary", ProjectionDate: "2026-01-01",
		ContractFile: cleanCSV, Products: []string{"TERM_20"}, ProjectionMonths: &months,
		AssetModel: "simple", Tracestore: engine.DisabledServerTracestore(),
	})
	if err != nil {
		t.Fatalf("Enqueue singleJob: %v", err)
	}
	runsDir := filepath.Join(outDir, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runsDir: %v", err)
	}
	singleManifestPath := filepath.Join(runsDir, singleRunID+".json")
	if err := os.WriteFile(singleManifestPath, singleManifest, 0o644); err != nil {
		t.Fatalf("write single manifest: %v", err)
	}
	_, _ = store.markJobRunning(ctx, singleJob.ID)
	singleRunning, _ := store.GetJob(ctx, singleJob.ID)
	_, _ = mgr.finalizeCompletion(ctx, singleJob.ID, nil, singleRunning.ActiveAttemptID, "", &engine.ProgressEvent{
		Type: engine.EventRunCompleted, RunID: singleRunID,
		TotalPolicies: singleTotalPol, SuccessfulPolicies: singleSuccPol, FailedPolicies: 0,
		BlocksProcessed: singleBlocks, ResultQuality: engine.ResultQualityCompleted,
		PublicationStatus: engine.PublicationEligible, ManifestPath: singleManifestPath,
	})
	mgr.WaitForAggregations()
	doneSingle, _ := store.GetJob(ctx, singleJob.ID)
	if doneSingle.Status != StatusCompleted || derefStr(doneSingle.ResultQuality) != engine.ResultQualityCompleted ||
		derefStr(doneSingle.PublicationStatus) != engine.PublicationEligible || spy.callCount() != 1 || derefStr(doneSingle.AggregationStatus) != ledger.AggregationCompleted {
		t.Fatalf("singleJob status=%s quality=%q pub=%q reason=%q calls=%d agg=%q", doneSingle.Status, derefStr(doneSingle.ResultQuality), derefStr(doneSingle.PublicationStatus), derefStr(doneSingle.AssuranceReason), spy.callCount(), derefStr(doneSingle.AggregationStatus))
	}

	// 2. Valid `run-dirsa` -> eligible, 2 total aggregation calls.
	dirsaJob, err := mgr.Enqueue(ctx, &CreateJobRequest{
		RunName: "real-clean-term-dirsa", Owner: "actuary", JobType: "dirsa", ProjectionDate: "2026-01-01",
		ContractFile: cleanCSV, Products: []string{"TERM_20"}, ProjectionMonths: &months,
		Dirsa: &engine.DirsaSpec{BaselineCurve: "treasury_20251231", Shocks: shocks}, Tracestore: engine.DisabledServerTracestore(),
	})
	if err != nil {
		t.Fatalf("Enqueue dirsaJob: %v", err)
	}
	doneDirsa := waitTerminal(dirsaJob.ID)
	mgr.WaitForAggregations()
	doneDirsa, _ = store.GetJob(ctx, dirsaJob.ID)
	if doneDirsa.Status != StatusCompleted || derefStr(doneDirsa.ResultQuality) != engine.ResultQualityCompleted ||
		derefStr(doneDirsa.PublicationStatus) != engine.PublicationEligible || spy.callCount() != 2 || derefStr(doneDirsa.AggregationStatus) != ledger.AggregationCompleted {
		t.Fatalf("dirsaJob status=%s quality=%q pub=%q reason=%q calls=%d agg=%q", doneDirsa.Status, derefStr(doneDirsa.ResultQuality), derefStr(doneDirsa.PublicationStatus), derefStr(doneDirsa.AssuranceReason), spy.callCount(), derefStr(doneDirsa.AggregationStatus))
	}

	// 3. Valid `run-scenarios` -> eligible, 3 total aggregation calls.
	scenJob, err := mgr.Enqueue(ctx, &CreateJobRequest{
		RunName: "real-clean-term-scenarios", Owner: "actuary", JobType: "scenario", ProjectionDate: "2026-01-01",
		ContractFile: cleanCSV, Products: []string{"TERM_20"}, ProjectionMonths: &months,
		ScenarioDir: "scenarios/airg-sample", MaxScenarios: &maxScen,
		AssetModel: "simple", Tracestore: engine.DisabledServerTracestore(),
	})
	if err != nil {
		t.Fatalf("Enqueue scenJob: %v", err)
	}
	doneScen := waitTerminal(scenJob.ID)
	mgr.WaitForAggregations()
	doneScen, _ = store.GetJob(ctx, scenJob.ID)
	if doneScen.Status != StatusCompleted || derefStr(doneScen.ResultQuality) != engine.ResultQualityCompleted ||
		derefStr(doneScen.PublicationStatus) != engine.PublicationEligible || spy.callCount() != 3 || derefStr(doneScen.AggregationStatus) != ledger.AggregationCompleted {
		t.Fatalf("scenJob status=%s quality=%q pub=%q reason=%q calls=%d agg=%q", doneScen.Status, derefStr(doneScen.ResultQuality), derefStr(doneScen.PublicationStatus), derefStr(doneScen.AssuranceReason), spy.callCount(), derefStr(doneScen.AggregationStatus))
	}

	// 4. Coherent `blocked` `run-dirsa` -> blocked, still 3 total aggregation calls.
	rilaCSV := filepath.Join(outDir, "rila_clean_ages.csv")
	_ = os.WriteFile(rilaCSV, []byte("policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n9201,RILA_BUFFER,35,M,NS,0,100000,Annual,2026-01-01\n"), 0o644)
	blockedJob, err := mgr.Enqueue(ctx, &CreateJobRequest{
		RunName: "real-blocked-dirsa", Owner: "actuary", JobType: "dirsa", ProjectionDate: "2026-01-01",
		ContractFile: rilaCSV, Products: []string{"RILA_BUFFER"}, ProjectionMonths: &months,
		ModelRisk: json.RawMessage(`{"cte_level":0.5,"epsilons":[0.0]}`),
		Dirsa:     &engine.DirsaSpec{BaselineCurve: "treasury_20251231", Shocks: shocks}, Tracestore: engine.DisabledServerTracestore(),
	})
	if err != nil {
		t.Fatalf("Enqueue blockedJob: %v", err)
	}
	doneBlocked := waitTerminal(blockedJob.ID)
	mgr.WaitForAggregations()
	if doneBlocked.Status != StatusFailed || derefStr(doneBlocked.ResultQuality) != engine.ResultQualityIncomplete ||
		derefStr(doneBlocked.PublicationStatus) != engine.PublicationBlocked || spy.callCount() != 3 {
		t.Fatalf("blockedJob status=%s quality=%q pub=%q reason=%q calls=%d", doneBlocked.Status, derefStr(doneBlocked.ResultQuality), derefStr(doneBlocked.PublicationStatus), derefStr(doneBlocked.AssuranceReason), spy.callCount())
	}
	blockedAttempts, _ := store.ListControlAttempts(ctx, blockedJob.ID)
	var blockedRep engine.ControlEvaluationReport
	if len(blockedAttempts) != 1 || json.Unmarshal(blockedAttempts[0].ControlReport, &blockedRep) != nil || blockedRep.Summary.FailedRequiredCount == 0 {
		t.Fatalf("expected failed required controls in recorded attempt: %+v", blockedAttempts)
	}

	// 5. Coherent `research_only` `run-dirsa` with authorized research_exception -> still 3 aggregation calls.
	excRaw := json.RawMessage(`{"actor":"actuary","reason":"sensitivity research","scope":"all","approved_at":"2026-12-28T10:00:00Z"}`)
	researchJob, err := mgr.Enqueue(ctx, &CreateJobRequest{
		RunName: "real-research-only-dirsa", Owner: "actuary", JobType: "dirsa", ProjectionDate: "2026-01-01",
		ContractFile: cleanCSV, Products: []string{"TERM_20"}, ProjectionMonths: &months,
		ResearchException: excRaw,
		Dirsa:             &engine.DirsaSpec{BaselineCurve: "treasury_20251231", Shocks: shocks}, Tracestore: engine.DisabledServerTracestore(),
	})
	if err != nil {
		t.Fatalf("Enqueue researchJob: %v", err)
	}
	doneResearch := waitTerminal(researchJob.ID)
	mgr.WaitForAggregations()
	doneResearch, _ = store.GetJob(ctx, researchJob.ID)
	if doneResearch.Status != StatusCompleted || derefStr(doneResearch.PublicationStatus) != engine.PublicationResearchOnly ||
		derefStr(doneResearch.AggregationStatus) != AggregationBlockedResearch || spy.callCount() != 3 {
		t.Fatalf("researchJob status=%s quality=%q pub=%q reason=%q agg=%q calls=%d", doneResearch.Status, derefStr(doneResearch.ResultQuality), derefStr(doneResearch.PublicationStatus), derefStr(doneResearch.AssuranceReason), derefStr(doneResearch.AggregationStatus), spy.callCount())
	}
}

func TestResolveFailureAssurance_RejectsForeignCatalogHash(t *testing.T) {
	ctx := context.Background()
	bin := findEngineBinary(t)
	dataDir := filepath.Join(workspaceRoot(), "starter", "data")
	inspected, err := catalog.LoadCatalog(ctx, bin, dataDir, t.TempDir())
	if err != nil || inspected.ControlCatalog == nil {
		t.Fatalf("LoadCatalog control_catalog: err=%v cat=%v", err, inspected)
	}
	cat := inspected.ControlCatalog
	foreignCat := makeTestCatalog(cat.CatalogVersion, "foreign")
	baseManifest, _, _, _, _ := generateRealBaselineManifest(t, bin)

	tmp := t.TempDir()
	runsDir := filepath.Join(tmp, "runs")
	_ = os.MkdirAll(runsDir, 0o755)
	mgr := NewManager(nil, nil, 0, nil, true)
	mgr.SetOutputDir(tmp)
	mgr.SetEngineBinary(bin)
	mgr.SetControlCatalog(cat)

	jobID := uuid.New()
	frozenVer := cat.CatalogVersion

	// Foreign trusted hash with matching version must be rejected and not resurrected by EnrichAssurance.
	foreignRunID := uuid.New().String()
	foreignPath := filepath.Join(runsDir, foreignRunID+".json")
	_ = os.WriteFile(foreignPath, cloneManifestWithRunID(t, baseManifest, foreignRunID, nil), 0o644)
	mgr.SetControlCatalog(foreignCat)
	rq, ps, reason, att := mgr.resolveFailureAssurance(ctx, jobID, &frozenVer, foreignRunID, foreignPath)
	if rq != engine.ResultQualityFailed || ps != engine.PublicationBlocked {
		t.Fatalf("unexpected quality/pub: %q/%q", rq, ps)
	}
	if !strings.Contains(reason, "catalog_hash") {
		t.Fatalf("expected catalog_hash rejection reason, got %q", reason)
	}
	if att == nil || att.ControlCatalogHash != nil || len(att.ControlReport) > 2 || att.AssuranceReason == nil || !strings.Contains(*att.AssuranceReason, "catalog_hash") {
		t.Fatalf("foreign report/hash leaked onto failure attempt: %+v", att)
	}
	parsedForeignRunID := uuid.MustParse(foreignRunID)
	j := &Job{
		ID: jobID, Status: StatusFailed, RunID: &parsedForeignRunID,
		ControlCatalogVersion: &frozenVer, ManifestPath: &foreignPath,
		ControlAttempts: []JobControlAttempt{*att},
	}
	j.EnrichAssurance(ctx, runsDir, bin)
	if j.ControlReport != nil {
		t.Fatalf("EnrichAssurance resurrected rejected foreign report: %+v", j.ControlReport)
	}

	// Matching version and trusted hash must be retained, and completed quality must not override failure.
	mgr.SetControlCatalog(cat)
	validRunID := uuid.New().String()
	validPath := filepath.Join(runsDir, validRunID+".json")
	_ = os.WriteFile(validPath, cloneManifestWithRunID(t, baseManifest, validRunID, nil), 0o644)
	rq, ps, reason, att = mgr.resolveFailureAssurance(ctx, jobID, &frozenVer, validRunID, validPath)
	if rq != engine.ResultQualityFailed || ps != engine.PublicationBlocked || reason != "" {
		t.Fatalf("unexpected valid failure resolution: rq=%q ps=%q reason=%q", rq, ps, reason)
	}
	if att == nil || att.ControlCatalogHash == nil || *att.ControlCatalogHash != cat.CatalogHash || len(att.ControlReport) <= 2 {
		t.Fatalf("expected trusted failure report/hash retained, got %+v", att)
	}

	// EnrichAssurance fallback populates report from valid manifest via verify-manifest,
	// and refuses tampered manifest when ControlAttempts is empty.
	parsedValidRunID := uuid.MustParse(validRunID)
	enrichOK := &Job{
		ID: uuid.New(), Status: StatusCompleted, RunID: &parsedValidRunID,
		ControlCatalogVersion: &frozenVer, ManifestPath: &validPath,
	}
	enrichOK.EnrichAssurance(ctx, runsDir, bin)
	if enrichOK.ControlReport == nil {
		t.Fatalf("expected EnrichAssurance to load valid manifest report")
	}
	tamperedRunID := uuid.New().String()
	tamperedPath := filepath.Join(runsDir, tamperedRunID+".json")
	_ = os.WriteFile(tamperedPath, cloneManifestWithRunID(t, baseManifest, tamperedRunID, func(doc map[string]any) {
		doc["publication_status"] = engine.PublicationBlocked
	}), 0o644)
	parsedTamperedRunID := uuid.MustParse(tamperedRunID)
	enrichBad := &Job{
		ID: uuid.New(), Status: StatusCompleted, RunID: &parsedTamperedRunID,
		ControlCatalogVersion: &frozenVer, ManifestPath: &tamperedPath,
	}
	enrichBad.EnrichAssurance(ctx, runsDir, bin)
	if enrichBad.ControlReport != nil {
		t.Fatalf("expected EnrichAssurance to reject tampered manifest, got %+v", enrichBad.ControlReport)
	}
}
