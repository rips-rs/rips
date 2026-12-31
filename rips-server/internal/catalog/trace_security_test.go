package catalog

import (
	"os"
	"path/filepath"
	"testing"
)

func TestCatalogLoaders_SanitizeIDsAndRejectUnsafeRunID(t *testing.T) {
	outDir := t.TempDir()
	// Place a canary JSONL file outside the run's trace directory.
	canary := filepath.Join(outDir, "runs", "holding_secret.jsonl")
	if err := os.MkdirAll(filepath.Dir(canary), 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}
	if err := os.WriteFile(canary, []byte(`{"holding_id":"secret","month":1,"field":"x","value":42}`+"\n"), 0o600); err != nil {
		t.Fatalf("write canary: %v", err)
	}

	// Traversal in holdingID/blockID must be sanitized so it cannot escape run_trace/.
	recs, err := LoadHoldingTrace(outDir, "safe-run-1", "../holding_secret")
	if err != nil {
		t.Fatalf("LoadHoldingTrace sanitized lookup errored: %v", err)
	}
	if recs != nil {
		t.Fatalf("LoadHoldingTrace escaped trace directory via holdingID traversal: %+v", recs)
	}

	// Unsafe runIDs must be rejected by all disk-reading catalog loaders.
	for _, badRunID := range []string{"", "..", "../etc", "a/b", `a\b`, "run..id"} {
		if _, err := LoadBlockTrace(outDir, badRunID, "B1"); err == nil {
			t.Errorf("LoadBlockTrace(%q) expected error", badRunID)
		}
		if _, err := LoadHoldingTrace(outDir, badRunID, "H1"); err == nil {
			t.Errorf("LoadHoldingTrace(%q) expected error", badRunID)
		}
		if _, err := LoadMonthlyResults(outDir, badRunID); err == nil {
			t.Errorf("LoadMonthlyResults(%q) expected error", badRunID)
		}
		if _, err := LoadScenarioResults(outDir, badRunID); err == nil {
			t.Errorf("LoadScenarioResults(%q) expected error", badRunID)
		}
		if _, err := LoadAttributionResults(outDir, badRunID); err == nil {
			t.Errorf("LoadAttributionResults(%q) expected error", badRunID)
		}
	}
}
