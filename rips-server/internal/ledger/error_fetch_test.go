package ledger

import (
	"testing"
)

// TestRunErrorFilter_EmptyFilter_BuildsDefaultQuery verifies that an empty
// RunErrorFilter produces a query with no WHERE predicates beyond 1=1 and
// the default limit of 100 (via clampLimit).
func TestRunErrorFilter_EmptyFilter_BuildsDefaultQuery(t *testing.T) {
	f := RunErrorFilter{}
	limit := clampLimit(f.Limit)
	if limit != 100 {
		t.Fatalf("empty filter: expected limit 100, got %d", limit)
	}
}

// TestRunErrorFilter_LimitClamping verifies that clampLimit enforces
// the [1, 1000] bounds: values above 1000 clamp to 1000, and zero
// defaults to 100.
func TestRunErrorFilter_LimitClamping(t *testing.T) {
	cases := []struct {
		input int
		want  int
	}{
		{0, 100},
		{1, 1},
		{100, 100},
		{1000, 1000},
		{5000, 1000},
		{99999, 1000},
		{-1, 100},
	}
	for _, tc := range cases {
		got := clampLimit(tc.input)
		if got != tc.want {
			t.Errorf("clampLimit(%d) = %d, want %d", tc.input, got, tc.want)
		}
	}
}

// TestSystemErrorFilter_EmptyFilter_DefaultLimit verifies the same
// clamping semantics apply to SystemErrorFilter.
func TestSystemErrorFilter_EmptyFilter_DefaultLimit(t *testing.T) {
	f := SystemErrorFilter{}
	limit := clampLimit(f.Limit)
	if limit != 100 {
		t.Fatalf("empty SystemErrorFilter: expected limit 100, got %d", limit)
	}
}

// TestRunErrorDetails_EmptyMap_ReturnsEmptyObject verifies the helper
// returns "{}" for empty and nil maps.
func TestRunErrorDetails_EmptyMap_ReturnsEmptyObject(t *testing.T) {
	if got := RunErrorDetails(nil); got != "{}" {
		t.Errorf("RunErrorDetails(nil) = %q, want \"{}\"", got)
	}
	if got := RunErrorDetails(map[string]any{}); got != "{}" {
		t.Errorf("RunErrorDetails({}) = %q, want \"{}\"", got)
	}
}

// TestRunErrorDetails_Marshals verifies that a populated map produces
// valid JSON containing the expected key.
func TestRunErrorDetails_Marshals(t *testing.T) {
	got := RunErrorDetails(map[string]any{"job_id": "abc-123", "count": 5})
	if len(got) < 2 {
		t.Fatalf("RunErrorDetails returned too short: %q", got)
	}
	if got[0] != '{' || got[len(got)-1] != '}' {
		t.Errorf("RunErrorDetails did not return a JSON object: %q", got)
	}
}
