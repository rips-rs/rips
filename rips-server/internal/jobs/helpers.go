package jobs

import (
	"time"

	"github.com/google/uuid"
)

// parseRunIDOrZero parses s as a UUID. Returns uuid.Nil on any parse failure,
// so callers never get a panic from a bad run_id string.
func parseRunIDOrZero(s string) uuid.UUID {
	if s == "" {
		return uuid.Nil
	}
	id, err := uuid.Parse(s)
	if err != nil {
		return uuid.Nil
	}
	return id
}

// parsePanicTime parses s as an RFC 3339 timestamp. Falls back to
// time.Now().UTC() on empty string or parse failure so callers always
// have a valid OccurredAt for the run_errors row.
func parsePanicTime(s string) time.Time {
	if s == "" {
		return time.Now().UTC()
	}
	t, err := time.Parse(time.RFC3339Nano, s)
	if err != nil {
		return time.Now().UTC()
	}
	return t
}
