package engine

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
)

// PanicInfo holds the structured payload written by the Rust panic hook at
// crash time. Fields map directly to the JSON keys in {run_id}_panic.json.
// See src/bin/rips-engine/main.rs::build_panic_json.
type PanicInfo struct {
	RunID      string  `json:"run_id"`
	OccurredAt string  `json:"occurred_at"`
	Message    string  `json:"message"`
	Location   string  `json:"location"`
	Backtrace  *string `json:"backtrace,omitempty"`
}

// ReadPanicFile reads and parses the Rust panic file written at crash time.
// The file is always deleted after this call, even on parse failure, so it
// never accumulates as an orphan. Returns (nil, nil) when the file is absent
// or empty — that is the normal non-panic case. Returns (nil, error) on
// parse failure.
//
// outputDir is the runs subdirectory (e.g. "output/runs"), and runID is the
// job UUID string used as the file name prefix.
//
// REQ-006 (read and delete panic file), REQ-029 (absent → nil,nil),
// REQ-030 (file always deleted).
func ReadPanicFile(outputDir, runID string) (*PanicInfo, error) {
	return readPanicFileWithOpt(outputDir, runID, true)
}

// PeekPanicFile reads and parses the Rust panic file without deleting it.
// Remote workers use this when executing inside a WarmPool so the panic file
// remains on disk for uploadOutputs to transfer to the coordinator, where
// applyFailure reads and deletes it via ReadPanicFile.
func PeekPanicFile(outputDir, runID string) (*PanicInfo, error) {
	return readPanicFileWithOpt(outputDir, runID, false)
}

func readPanicFile(outputDir, runID string) (*PanicInfo, error) {
	return readPanicFileWithOpt(outputDir, runID, true)
}

func readPanicFileWithOpt(outputDir, runID string, remove bool) (*PanicInfo, error) {
	path := filepath.Join(outputDir, runID+"_panic.json")

	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil // normal case — no panic occurred
		}
		return nil, fmt.Errorf("read panic file %s: %w", path, err)
	}

	if remove {
		// Always delete, regardless of parse outcome (REQ-030).
		defer func() { _ = os.Remove(path) }()
	}

	if len(data) == 0 {
		return nil, nil // empty file — treat as absent
	}

	var pi PanicInfo
	if err := json.Unmarshal(data, &pi); err != nil {
		return nil, fmt.Errorf("parse panic file %s: %w", path, err)
	}
	return &pi, nil
}
