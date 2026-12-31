package engine

import (
	"bufio"
	"bytes"
	"io"
	"log/slog"
)

// maxEventLineBytes caps a single JSON-lines event read from engine stdout.
// No structured ProgressEvent variant scales with run size (they are all flat
// scalars, a few hundred bytes) — only free-text error/message strings can
// grow, so a line past this cap is a runaway diagnostic, not data worth
// stalling the run for.
const maxEventLineBytes = 1 << 20 // 1MB

// ScanEvents reads JSON-lines ProgressEvents from r until EOF, invoking
// onEvent for each parsed event. Empty lines are skipped; unparseable lines
// are logged at Warn and skipped.
//
// Lines longer than maxEventLineBytes are DRAINED and skipped (with a Warn),
// and scanning continues. This is the load-bearing property: the previous
// bufio.Scanner-based loops stopped reading entirely on ErrTooLong, after
// which the engine could block forever writing to the full stdout pipe while
// the caller sat in cmd.Wait() — a wedged job that survived until a server
// restart. One dropped oversized diagnostic line is recoverable (the stderr
// tail and exit code still carry the failure); a dead event stream is not.
//
// Returns nil on EOF, or the underlying read error.
func ScanEvents(r io.Reader, onEvent func(*ProgressEvent)) error {
	br := bufio.NewReaderSize(r, 64*1024)
	err := scanEventsUntil(br, func(ev *ProgressEvent) bool {
		onEvent(ev)
		return false
	})
	if err == io.EOF {
		return nil
	}
	return err
}

// scanEventsUntil reads JSON-lines ProgressEvents from an existing
// bufio.Reader until EOF or until onEvent returns stop=true. Sharing the
// bufio.Reader allows WarmPool to read multiple consecutive jobs from one
// persistent engine stdout pipe without losing read-ahead buffered bytes
// between jobs.
func scanEventsUntil(br *bufio.Reader, onEvent func(*ProgressEvent) (stop bool)) error {
	var buf []byte
	tooLong := false
	stopped := false

	// deliver parses one complete line and hands it to onEvent.
	deliver := func(line []byte) {
		line = bytes.TrimSuffix(line, []byte("\n"))
		line = bytes.TrimSuffix(line, []byte("\r"))
		if len(line) == 0 {
			return
		}
		ev, err := ParseEvent(line)
		if err != nil {
			slog.Warn("unparseable engine output", "line", string(line), "error", err)
			return
		}
		if onEvent(ev) {
			stopped = true
		}
	}

	for {
		chunk, err := br.ReadSlice('\n')
		if !tooLong {
			buf = append(buf, chunk...)
			if len(buf) > maxEventLineBytes {
				slog.Warn("skipping oversized engine event line",
					"bytes_so_far", len(buf), "cap", maxEventLineBytes)
				tooLong = true
				buf = buf[:0]
			}
		}
		// In drain mode (tooLong) chunks are discarded until the line's newline.

		switch err {
		case nil:
			// Reached a newline: deliver the line, or finish the drain.
			if tooLong {
				tooLong = false
			} else {
				deliver(buf)
				buf = buf[:0]
				if stopped {
					return nil
				}
			}
		case bufio.ErrBufferFull:
			// Mid-line; keep accumulating (or draining).
		case io.EOF:
			if !tooLong {
				deliver(buf)
			}
			return io.EOF
		default:
			return err
		}
	}
}
