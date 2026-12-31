package engine

import (
	"bufio"
	"bytes"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"sort"
	"testing"
)

func TestParseEventRunCompletedTimingDecodesReconcileAndTeardown(t *testing.T) {
	line := []byte(`{
		"type": "run_completed",
		"run_id": "run-timing-8",
		"status": "completed",
		"total_policies": 10,
		"successful_policies": 10,
		"failed_policies": 0,
		"blocks_processed": 2,
		"total_transactions": 0,
		"elapsed_ms": 300,
		"manifest_path": "/tmp/run-timing-8.json",
		"timing": {
			"data_loading_ms": 11,
			"setup_ms": 22,
			"projection_ms": 33,
			"reserve_ms": 14,
			"reconcile_ms": 44,
			"output_ms": 55,
			"ledger_write_ms": 16,
			"teardown_ms": 66
		}
	}`)

	ev, err := ParseEvent(line)
	if err != nil {
		t.Fatalf("ParseEvent failed: %v", err)
	}
	if ev.Type != "run_completed" {
		t.Fatalf("ev.Type = %q, want run_completed", ev.Type)
	}
	if ev.Timing == nil {
		t.Fatalf("ev.Timing is nil")
	}
	want := TimingBreakdown{
		DataLoadingMs: 11,
		SetupMs:       22,
		ProjectionMs:  33,
		ReserveMs:     14,
		ReconcileMs:   44,
		OutputMs:      55,
		LedgerWriteMs: 16,
		TeardownMs:    66,
	}
	if *ev.Timing != want {
		t.Fatalf("ev.Timing = %+v, want %+v", *ev.Timing, want)
	}
}

func TestParseEventRunCompletedLegacyTimingZeroesNewFields(t *testing.T) {
	line := []byte(`{
		"type": "run_completed",
		"run_id": "run-timing-legacy",
		"status": "completed",
		"elapsed_ms": 200,
		"timing": {
			"data_loading_ms": 10,
			"setup_ms": 20,
			"projection_ms": 50,
			"reserve_ms": 12,
			"output_ms": 30,
			"ledger_write_ms": 5
		}
	}`)

	ev, err := ParseEvent(line)
	if err != nil {
		t.Fatalf("ParseEvent failed: %v", err)
	}
	if ev.Timing == nil {
		t.Fatalf("ev.Timing is nil")
	}
	want := TimingBreakdown{
		DataLoadingMs: 10,
		SetupMs:       20,
		ProjectionMs:  50,
		ReserveMs:     12,
		ReconcileMs:   0,
		OutputMs:      30,
		LedgerWriteMs: 5,
		TeardownMs:    0,
	}
	if *ev.Timing != want {
		t.Fatalf("legacy ev.Timing = %+v, want %+v", *ev.Timing, want)
	}
}

