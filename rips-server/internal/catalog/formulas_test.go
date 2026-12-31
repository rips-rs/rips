package catalog

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// TestLoadCatalogForKnownVersion exercises the happy path: a well-formed
// catalog.toml exists for the requested engine version and its entries
// are returned.
//
// The fixture lives at data/calculation_formulas/test-version-with-fixture/catalog.toml
// (checked into the repo alongside this test).
func TestLoadCatalogForKnownVersion(t *testing.T) {
	// The catalog loader uses relative paths from the working directory.
	// Tests in rips-server run with cwd = rips-server/, but the catalog
	// lives one directory up. Chdir to the repo root so the path resolves.
	orig := chdir(t, repoRoot(t))
	defer chdir(t, orig)

	cat, err := LoadCatalogForVersion("test-version-with-fixture")
	if err != nil {
		t.Fatalf("LoadCatalogForVersion: %v", err)
	}
	if len(cat.Entries) == 0 {
		t.Fatal("expected at least one catalog entry; got none")
	}
	// Spot-check the coi_charge entry.
	entry := cat.Find("coi_charge", "Current", "DeductCoi")
	if entry == nil {
		t.Fatal("expected coi_charge/Current/DeductCoi entry; not found")
	}
	if entry.FormulaTemplate == "" {
		t.Error("expected non-empty FormulaTemplate for coi_charge")
	}
	if len(entry.StructuralInputs) == 0 {
		t.Error("expected structural_inputs for coi_charge")
	}
}

// TestLoadCatalogForMissingVersionReturnsEmptyAndStatus exercises the AUDIT-5
// catalog-absence path: a non-existent engine version should return an empty
// catalog and CatalogStatusMissing without an error.
func TestLoadCatalogForMissingVersionReturnsEmptyAndStatus(t *testing.T) {
	orig := chdir(t, repoRoot(t))
	defer chdir(t, orig)

	cat, status := LoadCatalogForVersionWithStatus("nonexistent-sha")
	if status != CatalogStatusMissing {
		t.Errorf("status = %v, want CatalogStatusMissing", status)
	}
	if len(cat.Entries) != 0 {
		t.Errorf("expected empty catalog on missing version, got %d entries", len(cat.Entries))
	}
}

// TestLoadCatalogForVersionError pins that LoadCatalogForVersion returns an
// error (not panic, not nil) when the catalog file is absent.
func TestLoadCatalogForVersionError(t *testing.T) {
	orig := chdir(t, repoRoot(t))
	defer chdir(t, orig)

	_, err := LoadCatalogForVersion("nonexistent-sha")
	if err == nil {
		t.Fatal("expected error for missing catalog version; got nil")
	}
}

// TestCatalogFindReturnsNilForMissingKey pins that Find returns nil (not
// panic) when the requested (field, basis, phase) combination is absent.
func TestCatalogFindReturnsNilForMissingKey(t *testing.T) {
	cat := FormulaCatalog{
		Entries: []FormulaCatalogEntry{
			{Field: "premium", Basis: "Current", Phase: "ApplyPremium"},
		},
	}
	got := cat.Find("coi_charge", "Current", "DeductCoi")
	if got != nil {
		t.Errorf("Find on missing key should return nil; got %+v", got)
	}
}

// TestCatalogStatusString pins the serialized form of each status value
// so template rendering and JSON responses are stable.
func TestCatalogStatusString(t *testing.T) {
	cases := []struct {
		s    CatalogStatus
		want string
	}{
		{CatalogStatusAvailable, "available"},
		{CatalogStatusMissing, "missing"},
		{CatalogStatusPartial, "partial"},
	}
	for _, c := range cases {
		if got := c.s.String(); got != c.want {
			t.Errorf("CatalogStatus(%d).String() = %q, want %q", c.s, got, c.want)
		}
	}
}

// TestSentinelFormulaContainsVersion pins that the sentinel formula string
// contains both the engine version SHA and the "not available" phrase that
// AUDIT-5 requires.
func TestSentinelFormulaContainsVersion(t *testing.T) {
	sha := "abc123def456"
	s := sentinelFormula(sha)
	if !strings.Contains(s, sha) {
		t.Errorf("sentinel formula %q does not contain engine version %q", s, sha)
	}
	if !strings.Contains(s, "not available") {
		t.Errorf("sentinel formula %q does not contain 'not available'", s)
	}
}

// TestStructuralInputRefOptionalFields pins that optional TOML fields
// (source_field, source_group, etc.) decode as nil when absent.
func TestStructuralInputRefOptionalFields(t *testing.T) {
	orig := chdir(t, repoRoot(t))
	defer chdir(t, orig)

	cat, err := LoadCatalogForVersion("test-version-with-fixture")
	if err != nil {
		t.Fatalf("LoadCatalogForVersion: %v", err)
	}
	// The "scale" input in coi_charge has source_kind=literal and source_value=1000.0
	// but no source_group or source_key_template.
	entry := cat.Find("coi_charge", "Current", "DeductCoi")
	if entry == nil {
		t.Fatal("coi_charge entry not found")
	}
	var scaleInput *StructuralInputRef
	for i := range entry.StructuralInputs {
		if entry.StructuralInputs[i].Name == "scale" {
			scaleInput = &entry.StructuralInputs[i]
			break
		}
	}
	if scaleInput == nil {
		t.Fatal("scale input not found in coi_charge structural_inputs")
	}
	if scaleInput.SourceGroup != nil {
		t.Errorf("scale.source_group should be nil; got %v", *scaleInput.SourceGroup)
	}
	if scaleInput.SourceValue == nil {
		t.Error("scale.source_value should be non-nil")
	} else if *scaleInput.SourceValue != 1000.0 {
		t.Errorf("scale.source_value = %v, want 1000.0", *scaleInput.SourceValue)
	}
}

// ── Test helpers ─────────────────────────────────────────────────────────────

// repoRoot walks up from the current directory to find the repo root
// (the directory containing go.mod). This lets tests use relative paths
// from the repo root regardless of where 'go test' runs.
func repoRoot(t *testing.T) string {
	t.Helper()
	dir, err := os.Getwd()
	if err != nil {
		t.Fatalf("getwd: %v", err)
	}
	for {
		if _, err := os.Stat(filepath.Join(dir, "go.mod")); err == nil {
			// Found go.mod in this directory. Step one level up to reach
			// the repo root (rips/) which contains data/calculation_formulas/.
			return filepath.Dir(dir)
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			t.Fatal("could not find go.mod walking up from working directory")
		}
		dir = parent
	}
}

// chdir changes the working directory and returns the original, allowing
// callers to defer the restoration.
func chdir(t *testing.T, dir string) string {
	t.Helper()
	orig, err := os.Getwd()
	if err != nil {
		t.Fatalf("getwd: %v", err)
	}
	if err := os.Chdir(dir); err != nil {
		t.Fatalf("chdir to %q: %v", dir, err)
	}
	return orig
}
