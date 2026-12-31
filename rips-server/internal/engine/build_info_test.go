package engine

import (
	"context"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
)

func TestSubcommandForJobType(t *testing.T) {
	cases := map[string]string{
		"":           "run",
		"projection": "run",
		"scenario":   "run-scenarios",
		"dirsa":      "run-dirsa",
		"unknown":    "run",
	}
	for jobType, want := range cases {
		if got := SubcommandForJobType(jobType); got != want {
			t.Errorf("SubcommandForJobType(%q) = %q, want %q", jobType, got, want)
		}
	}
}

func TestBuildSubprocessArgs(t *testing.T) {
	maxScen := 42
	got := BuildSubprocessArgs("run-scenarios", "/tmp/cfg.json", "/data", "/out", "job-1", "/scen", &maxScen)
	want := []string{
		"run-scenarios",
		"--config", "/tmp/cfg.json",
		"--data-dir", "/data",
		"--output-dir", "/out",
		"--job-id", "job-1",
		"--scenario-dir", "/scen",
		"--max-scenarios", "42",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("BuildSubprocessArgs(run-scenarios) = %v, want %v", got, want)
	}

	// Non-scenario subcommands must ignore scenario-specific flags.
	gotProj := BuildSubprocessArgs("run", "/tmp/cfg.json", "/data", "/out", "job-2", "/scen", &maxScen)
	wantProj := []string{
		"run",
		"--config", "/tmp/cfg.json",
		"--data-dir", "/data",
		"--output-dir", "/out",
		"--job-id", "job-2",
	}
	if !reflect.DeepEqual(gotProj, wantProj) {
		t.Fatalf("BuildSubprocessArgs(run) = %v, want %v", gotProj, wantProj)
	}
}

func TestProbeBuildInfo(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fixture uses POSIX /bin/sh")
	}
	dir := t.TempDir()

	okBin := filepath.Join(dir, "fake-engine-ok")
	if err := os.WriteFile(okBin, []byte("#!/bin/sh\necho '{\"version\":\"1.2.3\",\"git_sha\":\"abc123\"}'\n"), 0o755); err != nil {
		t.Fatalf("write fake engine: %v", err)
	}
	var got struct {
		Version string `json:"version"`
		GitSHA  string `json:"git_sha"`
	}
	if err := ProbeBuildInfo(okBin, &got); err != nil {
		t.Fatalf("ProbeBuildInfo(ok) unexpected error: %v", err)
	}
	if got.Version != "1.2.3" || got.GitSHA != "abc123" {
		t.Fatalf("ProbeBuildInfo(ok) = %+v, want version=1.2.3 git_sha=abc123", got)
	}

	badJSONBin := filepath.Join(dir, "fake-engine-badjson")
	if err := os.WriteFile(badJSONBin, []byte("#!/bin/sh\necho 'not-json'\n"), 0o755); err != nil {
		t.Fatalf("write fake badjson engine: %v", err)
	}
	if err := ProbeBuildInfo(badJSONBin, &got); err == nil || !strings.Contains(err.Error(), "parse version json") {
		t.Fatalf("ProbeBuildInfo(badjson) err = %v, want parse version json error", err)
	}

	failBin := filepath.Join(dir, "fake-engine-fail")
	if err := os.WriteFile(failBin, []byte("#!/bin/sh\nexit 1\n"), 0o755); err != nil {
		t.Fatalf("write fake fail engine: %v", err)
	}
	if err := ProbeBuildInfo(failBin, &got); err == nil || !strings.Contains(err.Error(), "version --json") {
		t.Fatalf("ProbeBuildInfo(fail) err = %v, want command error", err)
	}
}

func TestRunPreparedConfig_PreservePanicFile(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fixture uses POSIX /bin/sh")
	}
	dir := t.TempDir()
	outDir := filepath.Join(dir, "out")
	runsDir := filepath.Join(outDir, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}

	// Fake engine writes a panic JSON file into $RIPS_PANIC_DIR and exits non-zero.
	fakeBin := filepath.Join(dir, "fake-engine-panic")
	script := `#!/bin/sh
mkdir -p "$RIPS_PANIC_DIR"
printf '{"message":"boom","location":"src/lib.rs:1","backtrace":"bt"}' > "$RIPS_PANIC_DIR/${RIPS_RUN_ID}_panic.json"
echo "stderr boom" >&2
exit 2
`
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake panic engine: %v", err)
	}

	r := &Runner{
		EngineBinary: fakeBin,
		DataDir:      dir,
		OutputDir:    outDir,
	}

	// PreservePanicFile: true must leave the panic file on disk (remote worker uploads it).
	res, err := r.RunPreparedConfig(context.Background(), PreparedRunRequest{
		JobID:             "job-keep",
		ConfigPath:        filepath.Join(dir, "cfg.json"),
		PreservePanicFile: true,
	}, nil, nil)
	if err != nil {
		t.Fatalf("RunPreparedConfig(keep) err = %v", err)
	}
	if res.ExitStatus != ExitRuntimeError || res.PanicInfo == nil || res.PanicInfo.Message != "boom" {
		t.Fatalf("RunPreparedConfig(keep) res = %+v, want exit=2 and PanicInfo.Message=boom", res)
	}
	if _, statErr := os.Stat(filepath.Join(runsDir, "job-keep_panic.json")); statErr != nil {
		t.Fatalf("expected preserved panic file to remain on disk: %v", statErr)
	}

	// PreservePanicFile: false must consume/remove the panic file (local runner).
	res2, err := r.RunPreparedConfig(context.Background(), PreparedRunRequest{
		JobID:             "job-remove",
		ConfigPath:        filepath.Join(dir, "cfg.json"),
		PreservePanicFile: false,
	}, nil, nil)
	if err != nil {
		t.Fatalf("RunPreparedConfig(remove) err = %v", err)
	}
	if res2.ExitStatus != ExitRuntimeError || res2.PanicInfo == nil || res2.PanicInfo.Message != "boom" {
		t.Fatalf("RunPreparedConfig(remove) res = %+v, want exit=2 and PanicInfo.Message=boom", res2)
	}
	if _, statErr := os.Stat(filepath.Join(runsDir, "job-remove_panic.json")); !os.IsNotExist(statErr) {
		t.Fatalf("expected consumed panic file to be removed, stat err = %v", statErr)
	}
}
