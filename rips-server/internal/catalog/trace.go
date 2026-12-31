package catalog

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
)

// CalculationRecord mirrors actuarial-math/src/trace/record.rs::CalculationRecord.
// One record per (scope, month, field) emitted by the engine or the
// ALM orchestrator. The scope is identified by exactly one of
// `PolicyID`, `BlockID`, or `HoldingID` — policy records use the
// first, block-level aggregates the second, per-holding records the
// third.
type CalculationRecord struct {
	PolicyID  string       `json:"policy_id,omitempty"`
	BlockID   *string      `json:"block_id,omitempty"`
	HoldingID *string      `json:"holding_id,omitempty"`
	Month     uint32       `json:"month"`
	Field     string       `json:"field"`
	Value     float64      `json:"value"`
	Phase     string       `json:"phase"`
	Basis     string       `json:"basis"`
	Formula   *string      `json:"formula,omitempty"`
	Inputs    []InputRef   `json:"inputs,omitempty"`
	Lookup    *TableLookup `json:"lookup,omitempty"`
	Note      *string      `json:"note,omitempty"`
}

// InputRef mirrors actuarial-math/src/trace/record.rs::InputRef.
type InputRef struct {
	Name   string      `json:"name"`
	Value  float64     `json:"value"`
	Source InputSource `json:"source"`
}

// InputSource mirrors the Rust tagged enum. Only one set of fields is
// populated per variant — determined by `Kind`.
type InputSource struct {
	Kind string `json:"kind"`

	// Calc variant
	PolicyID string `json:"policy_id,omitempty"`
	Month    uint32 `json:"month,omitempty"`
	Field    string `json:"field,omitempty"`

	// Assumption variant
	Group string `json:"group,omitempty"`
	Key   string `json:"key,omitempty"`

	// Scenario variant
	ScenarioID string `json:"scenario_id,omitempty"`

	// Inforce + State share "field" with Calc — already declared above.
	// Literal has no payload.
}

// TableLookup mirrors the Rust struct. Currently unused (deferred).
type TableLookup struct {
	TableName          string      `json:"table_name"`
	Dims               [][2]string `json:"dims"`
	RawValue           float64     `json:"raw_value"`
	Adjustments        []string    `json:"adjustments,omitempty"`
	LineageFingerprint *string     `json:"lineage_fingerprint,omitempty"`
}

// TraceBundle is one policy's complete trace plus an index for resolving
// natural-key references back to records.
type TraceBundle struct {
	PolicyID string
	Records  []CalculationRecord
	// ByKey maps (month, field) -> index into Records using the
	// default basis (Current). Policy scope is implicit — one bundle
	// per policy. Preserved for callers that don't care about basis.
	ByKey map[TraceKey]int
	// ByBasisKey maps (basis, month, field) -> index into Records.
	// Used to disambiguate outer-loop (Current) records from inner-loop
	// (Guaranteed) records that share the same (month, field) key.
	ByBasisKey map[BasisTraceKey]int
	// CatalogStatus indicates whether formula reconstruction is available
	// for this bundle. Zero value (CatalogStatusAvailable) is the default;
	// LoadPolicyTraceFromClickhouse sets CatalogStatusMissing when the formula
	// catalog is absent for the run's engine version.
	CatalogStatus CatalogStatus
}

// TraceKey is the natural key within a single-policy trace file.
// Defaults to the Current basis.
type TraceKey struct {
	Month uint32
	Field string
}

// BasisTraceKey is the basis-aware natural key. The Basis string
// matches the engine's `ProjectionBasis` serde representation
// (`"Current"` or `"Guaranteed"`).
type BasisTraceKey struct {
	Basis string
	Month uint32
	Field string
}

// DefaultBasis is the basis assumed when a caller doesn't specify
// one. Mirrors the engine's `ProjectionBasis::Current` default.
const DefaultBasis = "Current"

