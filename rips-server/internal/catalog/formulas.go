package catalog

import (
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"

	"github.com/BurntSushi/toml"
)

// CatalogStatus indicates whether the formula catalog was successfully loaded
// for a given engine version.
//
// The zero value is CatalogStatusAvailable so bundles with inlined formulas
// implicitly signal "available".
type CatalogStatus int

const (
	// CatalogStatusAvailable means the catalog was loaded without error and
	// all requested entries are present.
	CatalogStatusAvailable CatalogStatus = iota

	// CatalogStatusMissing means no catalog file exists for the requested
	// engine version. Value rows from ClickHouse are still valid; formula
	// reconstruction is not possible.
	CatalogStatusMissing

	// CatalogStatusPartial means the catalog file exists but one or more
	// requested (field, basis, phase) keys are absent. Reserved for future
	// use — callers should treat partial as degraded-but-usable.
	CatalogStatusPartial
)

// String returns the serialized representation of CatalogStatus used in
// JSON API responses and Go templates.
func (s CatalogStatus) String() string {
	switch s {
	case CatalogStatusAvailable:
		return "available"
	case CatalogStatusMissing:
		return "missing"
	case CatalogStatusPartial:
		return "partial"
	default:
		return "unknown"
	}
}

// MarshalJSON implements json.Marshaler so API consumers receive a string.
func (s CatalogStatus) MarshalJSON() ([]byte, error) {
	return []byte(`"` + s.String() + `"`), nil
}

type formulaKey struct {
	field string
	basis string
	phase string
}

// FormulaCatalog is the top-level container for formula catalog entries.
// Matches the TOML shape: [[entry]] arrays under a root table.
//
// CATALOG-1: one entry per (field, basis, phase) tuple for the engine version.
type FormulaCatalog struct {
	Entries []FormulaCatalogEntry `toml:"entry"`
	index   map[formulaKey]*FormulaCatalogEntry
}

func (c *FormulaCatalog) buildIndex() {
	c.index = make(map[formulaKey]*FormulaCatalogEntry, len(c.Entries))
	for i := range c.Entries {
		e := &c.Entries[i]
		k := formulaKey{field: e.Field, basis: e.Basis, phase: e.Phase}
		if _, exists := c.index[k]; !exists {
			c.index[k] = e
		}
	}
}

// FormulaCatalogEntry is one (field, basis, phase) formula record from the
// catalog. Mirrors actuarial-math/src/trace/catalog.rs::FormulaCatalogEntry.
//
// CATALOG-1: carries field, basis, phase, formula_template, structural_inputs,
// and note_template.
type FormulaCatalogEntry struct {
	Field            string               `toml:"field"`
	Basis            string               `toml:"basis"`
	Phase            string               `toml:"phase"`
	FormulaTemplate  string               `toml:"formula_template"`
	StructuralInputs []StructuralInputRef `toml:"structural_inputs"`
	NoteTemplate     string               `toml:"note_template"`
}

// StructuralInputRef is the Go mirror of
// actuarial-math/src/trace/catalog.rs::StructuralInputRef.
// The `value` field from InputRef is absent — structural refs carry only the
// shape, not the per-row value.
type StructuralInputRef struct {
	Name              string   `toml:"name"`
	SourceKind        string   `toml:"source_kind"`
	SourceField       *string  `toml:"source_field,omitempty"`
	SourceValueField  *string  `toml:"source_value_field,omitempty"`
	SourceGroup       *string  `toml:"source_group,omitempty"`
	SourceKeyTemplate *string  `toml:"source_key_template,omitempty"`
	SourceValue       *float64 `toml:"source_value,omitempty"`
	ScenarioID        *string  `toml:"scenario_id,omitempty"`
}

// Find returns the catalog entry for the given (field, basis, phase) tuple,
// or nil when no matching entry exists. Uses an O(1) map index when populated
// (all loaded catalogs) and falls back to linear scan for unindexed literals.
func (c *FormulaCatalog) Find(field, basis, phase string) *FormulaCatalogEntry {
	if c.index != nil {
		return c.index[formulaKey{field: field, basis: basis, phase: phase}]
	}
	for i := range c.Entries {
		e := &c.Entries[i]
		if e.Field == field && e.Basis == basis && e.Phase == phase {
			return e
		}
	}
	return nil
}

type cachedFormulaCatalog struct {
	cat    *FormulaCatalog
	status CatalogStatus
}

var (
	defaultDataDir      atomic.Value // stores string
	formulaCatalogCache sync.Map     // key: string(absDataDir + "\x00" + baseVersion) -> *cachedFormulaCatalog
)

