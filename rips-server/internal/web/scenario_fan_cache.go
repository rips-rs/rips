package web

import (
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

// pickDashboardFan walks the completed runs newest-first and returns
// the chosen fan plus a sorted picker list of every completed run that
// has loadable scenario results. When selectedRunID is non-empty and
// matches an option, the fan is built from that run; otherwise the
// newest-first match wins (preserving the auto-pick default).
//
// Returns (nil, nil) when no completed run qualifies.
//
// Reads the scenario results from disk on every dashboard load.
// Cheap: the files are ≤100 KB and the OS page cache keeps them hot.
// If this grows into a problem we cache by (run_id, mtime) in a
// sync.Map, but for now this is the simpler shape.
const maxDashboardFanCacheEntries = 64

type cachedScenarioFan struct {
	modNano       int64
	scenarioCount int
	fan           *dashboardFan
	qualifies     bool
	lastUsed      uint64
}

// scenarioFanCache is a bounded LRU cache for parsed dashboard scenario fans,
// replacing the previously unbounded sync.Map so pruned/old runs cannot leak
// memory indefinitely.
type scenarioFanCache struct {
	mu      sync.Mutex
	maxSize int
	clock   uint64
	entries map[string]cachedScenarioFan
}

func newScenarioFanCache(maxSize int) *scenarioFanCache {
	return &scenarioFanCache{
		maxSize: maxSize,
		entries: make(map[string]cachedScenarioFan),
	}
}

func (c *scenarioFanCache) get(key string) (cachedScenarioFan, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	entry, ok := c.entries[key]
	if !ok {
		return cachedScenarioFan{}, false
	}
	c.clock++
	entry.lastUsed = c.clock
	c.entries[key] = entry
	return entry, true
}

func (c *scenarioFanCache) put(key string, entry cachedScenarioFan) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.clock++
	entry.lastUsed = c.clock
	if _, exists := c.entries[key]; !exists && len(c.entries) >= c.maxSize && c.maxSize > 0 {
		var oldestKey string
		var oldestUse uint64
		first := true
		for k, v := range c.entries {
			if first || v.lastUsed < oldestUse {
				oldestKey = k
				oldestUse = v.lastUsed
				first = false
			}
		}
		delete(c.entries, oldestKey)
	}
	c.entries[key] = entry
}

func (c *scenarioFanCache) deleteKey(key string) {
	c.mu.Lock()
	delete(c.entries, key)
	c.mu.Unlock()
}

func (c *scenarioFanCache) deleteRun(runID string) {
	if runID == "" {
		return
	}
	suffix := "\x00" + runID
	c.mu.Lock()
	for k := range c.entries {
		if strings.HasSuffix(k, suffix) {
			delete(c.entries, k)
		}
	}
	c.mu.Unlock()
}

func (c *scenarioFanCache) len() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.entries)
}

var dashboardFanCache = newScenarioFanCache(maxDashboardFanCacheEntries)

func loadCachedScenarioFan(outputDir string, run *catalog.Run) (*dashboardFan, int, bool) {
	path := filepath.Join(outputDir, "runs", run.RunID+"_scenarios.json")
	key := outputDir + "\x00" + run.RunID
	info, err := os.Stat(path)
	if err != nil {
		// Evict any cached entry for a pruned/deleted scenario artifact.
		dashboardFanCache.deleteKey(key)
		return nil, 0, false
	}
	modNano := info.ModTime().UnixNano()
	if entry, ok := dashboardFanCache.get(key); ok {
		if entry.modNano == modNano {
			if !entry.qualifies {
				return nil, 0, false
			}
			// Clone top-level struct so caller-specific fields stay isolated.
			fanCopy := *entry.fan
			return &fanCopy, entry.scenarioCount, true
		}
	}

	sr, err := catalog.LoadScenarioResults(outputDir, run.RunID)
	if err != nil || sr == nil || len(sr.Scenarios) < 5 {
		dashboardFanCache.put(key, cachedScenarioFan{modNano: modNano, qualifies: false})
		return nil, 0, false
	}
	fan := shapeDashboardFan(run, sr)
	dashboardFanCache.put(key, cachedScenarioFan{
		modNano:       modNano,
		scenarioCount: len(sr.Scenarios),
		fan:           fan,
		qualifies:     true,
	})
	fanCopy := *fan
	return &fanCopy, len(sr.Scenarios), true
}

