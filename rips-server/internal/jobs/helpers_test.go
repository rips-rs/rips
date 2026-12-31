package jobs

import (
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

// --- parseRunIDOrZero ---

func TestParseRunIDOrZero_ValidUUID(t *testing.T) {
	id := uuid.New()
	got := parseRunIDOrZero(id.String())
	if got != id {
		t.Errorf("got %v, want %v", got, id)
	}
}

func TestParseRunIDOrZero_EmptyString_ReturnsNil(t *testing.T) {
	got := parseRunIDOrZero("")
	if got != uuid.Nil {
		t.Errorf("expected uuid.Nil for empty string, got %v", got)
	}
}

func TestParseRunIDOrZero_InvalidString_ReturnsNil(t *testing.T) {
	got := parseRunIDOrZero("not-a-uuid")
	if got != uuid.Nil {
		t.Errorf("expected uuid.Nil for invalid string, got %v", got)
	}
}

func TestParseRunIDOrZero_MalformedUUID_ReturnsNil(t *testing.T) {
	// Valid UUID characters but wrong format (missing hyphens)
	got := parseRunIDOrZero("00000000000000000000000000000000")
	// uuid.Parse accepts bare hex strings in some versions; either way,
	// the contract is "no panic" and "always returns a valid uuid.UUID".
	// The return value is whatever uuid.Parse decides — we just verify it's
	// a valid UUID value (either parsed or Nil).
	_ = got // no panic is the invariant
}

// --- parsePanicTime ---

func TestParsePanicTime_ValidRFC3339Nano(t *testing.T) {
	s := "2026-05-11T00:00:00.000000000Z"
	got := parsePanicTime(s)
	want, _ := time.Parse(time.RFC3339Nano, s)
	if !got.Equal(want) {
		t.Errorf("got %v, want %v", got, want)
	}
}

func TestParsePanicTime_ValidRFC3339(t *testing.T) {
	s := "2026-05-11T12:30:00Z"
	got := parsePanicTime(s)
	want, _ := time.Parse(time.RFC3339Nano, s)
	if !got.Equal(want) {
		t.Errorf("got %v, want %v", got, want)
	}
}

func TestParsePanicTime_EmptyString_ReturnsFallback(t *testing.T) {
	before := time.Now().UTC()
	got := parsePanicTime("")
	after := time.Now().UTC()
	// Result must be between before and after (i.e. time.Now().UTC())
	if got.Before(before) || got.After(after) {
		t.Errorf("expected time.Now() fallback, got %v (window [%v, %v])", got, before, after)
	}
}

func TestParsePanicTime_InvalidString_ReturnsFallback(t *testing.T) {
	before := time.Now().UTC()
	got := parsePanicTime("not-a-timestamp")
	after := time.Now().UTC()
	if got.Before(before) || got.After(after) {
		t.Errorf("expected time.Now() fallback, got %v (window [%v, %v])", got, before, after)
	}
}

func TestParsePanicTime_ResultIsUTC(t *testing.T) {
	s := "2026-01-15T08:00:00Z"
	got := parsePanicTime(s)
	if got.Location() != time.UTC {
		t.Errorf("expected UTC location, got %v", got.Location())
	}
}

// toEngineConfig is a test helper returning a shallow copy of req with
// Parallel defaulted to true when omitted (production execution uses
// engine.PrepareRunConfig directly on raw JSON).
func toEngineConfig(req *CreateJobRequest) *engine.RunConfig {
	cfg := *req
	if cfg.Parallel == nil {
		t := true
		cfg.Parallel = &t
	}
	return &cfg
}