// SetDefaultDataDir configures the base data directory used by
// LoadCatalogForVersion and LoadCatalogForVersionWithStatus when no explicit
// dataDir is supplied. Falls back to "data" when unset or empty.
func SetDefaultDataDir(dataDir string) {
	defaultDataDir.Store(dataDir)
}

func resolveFormulaDataDir(dataDir string) string {
	if dataDir != "" {
		return dataDir
	}
	if v, ok := defaultDataDir.Load().(string); ok && v != "" {
		return v
	}
	return "data"
}

// catalogPathInDir returns the sanitized filesystem path for the catalog file
// under dataDir using filepath.Base(engineVersion) to prevent path traversal.
func catalogPathInDir(dataDir, engineVersion string) (string, string, bool) {
	if engineVersion == "" {
		return "", "", false
	}
	base := filepath.Base(engineVersion)
	if base == "." || base == ".." || base == string(filepath.Separator) || base != engineVersion {
		return "", "", false
	}
	dir := resolveFormulaDataDir(dataDir)
	return filepath.Join(dir, "calculation_formulas", base, "catalog.toml"), base, true
}

// catalogPath returns the filesystem path for the catalog file at the given
// engine version under the configured default data directory.
func catalogPath(engineVersion string) string {
	p, _, ok := catalogPathInDir("", engineVersion)
	if !ok {
		return ""
	}
	return p
}

// LoadCatalogForVersion reads the formula catalog for the given engine version
// from <dataDir>/calculation_formulas/{engine_version}/catalog.toml.
//
// CATALOG-9: Go-side catalog loader used by BuildAuditFromClickhouse.
func LoadCatalogForVersion(engineVersion string) (FormulaCatalog, error) {
	return LoadCatalogForVersionInDir("", engineVersion)
}

// LoadCatalogForVersionInDir reads the formula catalog for engineVersion from
// dataDir (or the default data directory when dataDir is empty).
func LoadCatalogForVersionInDir(dataDir, engineVersion string) (FormulaCatalog, error) {
	cat, status := LoadCatalogForVersionWithStatusInDir(dataDir, engineVersion)
	if status == CatalogStatusMissing {
		return FormulaCatalog{}, fmt.Errorf("catalog not found for engine version %q", engineVersion)
	}
	return cat, nil
}

// LoadCatalogForVersionWithStatus reads the formula catalog and returns the
// catalog alongside a CatalogStatus, memoizing non-Missing catalogs.
func LoadCatalogForVersionWithStatus(engineVersion string) (FormulaCatalog, CatalogStatus) {
	return LoadCatalogForVersionWithStatusInDir("", engineVersion)
}

// LoadCatalogForVersionWithStatusInDir reads the formula catalog from dataDir
// (falling back to SetDefaultDataDir / "data" when empty), sanitizing
// engineVersion with filepath.Base and memoizing loaded *FormulaCatalog entries
// for non-Missing statuses only.
func LoadCatalogForVersionWithStatusInDir(dataDir, engineVersion string) (FormulaCatalog, CatalogStatus) {
	path, baseVer, ok := catalogPathInDir(dataDir, engineVersion)
	if !ok {
		return FormulaCatalog{}, CatalogStatusMissing
	}

	absPath, err := filepath.Abs(path)
	if err != nil {
		absPath = path
	}
	cacheKey := absPath + "\x00" + baseVer
	if cached, found := formulaCatalogCache.Load(cacheKey); found {
		entry := cached.(*cachedFormulaCatalog)
		return *entry.cat, entry.status
	}

	data, err := os.ReadFile(path)
	if err != nil {
		// Missing or unreadable file: never memoize CatalogStatusMissing so a
		// later run that materializes catalog.toml is picked up automatically.
		return FormulaCatalog{}, CatalogStatusMissing
	}

	var cat FormulaCatalog
	if _, err := toml.Decode(string(data), &cat); err != nil {
		slog.Warn("failed to parse formula catalog TOML", "path", path, "engine_version", baseVer, "error", err)
		return FormulaCatalog{}, CatalogStatusMissing
	}
	cat.buildIndex()

	status := CatalogStatusAvailable
	formulaCatalogCache.Store(cacheKey, &cachedFormulaCatalog{
		cat:    &cat,
		status: status,
	})
	return cat, status
}

// sentinelFormula returns the audit-5 sentinel formula string for the given
// engine version. Used by BuildAuditFromClickhouse when the catalog is absent.
func sentinelFormula(engineVersion string) string {
	return fmt.Sprintf(
		"(catalog version %s not available — values are correct, formula reconstruction is not)",
		engineVersion,
	)
}