func pickDashboardFan(outputDir string, cat *catalog.InspectCatalog, selectedRunID string) (*dashboardFan, []fanOption) {
	if cat == nil || outputDir == "" {
		return nil, nil
	}
	// Newest-first pass — catalog.Runs isn't guaranteed ordered, so
	// sort by CreatedAt string (ISO-8601, lexical order works).
	ids := make([]int, 0, len(cat.Runs))
	for i := range cat.Runs {
		if cat.Runs[i].Status == "completed" {
			ids = append(ids, i)
		}
	}
	sort.SliceStable(ids, func(i, j int) bool {
		return cat.Runs[ids[i]].CreatedAt > cat.Runs[ids[j]].CreatedAt
	})

	options := make([]fanOption, 0)
	var picked *dashboardFan
	pickedRunID := ""
	var firstFan *dashboardFan
	firstRunID := ""
	for _, idx := range ids {
		run := &cat.Runs[idx]
		fan, count, ok := loadCachedScenarioFan(outputDir, run)
		if !ok {
			continue
		}
		options = append(options, fanOption{
			RunID:         run.RunID,
			RunName:       run.RunName,
			ScenarioCount: count,
		})
		if firstFan == nil {
			firstFan = fan
			firstRunID = run.RunID
		}
		// Honor the explicit selection when it matches; otherwise the
		// first qualifying option (newest) becomes the auto-pick.
		if picked == nil && (selectedRunID == "" || selectedRunID == run.RunID) {
			picked = fan
			pickedRunID = run.RunID
		}
	}
	// If a non-empty selection didn't match any option (stale URL,
	// deleted run), fall back to the first qualifying option captured above.
	if picked == nil && firstFan != nil {
		picked = firstFan
		pickedRunID = firstRunID
	}
	for i := range options {
		if options[i].RunID == pickedRunID {
			options[i].IsSelected = true
		}
	}
	return picked, options
}

// shapeDashboardFan converts scenario aggregates into the packed
// payload the inline-SVG template renders. Sorts by terminal AV so
// the fan reads left-to-right from worst to best.
func shapeDashboardFan(run *catalog.Run, sr *catalog.ScenarioResults) *dashboardFan {
	vals := make([]float64, 0, len(sr.Scenarios))
	for _, s := range sr.Scenarios {
		vals = append(vals, s.FinalTotalAccountValue)
	}
	sort.Float64s(vals)
	pct := func(p float64) float64 {
		if len(vals) == 0 {
			return 0
		}
		i := int(float64(len(vals)-1) * p)
		if i < 0 {
			i = 0
		}
		if i > len(vals)-1 {
			i = len(vals) - 1
		}
		return vals[i]
	}
	f := &dashboardFan{
		RunID:   run.RunID,
		RunName: run.RunName,
		N:       len(vals),
		Min:     vals[0],
		Max:     vals[len(vals)-1],
		P5:      pct(0.05),
		P25:     pct(0.25),
		P50:     pct(0.50),
		P75:     pct(0.75),
		P95:     pct(0.95),
	}
	rng := f.Max - f.Min
	if rng <= 0 {
		rng = 1
	}
	denom := float64(f.N - 1)
	if denom <= 0 {
		denom = 1
	}
	f.Points = make([]fanPoint, 0, f.N)
	for i, v := range vals {
		f.Points = append(f.Points, fanPoint{
			X: float64(i) / denom,
			Y: (v - f.Min) / rng,
		})
	}
	return f
}
