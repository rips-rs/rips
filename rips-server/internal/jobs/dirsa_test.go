package jobs

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

func copyDirForJobs(t *testing.T, src, dst string) {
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
			copyDirForJobs(t, sp, dp)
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

func starterRunRootWithAirg(t *testing.T, root string, periods int, extraMappings string) (fixtureRoot, dataDir string) {
	t.Helper()
	fixtureRoot = t.TempDir()
	dataDir = filepath.Join(fixtureRoot, "data")
	copyDirForJobs(t, filepath.Join(root, "starter", "data"), dataDir)
	cfgDir := filepath.Join(fixtureRoot, "config")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatalf("mkdir config: %v", err)
	}
	pmBytes, err := os.ReadFile(filepath.Join(root, "starter", "config", "product_mappings.toml"))
	if err != nil {
		t.Fatalf("read starter product_mappings.toml: %v", err)
	}
	pmContent := string(pmBytes) + extraMappings
	if err := os.WriteFile(filepath.Join(cfgDir, "product_mappings.toml"), []byte(pmContent), 0o600); err != nil {
		t.Fatalf("write product_mappings.toml: %v", err)
	}
	scenDir := filepath.Join(dataDir, "scenarios", "airg-sample")
	if err := os.MkdirAll(scenDir, 0o755); err != nil {
		t.Fatalf("mkdir airg-sample: %v", err)
	}
	tenors := []struct {
		file string
		base float64
	}{
		{"UST_3m.csv", 0.025},
		{"UST_1y.csv", 0.030},
		{"UST_2y.csv", 0.035},
		{"UST_5y.csv", 0.042},
		{"UST_10y.csv", 0.050},
		{"UST_30y.csv", 0.060},
	}
	var hdr strings.Builder
	hdr.WriteString("Scenario")
	for p := 1; p <= periods; p++ {
		fmt.Fprintf(&hdr, ",Period%d", p)
	}
	hdr.WriteByte('\n')
	for _, tn := range tenors {
		var b strings.Builder
		b.WriteString(hdr.String())
		for s := 1; s <= 2; s++ {
			fmt.Fprintf(&b, "%d", s)
			for p := 1; p <= periods; p++ {
				fmt.Fprintf(&b, ",%.6f", tn.base+float64(s)*0.001+float64(p)*0.0001)
			}
			b.WriteByte('\n')
		}
		if err := os.WriteFile(filepath.Join(scenDir, tn.file), []byte(b.String()), 0o600); err != nil {
			t.Fatalf("write %s: %v", tn.file, err)
		}
	}
	return fixtureRoot, dataDir
}

// workspaceRoot returns the repo root, four levels up from this file
// (rips-server/internal/jobs/dirsa_test.go).
func workspaceRoot() string {
	_, thisFile, _, _ := runtime.Caller(0)
	return filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
}

// findEngineBinary returns the absolute path to a rips-engine binary, or
// skips when neither profile has one.
//
// Both target/release/rips-engine and target/debug/rips-engine are checked;
// when both exist, the one with the newer mtime wins so `make test` (`cargo
// test --workspace` followed by `go test ./...`) runs against the freshly built
// debug binary rather than an older release build. On CI, where `--release` is
// never built, the debug binary built for Rust integration tests is selected
// directly — covering the Go→engine config contract at no extra build cost.
//
// There is deliberately NO staleness pre-check here. The previous version
// walked every .rs file in the workspace and failed if any was newer than the
// binary, which meant a doc-comment edit in an unrelated crate failed these
// tests until a 28-second release rebuild. It fired three times in one session
// on changes that could not possibly affect the config surface, and twice the
// failure looked like it belonged to the change under test. The staleness
// question is now answered where it actually matters — by running the engine
// and reading the failure (see engineRunFailure) — which has no false
// positives and cannot miss a real mismatch, because the parse IS the test.
func findEngineBinary(t *testing.T) string {
	t.Helper()
	bin, err := engine.FindCompiledBinary(workspaceRoot())
	if err != nil {
		t.Fatalf("find rips-engine: %v", err)
	}
	return bin
}

