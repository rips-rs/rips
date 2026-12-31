package engine

import (
	"errors"
	"io"
	"strings"
	"testing"
)

func collectEvents(t *testing.T, input string) []ProgressEvent {
	t.Helper()
	var got []ProgressEvent
	if err := ScanEvents(strings.NewReader(input), func(ev *ProgressEvent) {
		got = append(got, *ev)
	}); err != nil {
		t.Fatalf("ScanEvents: %v", err)
	}
	return got
}

func TestScanEventsNormalStream(t *testing.T) {
	input := `{"type":"phase","message":"loading contracts"}` + "\n" +
		`{"type":"run_completed"}` + "\n"
	got := collectEvents(t, input)
	if len(got) != 2 {
		t.Fatalf("got %d events, want 2: %+v", len(got), got)
	}
	if got[1].Type != EventRunCompleted {
		t.Errorf("second event type %q, want %q", got[1].Type, EventRunCompleted)
	}
}

func TestScanEventsSkipsEmptyAndUnparseableLines(t *testing.T) {
	input := "\n" +
		"not json at all\n" +
		`{"type":"run_completed"}` + "\n"
	got := collectEvents(t, input)
	if len(got) != 1 || got[0].Type != EventRunCompleted {
		t.Fatalf("got %+v, want just run_completed", got)
	}
}

func TestScanEventsDeliversFinalLineWithoutNewline(t *testing.T) {
	got := collectEvents(t, `{"type":"run_completed"}`)
	if len(got) != 1 || got[0].Type != EventRunCompleted {
		t.Fatalf("got %+v, want just run_completed", got)
	}
}

func TestScanEventsSurvivesOversizedLine(t *testing.T) {
	// The regression this helper exists for: a >1MB line previously killed
	// the whole scan loop (bufio.Scanner ErrTooLong), losing every later
	// event — including run_completed — and leaving the engine blocked on a
	// full stdout pipe. The oversized line must be skipped and scanning must
	// continue.
	oversized := `{"type":"validation_error","message":"` +
		strings.Repeat("x", maxEventLineBytes+4096) + `"}`
	input := `{"type":"phase","message":"before"}` + "\n" +
		oversized + "\n" +
		`{"type":"run_completed"}` + "\n"

	got := collectEvents(t, input)
	if len(got) != 2 {
		t.Fatalf("got %d events, want 2 (oversized line skipped): %+v", len(got), got)
	}
	if got[0].Type != EventPhase || got[1].Type != EventRunCompleted {
		t.Errorf("events around the oversized line lost: %+v", got)
	}
}

func TestScanEventsOversizedLineAtEOF(t *testing.T) {
	// An oversized line with no trailing newline must not be delivered as a
	// truncated event, and must not error.
	input := `{"type":"phase","message":"before"}` + "\n" +
		strings.Repeat("y", maxEventLineBytes+4096)
	got := collectEvents(t, input)
	if len(got) != 1 || got[0].Type != EventPhase {
		t.Fatalf("got %+v, want just the phase event", got)
	}
}

type failingReader struct {
	data string
	err  error
	read bool
}

func (f *failingReader) Read(p []byte) (int, error) {
	if !f.read {
		f.read = true
		return copy(p, f.data), nil
	}
	return 0, f.err
}

func TestScanEventsReturnsReadError(t *testing.T) {
	wantErr := errors.New("pipe exploded")
	r := &failingReader{data: `{"type":"phase","message":"one"}` + "\n", err: wantErr}
	var got []ProgressEvent
	err := ScanEvents(r, func(ev *ProgressEvent) { got = append(got, *ev) })
	if !errors.Is(err, wantErr) {
		t.Fatalf("err = %v, want %v", err, wantErr)
	}
	if len(got) != 1 {
		t.Errorf("events before the error should still be delivered, got %+v", got)
	}
}

var _ io.Reader = (*failingReader)(nil)
