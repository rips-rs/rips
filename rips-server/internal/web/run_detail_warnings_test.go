package web

import (
	"bytes"
	"strings"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
)

func TestRunDetailTemplate_ClickHouseWarnings(t *testing.T) {
	run := &catalog.Run{
		RunID:               "11111111-1111-1111-1111-111111111111",
		RunName:             "detail-test",
		Status:              "completed",
		ProjectionStartDate: "2026-01-01",
	}

	// Without warnings: alert banner must be absent.
	var cleanBuf bytes.Buffer
	if err := runDetailTmpl.ExecuteTemplate(&cleanBuf, "layout", runDetailData{Run: run}); err != nil {
		t.Fatalf("render clean run_detail: %v", err)
	}
	if strings.Contains(cleanBuf.String(), "Some ClickHouse sections could not be loaded") {
		t.Errorf("clean run_detail should not render ClickHouse warning banner")
	}

	// With warnings: alert banner must surface every warning safely.
	var warnBuf bytes.Buffer
	err := runDetailTmpl.ExecuteTemplate(&warnBuf, "layout", runDetailData{
		Run: run,
		ClickHouseWarnings: []string{
			"Trace availability check failed (ClickHouse error)",
			"Scenario-based reserves unavailable (ClickHouse error)",
		},
	})
	if err != nil {
		t.Fatalf("render warned run_detail: %v", err)
	}
	html := warnBuf.String()
	for _, want := range []string{
		"Some ClickHouse sections could not be loaded",
		"Trace availability check failed (ClickHouse error)",
		"Scenario-based reserves unavailable (ClickHouse error)",
	} {
		if !strings.Contains(html, want) {
			t.Errorf("warned run_detail missing %q", want)
		}
	}
}