// engineRunFailure reports a failed engine invocation, surfacing stderr and
// adding a stale-binary hint when the failure looks like the binary rejecting
// a config field it does not know about.
//
// This is the diagnosis the removed mtime guard was trying to provide, moved
// to the point where it can be certain instead of guessing. A stale binary
// rejects fields added since it was built, which reads as a data error about
// data that is in fact correct.
func engineRunFailure(t *testing.T, bin string, err error, out []byte) {
	t.Helper()
	var stderr string
	var exit *exec.ExitError
	if errors.As(err, &exit) {
		stderr = string(exit.Stderr)
	}
	t.Fatalf("rips-engine run failed: %v\n  binary: %s\n  stdout: %s\n  stderr: %s%s",
		err, bin, string(out), stderr, staleBinaryHint(stderr))
}

// staleBinaryHint returns the rebuild advice when engine stderr looks like a
// serde rejection of a config field, and "" otherwise.
//
// Kept pure and separate so the advice itself is testable without fabricating
// a stale binary — the one path in this file that cannot be exercised by
// running the real engine.
func staleBinaryHint(stderr string) string {
	for _, marker := range []string{"unknown field", "missing field", "invalid type", "unknown variant"} {
		if strings.Contains(stderr, marker) {
			return "\n\nThis looks like the binary rejecting a config field it does not know about — " +
				"it probably predates the field. Rebuild with `cargo build --release --bin rips-engine` " +
				"(or --bin rips-engine for debug) and re-run."
		}
	}
	return ""
}

// TestStaleBinaryHint pins the diagnosis the removed mtime guard used to give.
func TestStaleBinaryHint(t *testing.T) {
	stale := []string{
		"Error: unknown field `par_shift_bp`, expected one of `tolerance_years`, `min_scenarios`",
		"missing field `regulatory_basis`",
		"invalid type: string \"10\", expected f64",
		"unknown variant `par_shift`, expected one of `macaulay`",
	}
	for _, stderr := range stale {
		if staleBinaryHint(stderr) == "" {
			t.Errorf("expected a rebuild hint for %q", stderr)
		}
	}
	notStale := []string{
		"",
		"Error: contracts file not found: data/contracts/missing.csv",
		"thread 'main' panicked at src/main.rs:12:5",
	}
	for _, stderr := range notStale {
		if h := staleBinaryHint(stderr); h != "" {
			t.Errorf("did not expect a rebuild hint for %q, got %q", stderr, h)
		}
	}
}

// TestDirsaJobTypeRoundTrip verifies that a CreateJobRequest carrying a
// Dirsa spec survives JSON round-trip, converts cleanly through
// toEngineConfig, and produces a RunConfig that the rips-engine run-dirsa
// subcommand accepts and runs to completion.
func TestDirsaJobTypeRoundTrip(t *testing.T) {
	bin := findEngineBinary(t)

	// Locate a couple of shocks from the canned catalog by id.
	shockUp := engine.LookupShock("parallel_plus_100")
	shockDown := engine.LookupShock("parallel_minus_100")
	krd := engine.LookupShock("krd_10y_plus_25")
	if shockUp == nil || shockDown == nil || krd == nil {
		t.Fatal("expected canned shocks to be present in DirsaShockCatalog")
	}

	req := &CreateJobRequest{
		RunName:          "dirsa test",
		Owner:            "test",
		ProjectionDate:   "2026-01-01",
		ContractFile:     "inforce/starter_policies.csv",
		ContractSource:   "csv",
		Products:         []string{"TERM_20", "ul_starter"},
		ProjectionMonths: engine.IntPtr(24),
		AssetModel:       "simple",
		JobType:          "dirsa",
		Dirsa: &engine.DirsaSpec{
			BaselineCurve: "treasury_20251231",
			Shocks:        []engine.TreasuryRateShock{shockUp.Shock, shockDown.Shock, krd.Shock},
		},
	}

	// Simulate the DB round-trip: marshal the request, then unmarshal back.
	stored, err := json.Marshal(req)
	if err != nil {
		t.Fatalf("marshal CreateJobRequest: %v", err)
	}
	var roundTripped CreateJobRequest
	if err := json.Unmarshal(stored, &roundTripped); err != nil {
		t.Fatalf("unmarshal CreateJobRequest: %v", err)
	}
	if roundTripped.JobType != "dirsa" {
		t.Fatalf("job_type lost in round-trip: %q", roundTripped.JobType)
	}
	if roundTripped.Dirsa == nil || len(roundTripped.Dirsa.Shocks) != 3 {
		t.Fatalf("dirsa spec lost in round-trip: %+v", roundTripped.Dirsa)
	}

	// Build the engine RunConfig and write a temp file.
	cfg := toEngineConfig(&roundTripped)
	if cfg.Dirsa == nil || cfg.Dirsa.BaselineCurve != "treasury_20251231" {
		t.Fatalf("dirsa not propagated to RunConfig: %+v", cfg.Dirsa)
	}
	if cfg.JobType != "dirsa" {
		t.Fatalf("job_type not propagated to RunConfig: %q", cfg.JobType)
	}

	tmpPath, err := cfg.WriteTempFile("test-dirsa")
	if err != nil {
		t.Fatalf("write temp file: %v", err)
	}
	defer func() { _ = exec.Command("rm", tmpPath).Run() }()

	// Build a clean-room starter run root with synthetic AIRG scenarios.
	_, thisFile, _, _ := runtime.Caller(0)
	root := filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
	_, dataDir := starterRunRootWithAirg(t, root, 24, "")

	// Execute rips-engine run-dirsa against the temp config.
	cmd := exec.Command(bin, "run-dirsa",
		"--config", tmpPath,
		"--data-dir", dataDir,
		"--output-dir", t.TempDir(),
		"--job-id", "go-test-dirsa",
	)
	out, err := cmd.Output()
	if err != nil {
		engineRunFailure(t, bin, err, out)
	}

	// Verify the expected progress events appear in the JSON-lines stdout.
	stdout := string(out)
	requiredEvents := []string{
		`"phase":"generating_dirsa"`,
		`"phase":"dirsa_shock"`,
		`"message":"Scenario 0: parallel +100 bp"`,
		`"message":"Scenario 1: parallel -100 bp"`,
		`"message":"Scenario 2: 10Y KRD +25 bp"`,
		`"type":"run_completed"`,
		`"status":"completed"`,
	}
	for _, want := range requiredEvents {
		if !strings.Contains(stdout, want) {
			t.Errorf("expected engine stdout to contain %q, got:\n%s", want, stdout)
		}
	}
}

