package web

import (
	"os"
	"path/filepath"
	"testing"
)

// Regression: the new-run form's "Holdings File" dropdown previously listed
// every .csv in data/inforce/, including fund_buckets.csv (IUL/VUL bucket
// data) and policies.csv (inforce policies). Selecting either fast-failed
// the engine with `Required column 'cusip' not found in CSV headers`.
//
// listHoldingsFiles filters by reading each CSV's header row and keeping
// only files with a "cusip" column.
func TestListHoldingsFiles_OnlyFilesWithCusipHeader(t *testing.T) {
	dir := t.TempDir()
	inforce := filepath.Join(dir, "inforce")
	if err := os.MkdirAll(inforce, 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}

	fixtures := map[string]string{
		"sample_holdings.csv":       "cusip,description,asset_class,par_value\n91282CJZ5,UST,USGovt,1000000\n",
		"nport_sample_holdings.csv": "CUSIP,Description,Asset_Class\n91282CJZ5,UST,USGovt\n", // case-insensitive match
		"fund_buckets.csv":          "policy_id,bucket_seq,bucket_kind,value\n1,1,FixedAccount,1000\n",
		"policies.csv":              "policy_id,product,issue_age\n1,UL,35\n",
		"empty.csv":                 "",
		"not_csv.txt":               "cusip,description\n123,test\n", // wrong extension; must skip
	}
	for name, content := range fixtures {
		if err := os.WriteFile(filepath.Join(inforce, name), []byte(content), 0o644); err != nil {
			t.Fatalf("write %s: %v", name, err)
		}
	}

	got := listHoldingsFiles(dir)

	want := map[string]bool{
		filepath.Join("inforce", "sample_holdings.csv"):       true,
		filepath.Join("inforce", "nport_sample_holdings.csv"): true,
	}
	if len(got) != len(want) {
		t.Fatalf("expected %d holdings files, got %d: %v", len(want), len(got), got)
	}
	for _, p := range got {
		if !want[p] {
			t.Errorf("unexpected file in result: %q (must have a cusip header)", p)
		}
	}
	for p := range want {
		found := false
		for _, g := range got {
			if g == p {
				found = true
				break
			}
		}
		if !found {
			t.Errorf("expected %q in result, missing", p)
		}
	}
}

func TestListHoldingsFiles_MissingDir(t *testing.T) {
	got := listHoldingsFiles(t.TempDir()) // no inforce subdir
	if got != nil {
		t.Errorf("expected nil for missing dir, got %v", got)
	}
}

func TestCsvHasColumn(t *testing.T) {
	dir := t.TempDir()
	cases := []struct {
		name    string
		content string
		col     string
		want    bool
	}{
		{"exact match", "cusip,description\nA,B\n", "cusip", true},
		{"case insensitive", "CUSIP,Description\nA,B\n", "cusip", true},
		{"trimmed whitespace", " cusip , description \nA,B\n", "cusip", true},
		{"missing column", "policy_id,bucket_kind\n1,Fixed\n", "cusip", false},
		{"empty file", "", "cusip", false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			path := filepath.Join(dir, tc.name+".csv")
			if err := os.WriteFile(path, []byte(tc.content), 0o644); err != nil {
				t.Fatalf("write: %v", err)
			}
			if got := csvHasColumn(path, tc.col); got != tc.want {
				t.Errorf("csvHasColumn(%q, %q) = %v, want %v", path, tc.col, got, tc.want)
			}
		})
	}
}
