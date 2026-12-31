package jobs

import (
	"strings"
	"testing"
)

func TestSearchJobsSQL_MatchesShortCodePrefix(t *testing.T) {
	if !strings.Contains(searchJobsSQL, "('J-' || id::text) ILIKE $1") {
		t.Fatalf("searchJobsSQL must match 'J-' short-code prefix against id::text:\n%s", searchJobsSQL)
	}
	if !strings.Contains(searchJobsSQL, "COALESCE(run_name, '') ILIKE $1") {
		t.Fatalf("searchJobsSQL must match run_name:\n%s", searchJobsSQL)
	}

	cases := []struct {
		query string
		want  string
	}{
		{"J-ab12", "%J-ab12%"},
		{"  j-ab12  ", "%j-ab12%"},
		{"ab12", "%ab12%"},
		{"Q4 UL Run", "%Q4 UL Run%"},
	}
	for _, tc := range cases {
		if got := buildJobSearchPattern(tc.query); got != tc.want {
			t.Errorf("buildJobSearchPattern(%q) = %q, want %q", tc.query, got, tc.want)
		}
	}
}
