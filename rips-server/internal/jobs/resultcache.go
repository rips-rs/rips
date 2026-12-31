// Package jobs provides an in-memory cache for block-month results
// streamed from the engine during projection.
//
// The cache stores per-job, per-block monthly results as they arrive
// via BlockMonthResult progress events. The dashboard queries this cache
// to display live results during a running projection.
//
// Cache entries are automatically cleaned up when a job reaches a
// terminal state (completed/failed/cancelled).
package jobs

import (
	"cmp"
	"slices"
	"sync"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

// BlockMonthResultEntry is a single cached block-month result.
type BlockMonthResultEntry struct {
	Month                 uint32  `json:"month"`
	CreditedRate          float64 `json:"credited_rate"`
	EarnedRate            float64 `json:"earned_rate"`
	TotalAccountValue     float64 `json:"total_account_value"`
	PolicyCount           int     `json:"policy_count"`
	PremiumsReceived      float64 `json:"premiums_received"`
	DeathClaimsPaid       float64 `json:"death_claims_paid"`
	SurrenderBenefitsPaid float64 `json:"surrender_benefits_paid"`
	MaturityBenefitsPaid  float64 `json:"maturity_benefits_paid"`
	ExpensesPaid          float64 `json:"expenses_paid"`
	PolicyChargesDeducted float64 `json:"policy_charges_deducted"`
	AcquisitionExpense    float64 `json:"acquisition_expense"`
	MaintenanceExpense    float64 `json:"maintenance_expense"`
	NetCashFlow           float64 `json:"net_cash_flow"`
	AssetMarketValue      float64 `json:"asset_market_value"`
	PolicyLoans           float64 `json:"policy_loans"`
	RealizedGains         float64 `json:"realized_gains"`
}

// DirectionChangeEntry is a single cached direction-change event.
// Mirrors the rips-engine `ProgressEvent::DirectionChange` payload.
type DirectionChangeEntry struct {
	Kind             string  `json:"kind"`
	BlockID          string  `json:"block_id"`
	Month            uint32  `json:"month"`
	PercentageChange float64 `json:"percentage_change"`
	Detail           string  `json:"detail"`
}

// ResultCache stores in-flight block-month results for running jobs.
// Thread-safe for concurrent writes (from event handler) and reads (from API).
type ResultCache struct {
	mu sync.RWMutex
	// jobID → blockID → month → result
	data map[string]map[string]map[uint32]*BlockMonthResultEntry
	// jobID → ordered list of direction-change events
	dirChanges map[string][]*DirectionChangeEntry
}

// NewResultCache creates an empty result cache.
func NewResultCache() *ResultCache {
	return &ResultCache{
		data:       make(map[string]map[string]map[uint32]*BlockMonthResultEntry),
		dirChanges: make(map[string][]*DirectionChangeEntry),
	}
}

// Store adds a block-month result from a progress event.
func (c *ResultCache) Store(jobID string, ev *engine.ProgressEvent) {
	if ev.BlockID == "" || ev.Month == nil {
		return
	}

	entry := &BlockMonthResultEntry{
		Month: *ev.Month,
	}
	if ev.CreditedRate != nil {
		entry.CreditedRate = *ev.CreditedRate
	}
	if ev.EarnedRate != nil {
		entry.EarnedRate = *ev.EarnedRate
	}
	if ev.TotalAccountValue != nil {
		entry.TotalAccountValue = *ev.TotalAccountValue
	}
	if ev.PolicyCount != nil {
		entry.PolicyCount = *ev.PolicyCount
	}
	if ev.PremiumsReceived != nil {
		entry.PremiumsReceived = *ev.PremiumsReceived
	}
	if ev.DeathClaimsPaid != nil {
		entry.DeathClaimsPaid = *ev.DeathClaimsPaid
	}
	if ev.SurrenderBenefitsPaid != nil {
		entry.SurrenderBenefitsPaid = *ev.SurrenderBenefitsPaid
	}
	if ev.MaturityBenefitsPaid != nil {
		entry.MaturityBenefitsPaid = *ev.MaturityBenefitsPaid
	}
	if ev.ExpensesPaid != nil {
		entry.ExpensesPaid = *ev.ExpensesPaid
	}
	if ev.PolicyChargesDeducted != nil {
		entry.PolicyChargesDeducted = *ev.PolicyChargesDeducted
	}
	if ev.AcquisitionExpense != nil {
		entry.AcquisitionExpense = *ev.AcquisitionExpense
	}
	if ev.MaintenanceExpense != nil {
		entry.MaintenanceExpense = *ev.MaintenanceExpense
	}
	if ev.NetCashFlow != nil {
		entry.NetCashFlow = *ev.NetCashFlow
	}
	if ev.AssetMarketValue != nil {
		entry.AssetMarketValue = *ev.AssetMarketValue
	}
	if ev.PolicyLoans != nil {
		entry.PolicyLoans = *ev.PolicyLoans
	}
	if ev.RealizedGains != nil {
		entry.RealizedGains = *ev.RealizedGains
	}

	c.mu.Lock()
	defer c.mu.Unlock()

	blocks, ok := c.data[jobID]
	if !ok {
		blocks = make(map[string]map[uint32]*BlockMonthResultEntry)
		c.data[jobID] = blocks
	}
	months, ok := blocks[ev.BlockID]
	if !ok {
		months = make(map[uint32]*BlockMonthResultEntry)
		blocks[ev.BlockID] = months
	}
	months[*ev.Month] = entry
}

// GetJob returns all cached results for a job: blockID → month-sorted results.
// Returns nil if no results exist for the job.
func (c *ResultCache) GetJob(jobID string) map[string][]*BlockMonthResultEntry {
	c.mu.RLock()
	defer c.mu.RUnlock()

	blocks, ok := c.data[jobID]
	if !ok {
		return nil
	}

	result := make(map[string][]*BlockMonthResultEntry, len(blocks))
	for blockID, months := range blocks {
		sorted := make([]*BlockMonthResultEntry, 0, len(months))
		for _, entry := range months {
			sorted = append(sorted, entry)
		}
		// Sort by month
		sortByMonth(sorted)
		result[blockID] = sorted
	}
	return result
}

// GetBlock returns cached results for a specific block within a job.
// Returns nil if no results exist.
func (c *ResultCache) GetBlock(jobID, blockID string) []*BlockMonthResultEntry {
	c.mu.RLock()
	defer c.mu.RUnlock()

	blocks, ok := c.data[jobID]
	if !ok {
		return nil
	}
	months, ok := blocks[blockID]
	if !ok {
		return nil
	}

	sorted := make([]*BlockMonthResultEntry, 0, len(months))
	for _, entry := range months {
		sorted = append(sorted, entry)
	}
	sortByMonth(sorted)
	return sorted
}

// LatestMonth returns the highest completed month for a job (across all blocks).
// Returns -1 if no results exist.
func (c *ResultCache) LatestMonth(jobID string) int {
	c.mu.RLock()
	defer c.mu.RUnlock()

	blocks, ok := c.data[jobID]
	if !ok {
		return -1
	}

	max := -1
	for _, months := range blocks {
		for month := range months {
			if int(month) > max {
				max = int(month)
			}
		}
	}
	return max
}

// maxDirectionChangesPerJob bounds in-memory direction-change retention per
// running job so noisy long-horizon runs cannot grow dirChanges unboundedly.
const maxDirectionChangesPerJob = 1000

// StoreDirectionChange appends a direction-change event for a job, keeping the
// most recent maxDirectionChangesPerJob entries. Silently ignores events that
// don't carry the minimum payload (block_id + month).
func (c *ResultCache) StoreDirectionChange(jobID string, ev *engine.ProgressEvent) {
	if ev.BlockID == "" || ev.Month == nil {
		return
	}
	entry := &DirectionChangeEntry{
		Kind:    ev.Kind,
		BlockID: ev.BlockID,
		Month:   *ev.Month,
		Detail:  ev.Detail,
	}
	if ev.PercentageChange != nil {
		entry.PercentageChange = *ev.PercentageChange
	}

	c.mu.Lock()
	defer c.mu.Unlock()
	entries := append(c.dirChanges[jobID], entry)
	if len(entries) > maxDirectionChangesPerJob {
		// Copy into a fresh bounded slice so dropped prefix entries can be GC'd.
		trimmed := make([]*DirectionChangeEntry, maxDirectionChangesPerJob)
		copy(trimmed, entries[len(entries)-maxDirectionChangesPerJob:])
		entries = trimmed
	}
	c.dirChanges[jobID] = entries
}

// GetDirectionChanges returns all cached direction-change events for a job
// in arrival order. Returns nil if the job has none.
func (c *ResultCache) GetDirectionChanges(jobID string) []*DirectionChangeEntry {
	c.mu.RLock()
	defer c.mu.RUnlock()
	entries := c.dirChanges[jobID]
	if len(entries) == 0 {
		return nil
	}
	// Return a copy so callers can't mutate cache state.
	out := make([]*DirectionChangeEntry, len(entries))
	copy(out, entries)
	return out
}

// Evict removes all cached results for a job (call on job completion/failure).
func (c *ResultCache) Evict(jobID string) {
	c.mu.Lock()
	delete(c.data, jobID)
	delete(c.dirChanges, jobID)
	c.mu.Unlock()
}

// sortByMonth sorts entries by month ascending. Entries arrive from a
// `map[uint32]*BlockMonthResultEntry` whose iteration order is
// randomized, so we need an O(n log n) sort — for the typical 600-month
// case insertion sort hits its worst-case ~n²/4 comparisons every call.
func sortByMonth(entries []*BlockMonthResultEntry) {
	slices.SortFunc(entries, func(a, b *BlockMonthResultEntry) int {
		return cmp.Compare(a.Month, b.Month)
	})
}
