package engine

import (
	"bytes"
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func writeMockServeJobsScript(t *testing.T, body string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}
	scriptPath := filepath.Join(t.TempDir(), "mock-engine.sh")
	script := "#!/bin/sh\n" + body + "\n"
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write mock script: %v", err)
	}
	return scriptPath
}

func TestWarmPool_ReusesPIDIsolatesStderrAndFiltersControlEvents(t *testing.T) {
	scriptPath := writeMockServeJobsScript(t, `
if [ "$1" != "serve-jobs" ]; then
  echo "expected serve-jobs subcommand, got $1" >&2
  exit 2
fi
pid=$$
printf '{"type":"worker_ready","protocol_version":1,"stderr_fence":true,"pid":%d}\n' "$pid"
job_num=0
while IFS= read -r line; do
  [ -z "$line" ] && continue
  job_num=$((job_num + 1))
  fence=$(printf '%s' "$line" | sed -n 's/.*"stderr_fence":"\([^"]*\)".*/\1/p')
  printf 'stderr-job-%d\n' "$job_num" >&2
  printf '{"type":"run_started","run_id":"run-%d","total_policies":2,"total_blocks":1}\n' "$job_num"
  if [ -n "$fence" ]; then
    printf '\036__RIPS_STDERR_END__:%s\n' "$fence" >&2
  fi
  if [ "$job_num" -eq 1 ]; then
    printf '{"type":"run_completed","run_id":"run-%d","status":"completed","total_policies":2,"successful_policies":2}\n' "$job_num"
    printf '{"type":"job_done","job_id":"job-%d","exit_code":0,"cache_hit":false}\n' "$job_num"
  else
    printf '{"type":"validation_error","message":"bad input %d"}\n' "$job_num"
    printf '{"type":"job_done","job_id":"job-%d","exit_code":1,"cache_hit":true}\n' "$job_num"
  fi
done
`)

	pool := NewWarmPool(scriptPath, 1)
	defer pool.Close()

	var pids []int
	for i := 1; i <= 3; i++ {
		var seen []EventType
		var gotPID int
		res, err := pool.Run(context.Background(), WarmJobRequest{
			Command: "run",
			Config:  fmt.Sprintf("cfg-%d.json", i),
			DataDir: "data",
			JobID:   fmt.Sprintf("job-%d", i),
		}, func(pid int) {
			gotPID = pid
		}, func(ev *ProgressEvent) {
			seen = append(seen, ev.Type)
		})
		if err != nil {
			t.Fatalf("Run #%d failed: %v", i, err)
		}
		for _, typ := range seen {
			if typ == EventWorkerReady || typ == EventJobDone {
				t.Fatalf("control event %q leaked to onEvent callback", typ)
			}
		}
		if len(seen) != 2 {
			t.Fatalf("Run #%d saw %d events, want 2: %v", i, len(seen), seen)
		}
		if i == 1 {
			if res.ExitStatus != ExitSuccess {
				t.Fatalf("Run #1 ExitStatus = %d, want 0", res.ExitStatus)
			}
			if res.FinalEvent == nil || res.FinalEvent.Type != EventRunCompleted {
				t.Fatalf("Run #1 FinalEvent = %+v, want run_completed", res.FinalEvent)
			}
		} else {
			if res.ExitStatus != ExitValidationError {
				t.Fatalf("Run #%d ExitStatus = %d, want 1", i, res.ExitStatus)
			}
			wantStderr := fmt.Sprintf("stderr-job-%d", i)
			if !strings.Contains(res.Stderr, wantStderr) {
				t.Fatalf("Run #%d Stderr = %q, missing %q", i, res.Stderr, wantStderr)
			}
			prevStderr := fmt.Sprintf("stderr-job-%d", i-1)
			if strings.Contains(res.Stderr, prevStderr) {
				t.Fatalf("Run #%d Stderr %q leaked previous job stderr %q", i, res.Stderr, prevStderr)
			}
		}
		pids = append(pids, gotPID)
	}

	if pids[0] == 0 || pids[0] != pids[1] || pids[1] != pids[2] {
		t.Fatalf("expected identical warm PID across all 3 runs, got %v", pids)
	}
}