// validateSafeRunID rejects run identifiers that contain path traversal or
// directory separators before constructing filesystem paths under outputDir/runs.
func validateSafeRunID(runID string) error {
	if runID == "" || runID == "." || runID == ".." ||
		strings.ContainsRune(runID, 0) ||
		strings.Contains(runID, "/") ||
		strings.Contains(runID, `\`) ||
		strings.Contains(runID, "..") ||
		filepath.Base(runID) != runID {
		return fmt.Errorf("invalid run id %q", runID)
	}
	return nil
}

// Resolve returns the record identified by the given natural key, or nil
// when the key doesn't exist in this bundle (possible for leaves or
// cross-policy references — which Stage 2 doesn't produce). Resolves
// against the default (Current) basis; use `ResolveOnBasis` to pick a
// specific basis.
func (b *TraceBundle) Resolve(month uint32, field string) *CalculationRecord {
	if b == nil {
		return nil
	}
	if i, ok := b.ByKey[TraceKey{Month: month, Field: field}]; ok {
		return &b.Records[i]
	}
	return nil
}

// ResolveOnBasis returns the record identified by (basis, month, field),
// or nil when no record exists for that basis. Prefer this when a
// caller needs the inner-loop guaranteed-basis projection rather than
// the outer-loop current-basis projection.
func (b *TraceBundle) ResolveOnBasis(month uint32, field, basis string) *CalculationRecord {
	if b == nil {
		return nil
	}
	if i, ok := b.ByBasisKey[BasisTraceKey{Basis: basis, Month: month, Field: field}]; ok {
		return &b.Records[i]
	}
	return nil
}

// Months returns the sorted list of distinct months present in the
// bundle (across all bases). Used to render the landing page's month
// selector.
func (b *TraceBundle) Months() []uint32 {
	if b == nil {
		return nil
	}
	seen := map[uint32]struct{}{}
	for _, r := range b.Records {
		seen[r.Month] = struct{}{}
	}
	out := make([]uint32, 0, len(seen))
	for m := range seen {
		out = append(out, m)
	}
	sort.Slice(out, func(i, j int) bool { return out[i] < out[j] })
	return out
}

// MonthsForBasis returns the sorted list of distinct months for which
// at least one record exists on the given basis. Used by the audit
// reconstructor to drive a per-basis rollforward.
func (b *TraceBundle) MonthsForBasis(basis string) []uint32 {
	if b == nil {
		return nil
	}
	seen := map[uint32]struct{}{}
	for _, r := range b.Records {
		if r.Basis != basis {
			continue
		}
		seen[r.Month] = struct{}{}
	}
	out := make([]uint32, 0, len(seen))
	for m := range seen {
		out = append(out, m)
	}
	sort.Slice(out, func(i, j int) bool { return out[i] < out[j] })
	return out
}

// Bases returns the sorted list of distinct projection bases present
// in the bundle. Empty when no records exist.
func (b *TraceBundle) Bases() []string {
	if b == nil {
		return nil
	}
	seen := map[string]struct{}{}
	for _, r := range b.Records {
		seen[r.Basis] = struct{}{}
	}
	out := make([]string, 0, len(seen))
	for s := range seen {
		out = append(out, s)
	}
	sort.Strings(out)
	return out
}

// RecordsByMonth returns all records for a given month, grouped by phase
// (preserving insertion order within each phase). Used by the month view.
func (b *TraceBundle) RecordsByMonth(month uint32) map[string][]*CalculationRecord {
	if b == nil {
		return nil
	}
	grouped := make(map[string][]*CalculationRecord)
	for i := range b.Records {
		r := &b.Records[i]
		if r.Month != month {
			continue
		}
		grouped[r.Phase] = append(grouped[r.Phase], r)
	}
	return grouped
}

// ListTracedBlocks returns the sorted block ids for which a
// `block_{id}.jsonl` file exists in the run's trace directory.
// Populated by Phase 1 asset-side trace emission.
func ListTracedBlocks(outputDir, runID string) ([]string, error) {
	return listTracedWithPrefix(outputDir, runID, "block_")
}

// ListTracedHoldings returns the sorted holding ids for which a
// `holding_{id}.jsonl` file exists in the run's trace directory.
// Populated when AuditConfig.holding_ids flags specific bond/MBS/swap
// holdings for per-holding drill-down.
func ListTracedHoldings(outputDir, runID string) ([]string, error) {
	return listTracedWithPrefix(outputDir, runID, "holding_")
}

// ListReplayedTracedPolicies returns the sorted policy ids for which an
// on-disk `policy_{id}.jsonl` file exists under `{outputDir}/runs/{runID}_trace/`
// (produced by `rips-engine replay-trace`).
func ListReplayedTracedPolicies(outputDir, runID string) ([]string, error) {
	return listTracedWithPrefix(outputDir, runID, "policy_")
}

// LoadPolicyTraceFromDisk loads `{outputDir}/runs/{runID}_trace/policy_{policyID}.jsonl`
// written by `rips-engine replay-trace` and builds the exact same indexed
// TraceBundle shape as ClickHouse loaders. Returns (nil, nil) when absent.
func LoadPolicyTraceFromDisk(outputDir, runID, policyID string) (*TraceBundle, error) {
	if err := validateSafeRunID(runID); err != nil {
		return nil, err
	}
	if outputDir == "" || policyID == "" {
		return nil, nil
	}
	path := filepath.Join(
		outputDir, "runs", runID+"_trace",
		fmt.Sprintf("policy_%s.jsonl", sanitizeTraceFilenameID(policyID)),
	)
	records, err := loadTraceRecords(path)
	if err != nil {
		return nil, err
	}
	if len(records) == 0 {
		return nil, nil
	}
	for i := range records {
		if records[i].Basis == "" {
			records[i].Basis = DefaultBasis
		}
	}
	sortRecordsByKey(records)

	basisIndex := make(map[BasisTraceKey]int, len(records))
	defaultIndex := make(map[TraceKey]int, len(records))
	for i, r := range records {
		basisIndex[BasisTraceKey{Basis: r.Basis, Month: r.Month, Field: r.Field}] = i
		key := TraceKey{Month: r.Month, Field: r.Field}
		if _, exists := defaultIndex[key]; !exists || r.Basis == DefaultBasis {
			defaultIndex[key] = i
		}
	}
	bundle := &TraceBundle{
		PolicyID:      policyID,
		Records:       records,
		ByKey:         defaultIndex,
		ByBasisKey:    basisIndex,
		CatalogStatus: CatalogStatusAvailable,
	}
	populateCalcInputValues(bundle)
	return bundle, nil
}

func listTracedWithPrefix(outputDir, runID, prefix string) ([]string, error) {
	if err := validateSafeRunID(runID); err != nil {
		return nil, err
	}
	dir := filepath.Join(outputDir, "runs", runID+"_trace")
	entries, err := os.ReadDir(dir)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, fmt.Errorf("read trace dir: %w", err)
	}
	var ids []string
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		name := e.Name()
		if !strings.HasPrefix(name, prefix) || !strings.HasSuffix(name, ".jsonl") {
			continue
		}
		trimmed := strings.TrimSuffix(strings.TrimPrefix(name, prefix), ".jsonl")
		if trimmed != "" {
			ids = append(ids, trimmed)
		}
	}
	sort.Strings(ids)
	return ids, nil
}

// LoadBlockTrace reads `{outputDir}/runs/{runID}_trace/block_{blockID}.jsonl`
// and returns the parsed records in emission order. Returns nil + nil
// when the file doesn't exist (untraced block).
func LoadBlockTrace(outputDir, runID, blockID string) ([]CalculationRecord, error) {
	if err := validateSafeRunID(runID); err != nil {
		return nil, err
	}
	path := filepath.Join(
		outputDir, "runs", runID+"_trace",
		fmt.Sprintf("block_%s.jsonl", sanitizeTraceFilenameID(blockID)),
	)
	return loadTraceRecords(path)
}

// LoadHoldingTrace reads `holding_{holdingID}.jsonl`.
func LoadHoldingTrace(outputDir, runID, holdingID string) ([]CalculationRecord, error) {
	if err := validateSafeRunID(runID); err != nil {
		return nil, err
	}
	path := filepath.Join(
		outputDir, "runs", runID+"_trace",
		fmt.Sprintf("holding_%s.jsonl", sanitizeTraceFilenameID(holdingID)),
	)
	return loadTraceRecords(path)
}

// loadTraceRecords reads a JSONL trace file; returns nil/nil when
// the file doesn't exist.
func loadTraceRecords(path string) ([]CalculationRecord, error) {
	f, err := os.Open(path)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, fmt.Errorf("open trace file: %w", err)
	}
	defer f.Close()

	var records []CalculationRecord
	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 0, 64*1024), 256*1024)
	for scanner.Scan() {
		line := scanner.Bytes()
		if len(line) == 0 {
			continue
		}
		var rec CalculationRecord
		if err := json.Unmarshal(line, &rec); err != nil {
			return nil, fmt.Errorf("parse trace record: %w", err)
		}
		records = append(records, rec)
	}
	if err := scanner.Err(); err != nil {
		return nil, fmt.Errorf("scan trace file: %w", err)
	}
	return records, nil
}

// sanitizeTraceFilenameID mirrors the Rust writer's
// `sanitize_filename`: replaces filesystem-unfriendly characters so
// the viewer reads the same file the engine wrote.
func sanitizeTraceFilenameID(raw string) string {
	out := make([]byte, 0, len(raw))
	for i := 0; i < len(raw); i++ {
		c := raw[i]
		switch {
		case c >= 'A' && c <= 'Z',
			c >= 'a' && c <= 'z',
			c >= '0' && c <= '9',
			c == '-' || c == '_' || c == '.':
			out = append(out, c)
		default:
			out = append(out, '_')
		}
	}
	return string(out)
}

// ParseMonth is a small helper for URL path params. Tolerates leading
// zeros and empty strings; returns (0, false) on parse failure.
func ParseMonth(s string) (uint32, bool) {
	if s == "" {
		return 0, false
	}
	n, err := strconv.ParseUint(s, 10, 32)
	if err != nil {
		return 0, false
	}
	return uint32(n), true
}
