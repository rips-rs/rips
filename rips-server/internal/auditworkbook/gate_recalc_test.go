package auditworkbook

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestRecalcWorkbook_EnforcesTimeoutAndCleansProfileDir(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell stub skipped on Windows")
	}

	origTimeout := sofficeRecalcTimeout
	sofficeRecalcTimeout = 150 * time.Millisecond
	defer func() { sofficeRecalcTimeout = origTimeout }()

	tmp := t.TempDir()
	workbook := filepath.Join(tmp, "sample.xlsx")
	if err := os.WriteFile(workbook, []byte("placeholder"), 0o600); err != nil {
		t.Fatalf("write workbook: %v", err)
	}

	// 1. Hanging soffice binary must time out promptly and remove its .lo-profile-* dir.
	hangScript := filepath.Join(tmp, "hang-soffice.sh")
	if err := os.WriteFile(hangScript, []byte("#!/bin/sh\nsleep 30\n"), 0o755); err != nil {
		t.Fatalf("write hang script: %v", err)
	}
	outDirTimeout := filepath.Join(tmp, "out-timeout")
	start := time.Now()
	_, err := RecalcWorkbook(hangScript, workbook, outDirTimeout)
	elapsed := time.Since(start)
	if err == nil {
		t.Fatalf("expected timeout error from hanging soffice")
	}
	if !strings.Contains(err.Error(), "timed out") {
		t.Errorf("error = %q, want mention of timed out", err.Error())
	}
	if elapsed > 3*time.Second {
		t.Errorf("RecalcWorkbook took %v, expected prompt timeout", elapsed)
	}
	assertNoLOProfiles(t, outDirTimeout)

	// 2. Exit-81 first-run retry succeeds and cleans up its .lo-profile-* dir.
	sofficeRecalcTimeout = 5 * time.Second
	retryScript := filepath.Join(tmp, "retry81-soffice.sh")
	marker := filepath.Join(tmp, "seen-81")
	script := "#!/bin/sh\n" +
		"if [ ! -f '" + marker + "' ]; then\n" +
		"  touch '" + marker + "'\n" +
		"  exit 81\n" +
		"fi\n" +
		"outdir=''\n" +
		"while [ $# -gt 0 ]; do\n" +
		"  case \"$1\" in\n" +
		"    --outdir) outdir=\"$2\"; shift 2 ;;\n" +
		"    *) last=\"$1\"; shift ;;\n" +
		"  esac\n" +
		"done\n" +
		"cp \"$last\" \"$outdir/\"\n"
	if err := os.WriteFile(retryScript, []byte(script), 0o755); err != nil {
		t.Fatalf("write retry script: %v", err)
	}
	outDirOK := filepath.Join(tmp, "out-ok")
	converted, err := RecalcWorkbook(retryScript, workbook, outDirOK)
	if err != nil {
		t.Fatalf("RecalcWorkbook(retry81) failed: %v", err)
	}
	if filepath.Base(converted) != "sample.xlsx" {
		t.Fatalf("converted = %q, want sample.xlsx", converted)
	}
	assertNoLOProfiles(t, outDirOK)
}

func assertNoLOProfiles(t *testing.T, dir string) {
	t.Helper()
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatalf("ReadDir(%s): %v", dir, err)
	}
	for _, e := range entries {
		if strings.HasPrefix(e.Name(), ".lo-profile-") {
			t.Errorf("leaked LibreOffice profile directory in %s: %s", dir, e.Name())
		}
	}
}