func TestWarmPool_CrashRecoveryReadsPanicFileAndRespawns(t *testing.T) {
	scriptPath := writeMockServeJobsScript(t, `
printf '{"type":"worker_ready","protocol_version":1,"pid":%d}\n' "$$"
while IFS= read -r line; do
  [ -z "$line" ] && continue
  if printf '%s' "$line" | grep -q '"crash-job"'; then
    out_dir=$(printf '%s' "$line" | sed -n 's/.*"output_dir":"\([^"]*\)".*/\1/p')
    mkdir -p "$out_dir/runs"
    printf '{"run_id":"crash-job","occurred_at":"2026-11-28T00:00:00Z","message":"boom in hotloop","location":"inner.rs:42"}' > "$out_dir/runs/crash-job_panic.json"
    printf 'fatal: panicked at boom\n' >&2
    exit 2
  fi
  printf '{"type":"run_completed","run_id":"ok-run","status":"completed"}\n'
  printf '{"type":"job_done","job_id":"recover-job","exit_code":0,"cache_hit":false}\n'
done
`)

	pool := NewWarmPool(scriptPath, 1)
	defer pool.Close()

	outDir := t.TempDir()
	var crashPID int
	crashRes, err := pool.Run(context.Background(), WarmJobRequest{
		Command:   "run",
		Config:    "cfg.json",
		DataDir:   "data",
		OutputDir: outDir,
		JobID:     "crash-job",
	}, func(pid int) { crashPID = pid }, nil)
	if err != nil {
		t.Fatalf("crash Run returned unexpected err: %v", err)
	}
	if crashRes.ExitStatus != ExitStatus(2) {
		t.Fatalf("crash ExitStatus = %d, want 2", crashRes.ExitStatus)
	}
	if crashRes.PanicInfo == nil || crashRes.PanicInfo.Message != "boom in hotloop" {
		t.Fatalf("expected PanicInfo from panic file, got %+v", crashRes.PanicInfo)
	}
	if !strings.Contains(crashRes.Stderr, "panicked at boom") {
		t.Fatalf("expected stderr captured on crash, got %q", crashRes.Stderr)
	}

	var recoverPID int
	okRes, err := pool.Run(context.Background(), WarmJobRequest{
		Command:   "run",
		Config:    "cfg.json",
		DataDir:   "data",
		OutputDir: outDir,
		JobID:     "recover-job",
	}, func(pid int) { recoverPID = pid }, nil)
	if err != nil {
		t.Fatalf("recovery Run failed: %v", err)
	}
	if okRes.ExitStatus != ExitSuccess {
		t.Fatalf("recovery ExitStatus = %d, want 0", okRes.ExitStatus)
	}
	if recoverPID == 0 || recoverPID == crashPID {
		t.Fatalf("expected fresh worker PID after crash (crash=%d, recover=%d)", crashPID, recoverPID)
	}
}

