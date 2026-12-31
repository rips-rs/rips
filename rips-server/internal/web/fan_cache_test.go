package web

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

func TestScenarioFanCache_EnforcesLRUBoundAndInvalidatesDeletedRuns(t *testing.T) {
	cache := newScenarioFanCache(3)
	cache.put("out\x00r1", cachedScenarioFan{modNano: 1})
	cache.put("out\x00r2", cachedScenarioFan{modNano: 2})
	cache.put("out\x00r3", cachedScenarioFan{modNano: 3})

	// Touch r1 so r2 becomes the least-recently-used entry.
	if _, ok := cache.get("out\x00r1"); !ok {
		t.Fatalf("expected r1 in cache")
	}
	cache.put("out\x00r4", cachedScenarioFan{modNano: 4})

	if cache.len() != 3 {
		t.Fatalf("cache.len() = %d, want 3", cache.len())
	}
	if _, ok := cache.get("out\x00r2"); ok {
		t.Fatalf("expected least-recently-used r2 to be evicted")
	}
	if _, ok := cache.get("out\x00r1"); !ok {
		t.Fatalf("expected recently touched r1 to remain cached")
	}

	cache.deleteRun("r4")
	if _, ok := cache.get("out\x00r4"); ok {
		t.Fatalf("expected deleteRun(r4) to remove r4")
	}

	// Verify loadCachedScenarioFan evicts a cached entry once its file is removed.
	outDir := t.TempDir()
	runsDir := filepath.Join(outDir, "runs")
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		t.Fatalf("mkdir runs: %v", err)
	}
	runID := "run-evict-test"
	scenPath := filepath.Join(runsDir, runID+"_scenarios.json")
	if err := os.WriteFile(scenPath, []byte(`{"scenarios":[]}`), 0o600); err != nil {
		t.Fatalf("write scenarios json: %v", err)
	}
	run := &catalog.Run{RunID: runID, Status: "completed"}
	_, _, _ = loadCachedScenarioFan(outDir, run)

	key := outDir + "\x00" + runID
	if _, ok := dashboardFanCache.get(key); !ok {
		t.Fatalf("expected loadCachedScenarioFan to populate dashboardFanCache")
	}
	if err := os.Remove(scenPath); err != nil {
		t.Fatalf("remove scenarios json: %v", err)
	}
	_, _, _ = loadCachedScenarioFan(outDir, run)
	if _, ok := dashboardFanCache.get(key); ok {
		t.Fatalf("expected loadCachedScenarioFan to evict stale entry after file removal")
	}
}
