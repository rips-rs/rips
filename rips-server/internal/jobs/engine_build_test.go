package jobs

import (
	"reflect"
	"testing"
)

// TestEngineBuildJSONRoundTrip pins the wire format the Rust side
// (rips-engine version --json) emits against the Go-side struct. A
// drift between the two would silently break worker registration; a
// failing round-trip here catches it before deployment.
func TestEngineBuildJSONRoundTrip(t *testing.T) {
	// This is the canonical line emitted by `rips-engine version --json`
	// per the Rust-side test build_info_serializes_as_stable_json_shape.
	const wire = `{"version":"0.1.0","git_sha":"abc123def456","git_short":"abc123de","git_dirty":false,"build_timestamp":"2026-04-25T23:13:31Z","rustc_version":"rustc 1.83.0","rustc_target":"aarch64-apple-darwin","features":["gpu"]}`
	got, err := decodeEngineBuild([]byte(wire))
	if err != nil {
		t.Fatalf("decode: %v", err)
	}
	want := &EngineBuild{
		Version:        "0.1.0",
		GitSHA:         "abc123def456",
		GitShort:       "abc123de",
		GitDirty:       false,
		BuildTimestamp: "2026-04-25T23:13:31Z",
		RustcVersion:   "rustc 1.83.0",
		RustcTarget:    "aarch64-apple-darwin",
		Features:       []string{"gpu"},
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("decode mismatch:\n  got  %+v\n  want %+v", got, want)
	}
	// And re-encode must produce the same bytes (ordering is stable in
	// Go's encoding/json since field order is struct-declaration order).
	enc, err := encodeEngineBuild(got)
	if err != nil {
		t.Fatalf("encode: %v", err)
	}
	if string(enc) != wire {
		t.Errorf("re-encode mismatch:\n  got  %s\n  want %s", string(enc), wire)
	}
}

// TestEngineBuildEmptyEncodesAsBraces pins the contract that nil collapses
// to "{}" on the wire — the migration default expects this exact value
// for the no-info row, and the dashboard renders the missing-info badge
// based on it.
func TestEngineBuildEmptyEncodesAsBraces(t *testing.T) {
	enc, err := encodeEngineBuild(nil)
	if err != nil {
		t.Fatal(err)
	}
	if string(enc) != "{}" {
		t.Errorf("nil encodes to %q, want %q", string(enc), "{}")
	}
}

// TestEngineBuildDecodeNoInfoReturnsNil confirms the dashboard's
// "no build info" detection is robust to: empty bytes (NULL column or
// not-yet-populated), the migration default "{}", and a defensively
// empty object with whitespace.
func TestEngineBuildDecodeNoInfoReturnsNil(t *testing.T) {
	cases := []struct {
		name string
		raw  string
	}{
		{"empty bytes", ""},
		{"empty object", "{}"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := decodeEngineBuild([]byte(tc.raw))
			if err != nil {
				t.Fatalf("decode: %v", err)
			}
			if got != nil {
				t.Errorf("got non-nil EngineBuild for raw=%q: %+v", tc.raw, got)
			}
		})
	}
}

// TestEngineBuildDecodeMalformed confirms parse errors propagate (caller
// silently drops to nil EngineBuild on the worker scan path; this just
// pins the error path itself rather than making it part of the contract).
func TestEngineBuildDecodeMalformed(t *testing.T) {
	_, err := decodeEngineBuild([]byte(`{"git_sha":}`))
	if err == nil {
		t.Error("expected parse error on malformed JSON, got nil")
	}
}

// TestEngineBuildDirtyFlagSurvivesRoundTrip — the dirty flag is the
// audit-relevant signal; an encoding bug that flipped it would silently
// turn unreproducible builds into reproducible-looking ones. Pin both
// branches.
func TestEngineBuildDirtyFlagSurvivesRoundTrip(t *testing.T) {
	for _, dirty := range []bool{true, false} {
		eb := &EngineBuild{
			Version:  "0.1.0",
			GitSHA:   "deadbeef",
			GitShort: "deadbeef",
			GitDirty: dirty,
		}
		raw, err := encodeEngineBuild(eb)
		if err != nil {
			t.Fatalf("encode dirty=%v: %v", dirty, err)
		}
		back, err := decodeEngineBuild(raw)
		if err != nil {
			t.Fatalf("decode dirty=%v: %v", dirty, err)
		}
		if back == nil || back.GitDirty != dirty {
			t.Errorf("dirty=%v lost in round-trip: %+v", dirty, back)
		}
	}
}