func TestWarmPool_CancelKillsProcessGroupAndRespawns(t *testing.T) {
	tmp := t.TempDir()
	marker := filepath.Join(tmp, "term.marker")
	scriptPath := writeMockServeJobsScript(t, fmt.Sprintf(`
printf '{"type":"worker_ready","protocol_version":1,"pid":%%d}\n' "$$"
while IFS= read -r line; do
  [ -z "$line" ] && continue
  if printf '%%s' "$line" | grep -q '"slow-job"'; then
    trap 'touch %q; exit 0' TERM
    printf '{"type":"run_started","run_id":"slow","total_policies":1,"total_blocks":1}\n'
    while true; do sleep 0.05; done
  fi
  printf '{"type":"run_completed","run_id":"fast","status":"completed"}\n'
  printf '{"type":"job_done","job_id":"fast-job","exit_code":0,"cache_hit":false}\n'
done
`, marker))

	pool := NewWarmPool(scriptPath, 1)
	defer pool.Close()

	jobCtx, cancel := context.WithCancel(context.Background())
	started := make(chan int, 1)
	doneCh := make(chan error, 1)
	var slowPID int

	go func() {
		res, err := pool.Run(jobCtx, WarmJobRequest{
			Command: "run",
			Config:  "cfg.json",
			DataDir: "data",
			JobID:   "slow-job",
		}, func(pid int) {
			started <- pid
		}, nil)
		if err != nil {
			doneCh <- err
			return
		}
		if res.ExitStatus == ExitSuccess {
			doneCh <- fmt.Errorf("expected cancelled job not to exit 0")
			return
		}
		doneCh <- nil
	}()

	slowPID = <-started
	// Give the shell loop a moment to start sleeping before SIGTERM.
	time.Sleep(50 * time.Millisecond)
	cancel()

	select {
	case err := <-doneCh:
		if err != nil {
			t.Fatalf("cancelled job error: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for cancelled warm job to return")
	}

	var fastPID int
	res, err := pool.Run(context.Background(), WarmJobRequest{
		Command: "run",
		Config:  "cfg.json",
		DataDir: "data",
		JobID:   "fast-job",
	}, func(pid int) { fastPID = pid }, nil)
	if err != nil {
		t.Fatalf("post-cancel Run failed: %v", err)
	}
	if res.ExitStatus != ExitSuccess {
		t.Fatalf("post-cancel ExitStatus = %d, want 0", res.ExitStatus)
	}
	if fastPID == 0 || fastPID == slowPID {
		t.Fatalf("expected fresh worker PID after cancel (slow=%d, fast=%d)", slowPID, fastPID)
	}
}

func TestWarmPool_RealEngineReusesPIDAndCachesTables(t *testing.T) {
	// Resolve workspace root relative to rips-server/internal/engine.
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

	pool := NewWarmPool(bin, 1)
	defer pool.Close()

	outDir := t.TempDir()
	var pids []int
	var loadMs []uint64
	for i := 1; i <= 3; i++ {
		var gotPID int
		res, err := pool.Run(context.Background(), WarmJobRequest{
			Command:   "run",
			Config:    cfgPath,
			DataDir:   dataDir,
			OutputDir: outDir,
			JobID:     fmt.Sprintf("real-warm-%d", i),
			DryRun:    true,
		}, func(pid int) { gotPID = pid }, nil)
		if err != nil {
			t.Fatalf("real Run #%d failed: %v", i, err)
		}
		if res.ExitStatus != ExitSuccess {
			t.Fatalf("real Run #%d ExitStatus = %d, stderr=%s", i, res.ExitStatus, res.Stderr)
		}
		if res.FinalEvent == nil || res.FinalEvent.Timing == nil {
			t.Fatalf("real Run #%d missing FinalEvent Timing: %+v", i, res.FinalEvent)
		}
		pids = append(pids, gotPID)
		loadMs = append(loadMs, res.FinalEvent.Timing.DataLoadingMs)
	}

	if pids[0] == 0 || pids[0] != pids[1] || pids[1] != pids[2] {
		t.Fatalf("expected same PID across warm engine runs, got %v", pids)
	}
	t.Logf("real engine PID=%d DataLoadingMs across 3 runs: %v", pids[0], loadMs)
	if loadMs[1] >= loadMs[0] || loadMs[2] >= loadMs[0] {
		t.Fatalf("expected warm DataLoadingMs (%d, %d) < cold (%d)", loadMs[1], loadMs[2], loadMs[0])
	}
}

func TestWarmPool_MidJobCrashWithPanicFileDoesNotRetry(t *testing.T) {
	tmp := t.TempDir()
	invocations := filepath.Join(tmp, "invocations.log")
	scriptPath := writeMockServeJobsScript(t, fmt.Sprintf(`
printf '{"type":"worker_ready","protocol_version":1,"pid":%%d}\n' "$$"
while IFS= read -r line; do
  [ -z "$line" ] && continue
  if printf '%%s' "$line" | grep -q '"mid-panic-job"'; then
    echo "invoked" >> %q
    out_dir=$(printf '%%s' "$line" | sed -n 's/.*"output_dir":"\([^"]*\)".*/\1/p')
    mkdir -p "$out_dir/runs"
    printf '{"run_id":"mid-panic-job","occurred_at":"2026-11-28T00:00:00Z","message":"mid-run panic","location":"alm.rs:99"}' > "$out_dir/runs/mid-panic-job_panic.json"
    printf '{"type":"phase","phase":"projection","message":"started"}\n'
    exit 2
  fi
  printf '{"type":"run_completed","run_id":"warm-init","status":"completed"}\n'
  printf '{"type":"job_done","job_id":"warm-init","exit_code":0,"cache_hit":false}\n'
done
`, invocations))

	pool := NewWarmPool(scriptPath, 1)
	defer pool.Close()

	// Warm one idle worker first so fromIdle == true on the second job.
	initRes, err := pool.Run(context.Background(), WarmJobRequest{
		Command: "run",
		Config:  "cfg.json",
		DataDir: "data",
		JobID:   "warm-init",
	}, nil, nil)
	if err != nil || initRes.ExitStatus != ExitSuccess {
		t.Fatalf("warmup failed: res=%+v err=%v", initRes, err)
	}

	outDir := filepath.Join(tmp, "out")
	var phases []string
	crashRes, err := pool.Run(context.Background(), WarmJobRequest{
		Command:   "run",
		Config:    "cfg.json",
		DataDir:   "data",
		OutputDir: outDir,
		JobID:     "mid-panic-job",
	}, nil, func(ev *ProgressEvent) {
		if ev.Type == EventPhase {
			phases = append(phases, ev.Phase)
		}
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if crashRes.ExitStatus == ExitSuccess {
		t.Fatalf("expected non-zero exit status on panic, got 0")
	}
	if crashRes.PanicInfo == nil || crashRes.PanicInfo.Message != "mid-run panic" {
		t.Fatalf("expected PanicInfo to be captured, got %+v", crashRes.PanicInfo)
	}
	if len(phases) != 1 {
		t.Fatalf("expected 1 phase event (no duplicate retry), got %d (%v)", len(phases), phases)
	}
	raw, err := os.ReadFile(invocations)
	if err != nil {
		t.Fatalf("read invocations: %v", err)
	}
	if got := len(strings.Split(strings.TrimSpace(string(raw)), "\n")); got != 1 {
		t.Fatalf("expected crash job to run once without retry, ran %d times", got)
	}
}

func TestWarmPool_RespawnsWhenEngineBinaryChanges(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}
	binPath := filepath.Join(t.TempDir(), "mock-engine.sh")
	writeScript := func(marker string) {
		body := fmt.Sprintf(`#!/bin/sh
printf '{"type":"worker_ready","protocol_version":1,"pid":%%d}\n' "$$"
while IFS= read -r line; do
  [ -z "$line" ] && continue
  printf '{"type":"phase","phase":"%s"}\n'
  printf '{"type":"run_completed","run_id":"r","status":"completed"}\n'
  printf '{"type":"job_done","job_id":"j","exit_code":0,"cache_hit":false}\n'
done
`, marker)
		if err := os.WriteFile(binPath, []byte(body), 0o755); err != nil {
			t.Fatalf("write script: %v", err)
		}
	}
	writeScript("v1")

	pool := NewWarmPool(binPath, 1)
	defer pool.Close()

	runOnce := func(jobID string) (int, string) {
		var pid int
		var phase string
		res, err := pool.Run(context.Background(), WarmJobRequest{
			Command: "run",
			Config:  "cfg.json",
			DataDir: "data",
			JobID:   jobID,
		}, func(p int) { pid = p }, func(ev *ProgressEvent) {
			if ev.Type == EventPhase {
				phase = ev.Phase
			}
		})
		if err != nil || res.ExitStatus != ExitSuccess {
			t.Fatalf("%s failed: res=%+v err=%v", jobID, res, err)
		}
		return pid, phase
	}

	pid1, phase1 := runOnce("j1")
	if phase1 != "v1" {
		t.Fatalf("first phase = %q, want v1", phase1)
	}

	// Replace the binary atomically on disk (new inode + mtime + different length).
	tmpNew := binPath + ".new"
	newBody := `#!/bin/sh
printf '{"type":"worker_ready","protocol_version":1,"pid":%d}\n' "$$"
while IFS= read -r line; do
  [ -z "$line" ] && continue
  printf '{"type":"phase","phase":"v2-rebuilt"}\n'
  printf '{"type":"run_completed","run_id":"r","status":"completed"}\n'
  printf '{"type":"job_done","job_id":"j","exit_code":0,"cache_hit":false}\n'
done
`
	if err := os.WriteFile(tmpNew, []byte(newBody), 0o755); err != nil {
		t.Fatalf("write new script: %v", err)
	}
	if err := os.Rename(tmpNew, binPath); err != nil {
		t.Fatalf("rename script: %v", err)
	}

	pid2, phase2 := runOnce("j2")
	if phase2 != "v2-rebuilt" {
		t.Fatalf("rebuilt binary should run v2-rebuilt, got %q", phase2)
	}
	if pid2 == 0 || pid2 == pid1 {
		t.Fatalf("expected fresh worker PID after binary rebuild (pid1=%d, pid2=%d)", pid1, pid2)
	}
}

func TestWarmPool_RealEngineMatchesFreshProcess(t *testing.T) {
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

	// 1. Fresh one-shot subprocess (`rips-engine run --dry-run`).
	freshOut := t.TempDir()
	cmd := exec.Command(bin, "run", "--config", cfgPath, "--data-dir", dataDir, "--output-dir", freshOut, "--dry-run", "--job-id", "fresh-parity")
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatalf("stdout pipe: %v", err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatalf("start fresh rips-engine: %v", err)
	}
	var freshFinal *ProgressEvent
	freshMonths := make(map[string]*ProgressEvent)
	if scanErr := ScanEvents(stdout, func(ev *ProgressEvent) {
		if ev.Type == EventRunCompleted {
			freshFinal = ev
		} else if ev.Type == EventBlockMonthResult && ev.Month != nil {
			key := fmt.Sprintf("%s/%d", ev.BlockID, *ev.Month)
			freshMonths[key] = ev
		}
	}); scanErr != nil {
		t.Fatalf("scan fresh stdout: %v", scanErr)
	}
	if err := cmd.Wait(); err != nil {
		t.Fatalf("fresh engine wait: %v", err)
	}
	if freshFinal == nil || len(freshMonths) == 0 {
		t.Fatalf("fresh run missing final or monthly events (final=%v months=%d)", freshFinal, len(freshMonths))
	}

	// 2. Pooled cold + warm runs via WarmPool.
	pool := NewWarmPool(bin, 1)
	defer pool.Close()
	warmOut := t.TempDir()
	for i := 1; i <= 2; i++ {
		warmMonths := make(map[string]*ProgressEvent)
		res, err := pool.Run(context.Background(), WarmJobRequest{
			Command:   "run",
			Config:    cfgPath,
			DataDir:   dataDir,
			OutputDir: warmOut,
			JobID:     fmt.Sprintf("warm-parity-%d", i),
			DryRun:    true,
		}, nil, func(ev *ProgressEvent) {
			if ev.Type == EventBlockMonthResult && ev.Month != nil {
				key := fmt.Sprintf("%s/%d", ev.BlockID, *ev.Month)
				warmMonths[key] = ev
			}
		})
		if err != nil || res.ExitStatus != ExitSuccess || res.FinalEvent == nil {
			t.Fatalf("warm run #%d failed: res=%+v err=%v", i, res, err)
		}
		if res.FinalEvent.SuccessfulPolicies != freshFinal.SuccessfulPolicies ||
			res.FinalEvent.BlocksProcessed != freshFinal.BlocksProcessed {
			t.Fatalf("warm run #%d summary mismatch: got (%d, %d) vs fresh (%d, %d)",
				i, res.FinalEvent.SuccessfulPolicies, res.FinalEvent.BlocksProcessed,
				freshFinal.SuccessfulPolicies, freshFinal.BlocksProcessed)
		}
		if len(warmMonths) != len(freshMonths) {
			t.Fatalf("warm run #%d month count %d != fresh %d", i, len(warmMonths), len(freshMonths))
		}
		for key, fm := range freshMonths {
			wm, ok := warmMonths[key]
			if !ok {
				t.Fatalf("warm run #%d missing block/month key %q", i, key)
			}
			if *wm.TotalAccountValue != *fm.TotalAccountValue ||
				*wm.NetCashFlow != *fm.NetCashFlow ||
				*wm.PolicyLoans != *fm.PolicyLoans {
				t.Fatalf("warm run #%d %s numeric drift: AV=(%v vs %v) NCF=(%v vs %v) Loans=(%v vs %v)",
					i, key, *wm.TotalAccountValue, *fm.TotalAccountValue,
					*wm.NetCashFlow, *fm.NetCashFlow,
					*wm.PolicyLoans, *fm.PolicyLoans)
			}
		}
	}
}

func findNewestRipsEngine(repoRoot string) string {
	bin, _ := FindCompiledBinary(repoRoot)
	return bin
}

func TestSwappableTailWriter_SplitsFenceAcrossArbitraryChunks(t *testing.T) {
	var forwarded bytes.Buffer
	w := &swappableTailWriter{sink: &forwarded}

	tail1 := &TailBuffer{Cap: 4096}
	done1 := w.BeginJob(tail1, "tok-1")

	// Include a non-fence 0x1e byte, partial line without newline before the fence,
	// and bytes arriving after the fence in the same logical stream.
	stream := "line-a\nraw\x1enot-fence\nno-newline" +
		stderrFencePrefix + "tok-1\n" +
		"after-fence\n"

	// Feed 1 byte at a time to stress every possible pipe read boundary.
	for i := 0; i < len(stream); i++ {
		if _, err := w.Write([]byte{stream[i]}); err != nil {
			t.Fatalf("Write byte %d: %v", i, err)
		}
	}

	select {
	case <-done1:
	default:
		t.Fatal("fenceDone channel did not close after fence token")
	}

	wantTail := "line-a\nraw\x1enot-fence\nno-newline"
	if got := tail1.String(); got != wantTail {
		t.Fatalf("tail1 = %q, want %q", got, wantTail)
	}
	wantForwarded := wantTail + "after-fence\n"
	if got := forwarded.String(); got != wantForwarded {
		t.Fatalf("forwarded = %q, want %q (sentinel must be stripped)", got, wantForwarded)
	}
	if strings.Contains(forwarded.String(), stderrFencePrefix) {
		t.Fatalf("forwarded stderr leaked fence sentinel: %q", forwarded.String())
	}
}

func TestWarmPool_StderrFenceIsolatesRapidSuccessAndFailureJobs(t *testing.T) {
	scriptPath := writeMockServeJobsScript(t, `
printf '{"type":"worker_ready","protocol_version":1,"stderr_fence":true,"pid":%d}\n' "$$"
job_num=0
while IFS= read -r line; do
  [ -z "$line" ] && continue
  job_num=$((job_num + 1))
  fence=$(printf '%s' "$line" | sed -n 's/.*"stderr_fence":"\([^"]*\)".*/\1/p')
  # Emit multi-line stderr both on succeeding and failing jobs.
  printf 'diag-job-%d-a\ndiag-job-%d-b\n' "$job_num" "$job_num" >&2
  printf '\036__RIPS_STDERR_END__:%s\n' "$fence" >&2
  code=$((job_num % 2))
  printf '{"type":"job_done","job_id":"j-%d","exit_code":%d,"cache_hit":true}\n' "$job_num" "$code"
done
`)

	pool := NewWarmPool(scriptPath, 1)
	defer pool.Close()

	var firstPID int
	for i := 1; i <= 20; i++ {
		var pid int
		res, err := pool.Run(context.Background(), WarmJobRequest{
			Command: "run",
			Config:  "cfg.json",
			DataDir: "data",
			JobID:   fmt.Sprintf("j-%d", i),
		}, func(p int) { pid = p }, nil)
		if err != nil {
			t.Fatalf("job %d failed: %v", i, err)
		}
		if firstPID == 0 {
			firstPID = pid
		} else if pid != firstPID {
			t.Fatalf("job %d ran on pid %d, want reused %d", i, pid, firstPID)
		}
		want := fmt.Sprintf("diag-job-%d-a\ndiag-job-%d-b\n", i, i)
		if res.Stderr != want {
			t.Fatalf("job %d stderr = %q, want exact %q", i, res.Stderr, want)
		}
	}
}

func TestWarmPool_EscalatesToSIGKILLWhenProcessIgnoresSIGTERM(t *testing.T) {
	origGrace := warmKillGraceTimeout
	warmKillGraceTimeout = 150 * time.Millisecond
	defer func() { warmKillGraceTimeout = origGrace }()

	// Worker traps SIGTERM, reads one job request, closes stdout early (triggering
	// the abnormal-exit path after stopWatch closes), and loops indefinitely.
	scriptPath := writeMockServeJobsScript(t, `
trap '' TERM
printf '{"type":"worker_ready","protocol_version":1,"pid":%d}\n' "$$"
IFS= read -r line
printf 'hanging-after-stdout-close\n' >&2
exec 1>&-
while true; do
  sleep 1
done
`)

	pool := NewWarmPool(scriptPath, 1)
	defer pool.Close()

	done := make(chan struct{})
	var (
		res *RunResult
		err error
	)
	go func() {
		res, err = pool.Run(context.Background(), WarmJobRequest{
			Command: "run",
			Config:  "cfg.json",
			DataDir: "data",
			JobID:   "sigterm-ignored-job",
		}, nil, nil)
		close(done)
	}()

	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatalf("WarmPool.Run blocked indefinitely waiting on SIGTERM-ignoring process instead of escalating to SIGKILL")
	}
	if err != nil {
		t.Fatalf("unexpected Run error: %v", err)
	}
	if res == nil || res.ExitStatus == ExitSuccess {
		t.Fatalf("expected non-zero ExitStatus after SIGKILL escalation, got %+v", res)
	}
	if !strings.Contains(res.Stderr, "hanging-after-stdout-close") {
		t.Errorf("expected captured stderr before SIGKILL, got %q", res.Stderr)
	}
}