// TestScenarioRateShockRoundTrip verifies the modifier form: a scenario
// CreateJobRequest with a RateShock field populated from the catalog
// propagates through toEngineConfig and invokes run-scenarios with the
// shock layered onto the AIRG set.
func TestScenarioRateShockRoundTrip(t *testing.T) {
	bin := findEngineBinary(t)

	shock := engine.LookupShock("parallel_plus_100")
	if shock == nil {
		t.Fatal("expected parallel_plus_100 in DirsaShockCatalog")
	}

	req := &CreateJobRequest{
		RunName:          "scenario with rate_shock",
		Owner:            "test",
		ProjectionDate:   "2026-01-01",
		ContractFile:     "inforce/starter_policies.csv",
		ContractSource:   "csv",
		Products:         []string{"TERM_20", "ul_starter"},
		ProjectionMonths: engine.IntPtr(12),
		AssetModel:       "simple",
		JobType:          "scenario",
		ScenarioDir:      "scenarios/airg-sample",
		RateShock:        &shock.Shock,
	}

	stored, err := json.Marshal(req)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	var rt CreateJobRequest
	if err := json.Unmarshal(stored, &rt); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if rt.RateShock == nil || rt.RateShock.Label != "parallel +100 bp" {
		t.Fatalf("rate_shock lost in round-trip: %+v", rt.RateShock)
	}

	cfg := toEngineConfig(&rt)
	if cfg.RateShock == nil {
		t.Fatal("rate_shock not propagated to RunConfig")
	}

	tmpPath, err := cfg.WriteTempFile("test-scenario-shock")
	if err != nil {
		t.Fatalf("write temp: %v", err)
	}
	defer func() { _ = exec.Command("rm", tmpPath).Run() }()

	_, thisFile, _, _ := runtime.Caller(0)
	root := filepath.Dir(filepath.Dir(filepath.Dir(filepath.Dir(thisFile))))
	_, dataDir := starterRunRootWithAirg(t, root, 24, "")

	cmd := exec.Command(bin, "run-scenarios",
		"--config", tmpPath,
		"--scenario-dir", "scenarios/airg-sample",
		"--data-dir", dataDir,
		"--output-dir", t.TempDir(),
		"--job-id", "go-test-scenario-shock",
	)
	out, err := cmd.Output()
	if err != nil {
		engineRunFailure(t, bin, err, out)
	}

	stdout := string(out)
	for _, want := range []string{
		`"phase":"applying_rate_shock"`,
		`"message":"DIRSA shock: parallel +100 bp"`,
		`"type":"run_completed"`,
		`"status":"completed"`,
	} {
		if !strings.Contains(stdout, want) {
			t.Errorf("expected engine stdout to contain %q", want)
		}
	}
}
