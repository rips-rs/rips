package engine

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func writePanicFile(t *testing.T, dir, runID, content string) string {
	t.Helper()
	path := filepath.Join(dir, runID+"_panic.json")
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatalf("write panic file: %v", err)
	}
	return path
}

func TestReadPanicFile_ReturnsParsedInfo(t *testing.T) {
	dir := t.TempDir()
	runID := "test-run-abc"

	payload := PanicInfo{
		RunID:      runID,
		OccurredAt: "2026-05-11T00:00:00.000Z",
		Message:    "test panic message",
		Location:   "main.rs:42",
	}
	b, _ := json.Marshal(payload)
	writePanicFile(t, dir, runID, string(b))

	got, err := readPanicFile(dir, runID)
	if err != nil {
		t.Fatalf("readPanicFile returned unexpected error: %v", err)
	}
	if got == nil {
		t.Fatal("expected non-nil PanicInfo")
	}
	if got.RunID != runID {
		t.Errorf("RunID: got %q, want %q", got.RunID, runID)
	}
	if got.Message != "test panic message" {
		t.Errorf("Message: got %q, want %q", got.Message, "test panic message")
	}
	if got.OccurredAt != "2026-05-11T00:00:00.000Z" {
		t.Errorf("OccurredAt: got %q", got.OccurredAt)
	}
	if got.Location != "main.rs:42" {
		t.Errorf("Location: got %q", got.Location)
	}

	// File must be deleted after read (REQ-030).
	path := filepath.Join(dir, runID+"_panic.json")
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Error("panic file was not deleted after readPanicFile")
	}
}

func TestReadPanicFile_FileAbsent_ReturnsNilNil(t *testing.T) {
	dir := t.TempDir()

	pi, err := readPanicFile(dir, "no-such-run")
	if err != nil {
		t.Fatalf("expected nil error for absent file, got: %v", err)
	}
	if pi != nil {
		t.Fatalf("expected nil PanicInfo for absent file, got: %+v", pi)
	}
}

func TestReadPanicFile_EmptyFile_ReturnsNilNil(t *testing.T) {
	dir := t.TempDir()
	runID := "empty-run"
	writePanicFile(t, dir, runID, "")

	pi, err := readPanicFile(dir, runID)
	if err != nil {
		t.Fatalf("expected nil error for empty file, got: %v", err)
	}
	if pi != nil {
		t.Fatalf("expected nil PanicInfo for empty file, got: %+v", pi)
	}

	// Empty file should still be removed.
	path := filepath.Join(dir, runID+"_panic.json")
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Error("empty panic file was not deleted")
	}
}

func TestReadPanicFile_InvalidJSON_ReturnsError(t *testing.T) {
	dir := t.TempDir()
	runID := "bad-json-run"
	path := writePanicFile(t, dir, runID, "not json")

	pi, err := readPanicFile(dir, runID)
	if err == nil {
		t.Fatal("expected error for invalid JSON, got nil")
	}
	if pi != nil {
		t.Fatal("expected nil PanicInfo on parse error")
	}
	// Error must reference the path for actionable debugging.
	if !strings.Contains(err.Error(), path) {
		t.Errorf("error must contain path %q: %v", path, err)
	}
}

func TestReadPanicFile_AlwaysDeletesFile(t *testing.T) {
	dir := t.TempDir()
	runID := "delete-on-error"
	writePanicFile(t, dir, runID, "not valid json at all")

	// Even though parse will fail, the file must be removed (REQ-030).
	_, _ = readPanicFile(dir, runID)

	path := filepath.Join(dir, runID+"_panic.json")
	if _, statErr := os.Stat(path); !os.IsNotExist(statErr) {
		t.Error("panic file was not deleted even after parse failure")
	}
}

func TestPeekPanicFile_PreservesFile(t *testing.T) {
	dir := t.TempDir()
	runID := "preserve-for-upload"
	payload := PanicInfo{
		RunID:      runID,
		OccurredAt: "2026-05-11T00:00:00.000Z",
		Message:    "warm panic",
		Location:   "main.rs:99",
	}
	b, _ := json.Marshal(payload)
	path := writePanicFile(t, dir, runID, string(b))

	got, err := PeekPanicFile(dir, runID)
	if err != nil {
		t.Fatalf("PeekPanicFile returned unexpected error: %v", err)
	}
	if got == nil || got.Message != "warm panic" {
		t.Fatalf("PeekPanicFile = %+v, want message 'warm panic'", got)
	}
	if _, statErr := os.Stat(path); statErr != nil {
		t.Fatalf("expected PeekPanicFile to preserve %s on disk: %v", path, statErr)
	}
}
