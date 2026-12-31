// Package projassumptions lists available projection-assumptions TOML files
// from the data/projection-assumptions/ directory for the new-run form dropdown.
//
// The projection-assumptions TOML file controls four policyholder-behavior
// assumptions that are overlaid onto every product's FlexibleAssumptions at
// run time: lapse_prevention, premium_strategy, withdrawal_rate, and
// loan_utilization_rate. See docs/products/projection_assumptions_reference.md.
//
// The Go server lists what is available; the Rust engine reads the file
// directly. No data is copied — the path is passed via RunConfig.
package projassumptions

import (
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

const subdir = "projection-assumptions"

// ListFiles returns the base filenames (not full paths) of *.toml files in
// dataDir/projection-assumptions/, sorted alphabetically.
//
// Non-TOML files and subdirectories are skipped. A missing or empty directory
// returns nil, nil; an unreadable directory returns an error.
func ListFiles(dataDir string) ([]string, error) {
	dir := filepath.Join(dataDir, subdir)
	entries, err := os.ReadDir(dir)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, fmt.Errorf("read projection-assumptions dir: %w", err)
	}

	var files []string
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		if !strings.HasSuffix(strings.ToLower(e.Name()), ".toml") {
			continue
		}
		files = append(files, e.Name())
	}
	sort.Strings(files)
	return files, nil
}

// ValidateName returns true when name is a non-empty base filename (no path
// separators) that ends with ".toml" and is present in dataDir/projection-assumptions/.
// Use this to reject tampered form submissions before building the engine path.
func ValidateName(dataDir, name string) bool {
	if name == "" {
		return false
	}
	// Reject path traversal: only bare filenames are acceptable.
	if name != filepath.Base(name) {
		return false
	}
	if !strings.HasSuffix(strings.ToLower(name), ".toml") {
		return false
	}
	path := filepath.Join(dataDir, subdir, name)
	_, err := os.Stat(path)
	return err == nil
}

// EnginePath converts a validated base filename into the relative path the
// engine expects (relative to data_dir). The engine resolves it under its own
// data_dir at start-up, so we return "projection-assumptions/<name>".
func EnginePath(name string) string {
	return filepath.Join(subdir, name)
}