func TestRealEngineRunCompletedTimingExactKeysAndDecode(t *testing.T) {
	repoRoot, err := filepath.Abs(filepath.Join("..", "..", ".."))
	if err != nil {
		t.Fatalf("abs repoRoot: %v", err)
	}
	bin, err := FindCompiledBinary(repoRoot)
	if err != nil {
		t.Fatalf("find rips-engine: %v", err)
	}

	cfgPath := filepath.Join(repoRoot, "starter", "data", "sample_runs", "starter_smoke.json")
	dataDir := filepath.Join(repoRoot, "starter", "data")
	if _, err := os.Stat(cfgPath); err != nil {
		t.Fatalf("sample config missing: %v", err)
	}

	outDir := t.TempDir()
	cmd := exec.Command(
		bin,
		"run",
		"--config", cfgPath,
		"--data-dir", dataDir,
		"--output-dir", outDir,
		"--dry-run",
	)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		t.Fatalf("rips-engine run failed: %v\nstderr:\n%s", err, stderr.String())
	}

	var rawCompletedLine []byte
	scanner := bufio.NewScanner(&stdout)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	for scanner.Scan() {
		line := bytes.TrimSpace(scanner.Bytes())
		if len(line) == 0 {
			continue
		}
		var header struct {
			Type string `json:"type"`
		}
		if err := json.Unmarshal(line, &header); err != nil {
			t.Fatalf("invalid JSON line from rips-engine: %v\nline: %s", err, line)
		}
		if header.Type == "run_completed" {
			rawCompletedLine = append([]byte(nil), line...)
		}
	}
	if err := scanner.Err(); err != nil {
		t.Fatalf("scan stdout: %v", err)
	}
	if len(rawCompletedLine) == 0 {
		t.Fatalf("rips-engine emitted no run_completed event\nstdout:\n%s", stdout.String())
	}

	// Inspect raw engine JSON before decoding into Go structs so unknown or
	// missing Rust keys cannot hide behind struct re-encoding.
	var rawEvent map[string]json.RawMessage
	if err := json.Unmarshal(rawCompletedLine, &rawEvent); err != nil {
		t.Fatalf("unmarshal raw run_completed: %v", err)
	}
	rawTiming, ok := rawEvent["timing"]
	if !ok || bytes.Equal(bytes.TrimSpace(rawTiming), []byte("null")) {
		t.Fatalf("run_completed missing non-null timing field: %s", rawCompletedLine)
	}

	var rawTimingMap map[string]json.RawMessage
	if err := json.Unmarshal(rawTiming, &rawTimingMap); err != nil {
		t.Fatalf("unmarshal raw timing object: %v\nraw: %s", err, rawTiming)
	}
	gotKeys := make([]string, 0, len(rawTimingMap))
	for k := range rawTimingMap {
		gotKeys = append(gotKeys, k)
	}
	sort.Strings(gotKeys)
	wantKeys := []string{
		"data_loading_ms",
		"ledger_write_ms",
		"output_ms",
		"projection_ms",
		"reconcile_ms",
		"reserve_ms",
		"setup_ms",
		"teardown_ms",
	}
	if !reflect.DeepEqual(gotKeys, wantKeys) {
		t.Fatalf("raw timing keys = %v, want %v\nraw timing: %s", gotKeys, wantKeys, rawTiming)
	}

	var strict TimingBreakdown
	dec := json.NewDecoder(bytes.NewReader(rawTiming))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&strict); err != nil {
		t.Fatalf("strict decode of raw timing failed: %v\nraw: %s", err, rawTiming)
	}

	ev, err := ParseEvent(rawCompletedLine)
	if err != nil {
		t.Fatalf("ParseEvent failed on real run_completed: %v", err)
	}
	if ev.Timing == nil {
		t.Fatalf("ParseEvent returned nil Timing")
	}
	if *ev.Timing != strict {
		t.Fatalf("ParseEvent Timing = %+v, strict decode = %+v", *ev.Timing, strict)
	}

	additiveSum := strict.DataLoadingMs +
		strict.SetupMs +
		strict.ProjectionMs +
		strict.ReconcileMs +
		strict.OutputMs +
		strict.TeardownMs
	if ev.ElapsedMs < 0 || additiveSum > uint64(ev.ElapsedMs) {
		t.Fatalf("additive phase sum %d exceeds elapsed_ms %d (timing=%+v)", additiveSum, ev.ElapsedMs, strict)
	}
	if strict.ReserveMs > strict.ProjectionMs {
		t.Fatalf("reserve_ms (%d) exceeds projection_ms (%d)", strict.ReserveMs, strict.ProjectionMs)
	}
	if strict.LedgerWriteMs > strict.OutputMs {
		t.Fatalf("ledger_write_ms (%d) exceeds output_ms (%d)", strict.LedgerWriteMs, strict.OutputMs)
	}
}

func TestParseEventRunCompletedReconciliationModes(t *testing.T) {
	line := []byte(`{
		"type": "run_completed",
		"run_id": "run-rec-mode",
		"status": "completed",
		"elapsed_ms": 100,
		"reconciliation_mode": "inline_invariants",
		"family_reconciliation_modes": {
			"population": {"effective": "full_audit", "inline_unavailable": true},
			"accounting": {"effective": "full_audit", "inline_unavailable": true}
		}
	}`)
	ev, err := ParseEvent(line)
	if err != nil {
		t.Fatalf("ParseEvent failed: %v", err)
	}
	if ev.ReconciliationMode != "inline_invariants" {
		t.Fatalf("ReconciliationMode = %q, want inline_invariants", ev.ReconciliationMode)
	}
	if len(ev.FamilyReconciliationModes) != 2 {
		t.Fatalf("len(FamilyReconciliationModes) = %d, want 2", len(ev.FamilyReconciliationModes))
	}
	var fam struct {
		Effective         string `json:"effective"`
		InlineUnavailable bool   `json:"inline_unavailable"`
	}
	if err := json.Unmarshal(ev.FamilyReconciliationModes["population"], &fam); err != nil {
		t.Fatalf("unmarshal population mode: %v", err)
	}
	if fam.Effective != "full_audit" || !fam.InlineUnavailable {
		t.Fatalf("unexpected population mode: %+v", fam)
	}
}
