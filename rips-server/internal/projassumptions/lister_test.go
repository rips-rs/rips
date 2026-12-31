package projassumptions_test

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/projassumptions"
)

// mkDataDir creates a temp root with a projection-assumptions subdirectory
// populated with the given filenames (empty content is fine — ListFiles only
// reads directory entries, not file contents).
func mkDataDir(t *testing.T, names ...string) string {
	t.Helper()
	root := t.TempDir()
	dir := filepath.Join(root, "projection-assumptions")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("mkDataDir: %v", err)
	}
	for _, n := range names {
		p := filepath.Join(dir, n)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatalf("mkDataDir mkdir: %v", err)
		}
		// Subdirectory sentinel: if name ends with "/" treat as dir.
		if filepath.Base(n) == "" {
			continue
		}
		if err := os.WriteFile(p, []byte("# placeholder\n"), 0o644); err != nil {
			t.Fatalf("mkDataDir write %s: %v", n, err)
		}
	}
	return root
}

// ─── ListFiles ────────────────────────────────────────────────────────────────

func TestListFiles_Empty(t *testing.T) {
	root := mkDataDir(t) // dir exists but is empty
	files, err := projassumptions.ListFiles(root)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(files) != 0 {
		t.Errorf("expected empty list, got %v", files)
	}
}

func TestListFiles_MissingDir(t *testing.T) {
	root := t.TempDir() // no projection-assumptions subdir
	files, err := projassumptions.ListFiles(root)
	if err != nil {
		t.Fatalf("missing dir should return nil error, got %v", err)
	}
	if files != nil {
		t.Errorf("expected nil slice for missing dir, got %v", files)
	}
}

func TestListFiles_WithTOMLFiles(t *testing.T) {
	root := mkDataDir(t,
		"conservative.toml",
		"base.toml",
		"aggressive.toml",
	)
	files, err := projassumptions.ListFiles(root)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	want := []string{"aggressive.toml", "base.toml", "conservative.toml"}
	if len(files) != len(want) {
		t.Fatalf("expected %v, got %v", want, files)
	}
	for i, f := range files {
		if f != want[i] {
			t.Errorf("files[%d] = %q, want %q", i, f, want[i])
		}
	}
}

func TestListFiles_FiltersNonTOML(t *testing.T) {
	root := mkDataDir(t,
		"valid.toml",
		"ignore_me.csv",
		"also_ignore.json",
		"readme.md",
	)
	files, err := projassumptions.ListFiles(root)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(files) != 1 || files[0] != "valid.toml" {
		t.Errorf("expected [valid.toml], got %v", files)
	}
}

func TestListFiles_SkipsSubdirectories(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, "projection-assumptions")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	// A .toml file and a subdirectory that happens to be named *.toml-ish.
	if err := os.WriteFile(filepath.Join(dir, "real.toml"), []byte(""), 0o644); err != nil {
		t.Fatalf("write: %v", err)
	}
	if err := os.Mkdir(filepath.Join(dir, "subdir.toml"), 0o755); err != nil {
		t.Fatalf("mkdir subdir: %v", err)
	}

	files, err := projassumptions.ListFiles(root)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(files) != 1 || files[0] != "real.toml" {
		t.Errorf("expected [real.toml], got %v", files)
	}
}

// ─── ValidateName ─────────────────────────────────────────────────────────────

func TestValidateName_Valid(t *testing.T) {
	root := mkDataDir(t, "conservative.toml")
	if !projassumptions.ValidateName(root, "conservative.toml") {
		t.Error("expected true for existing file")
	}
}

func TestValidateName_Empty(t *testing.T) {
	root := mkDataDir(t, "x.toml")
	if projassumptions.ValidateName(root, "") {
		t.Error("empty name must be invalid")
	}
}

func TestValidateName_NotTOML(t *testing.T) {
	root := mkDataDir(t, "x.csv")
	if projassumptions.ValidateName(root, "x.csv") {
		t.Error("non-.toml name must be invalid")
	}
}

func TestValidateName_PathTraversal(t *testing.T) {
	root := mkDataDir(t, "real.toml")
	cases := []string{
		"../real.toml",
		"subdir/real.toml",
		"/etc/passwd",
	}
	for _, name := range cases {
		if projassumptions.ValidateName(root, name) {
			t.Errorf("path-traversal name %q must be invalid", name)
		}
	}
}

func TestValidateName_FileNotOnDisk(t *testing.T) {
	root := mkDataDir(t) // empty dir
	if projassumptions.ValidateName(root, "ghost.toml") {
		t.Error("non-existent file must be invalid")
	}
}

// ─── EnginePath ───────────────────────────────────────────────────────────────

func TestEnginePath(t *testing.T) {
	got := projassumptions.EnginePath("conservative.toml")
	// Must start with the subdir name and end with the filename.
	want := filepath.Join("projection-assumptions", "conservative.toml")
	if got != want {
		t.Errorf("EnginePath = %q, want %q", got, want)
	}
}
