package contractsource

import (
	"context"
	"os"
	"path/filepath"
	"strings"
)

// CSVSource lists contract CSV files in a data directory.
// The Rust engine reads these files directly via the file path.
type CSVSource struct {
	dataDir string
}

// NewCSVSource creates a CSV-based contract source.
func NewCSVSource(dataDir string) *CSVSource {
	return &CSVSource{dataDir: dataDir}
}

func (s *CSVSource) Name() string { return "CSV" }

func (s *CSVSource) Available() bool {
	dir := filepath.Join(s.dataDir, "contracts")
	info, err := os.Stat(dir)
	return err == nil && info.IsDir()
}

func (s *CSVSource) ListSnapshots(_ context.Context) ([]Snapshot, error) {
	dir := filepath.Join(s.dataDir, "contracts")
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil, err
	}

	var snapshots []Snapshot
	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".csv") {
			continue
		}
		relPath := filepath.Join("contracts", e.Name())
		snapshots = append(snapshots, Snapshot{
			ID:    relPath,
			Label: e.Name(),
		})
	}
	return snapshots, nil
}
