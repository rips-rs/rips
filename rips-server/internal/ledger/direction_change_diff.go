package ledger

import (
	"context"
	"math"
	"sort"

	"github.com/google/uuid"
)

// DirectionChangeKey identifies the same logical event across two runs.
//
// Direction-change events are deterministic given the same projection
// inputs (the detector's baseline is a per-block rolling single-observation
// window — same block at the same month with a similar baseline produces
// the same `kind`). When two runs differ in assumptions or scenarios, the
// SET of (block, month, kind) triples that fire often differs even when
// the same triple's MAGNITUDE differs — both axes are interesting.
type DirectionChangeKey struct {
	BlockID string
	Month   uint32
	Kind    string
}

// DirectionChangeShift is one event that fired in both runs but with a
// changed magnitude. The shift is `abs(percentage_change_a - percentage_change_b)`,
// rendered as a sortable scalar so the analyzer surfaces the biggest movers
// first.
type DirectionChangeShift struct {
	Key   DirectionChangeKey
	A     DirectionChangeRow
	B     DirectionChangeRow
	Shift float64 // |A.PercentageChange - B.PercentageChange|
}

// CrossRunDiff partitions two runs' direction-change events into three
// disjoint buckets keyed on (block_id, month, kind):
//
//   - OnlyInA: events that fired in run A but not in run B at the same key
//   - OnlyInB: events that fired in run B but not in run A at the same key
//   - Shifted: events that fired in both runs at the same key, with the
//     magnitude of the change documented as `Shift` (sorted descending
//     so the biggest movers float to the top of any UI rendering)
//
// `RunIDA` and `RunIDB` are echoed back so callers don't have to thread
// them separately through the rendering layer.
type CrossRunDiff struct {
	RunIDA  uuid.UUID
	RunIDB  uuid.UUID
	OnlyInA []DirectionChangeRow
	OnlyInB []DirectionChangeRow
	Shifted []DirectionChangeShift
}

// FetchAndCompareDirectionChanges loads both runs' events from ClickHouse
// and computes the cross-run diff. Returns the partitioned result with
// `Shifted` sorted by descending magnitude. ClickHouse failure on either
// fetch propagates up — callers render an "unavailable" state.
//
// The comparison is symmetric apart from the field names — `OnlyInA` and
// `OnlyInB` echo the input order so the UI can label them with the user's
// own choice of "base" and "other".
func (c *CHClient) FetchAndCompareDirectionChanges(
	ctx context.Context,
	runIDA, runIDB uuid.UUID,
) (*CrossRunDiff, error) {
	a, err := c.FetchDirectionChanges(ctx, runIDA)
	if err != nil {
		return nil, err
	}
	b, err := c.FetchDirectionChanges(ctx, runIDB)
	if err != nil {
		return nil, err
	}
	diff := DiffDirectionChanges(a, b)
	diff.RunIDA = runIDA
	diff.RunIDB = runIDB
	return diff, nil
}

// DiffDirectionChanges computes the cross-run diff from two pre-fetched
// event slices. Exposed separately so unit tests don't need a ClickHouse
// fixture to exercise the diff logic.
//
// Complexity: O(n + m) — each row is hashed into a map once and the
// inner-join walk over A's keys is constant-time per lookup. Direction-
// change event counts are typically <1000 per run, so even the worst-case
// allocation cost is trivial.
func DiffDirectionChanges(a, b []DirectionChangeRow) *CrossRunDiff {
	indexB := make(map[DirectionChangeKey]DirectionChangeRow, len(b))
	for _, row := range b {
		indexB[keyOf(row)] = row
	}

	out := &CrossRunDiff{}

	// Partition A: each row is either in B (potential Shifted) or not (OnlyInA).
	seenInBoth := make(map[DirectionChangeKey]struct{}, len(a))
	for _, rowA := range a {
		key := keyOf(rowA)
		rowB, ok := indexB[key]
		if !ok {
			out.OnlyInA = append(out.OnlyInA, rowA)
			continue
		}
		seenInBoth[key] = struct{}{}
		out.Shifted = append(out.Shifted, DirectionChangeShift{
			Key:   key,
			A:     rowA,
			B:     rowB,
			Shift: math.Abs(rowA.PercentageChange - rowB.PercentageChange),
		})
	}

	// Walk B: anything not seen in the inner-join is OnlyInB.
	for _, rowB := range b {
		key := keyOf(rowB)
		if _, both := seenInBoth[key]; !both {
			out.OnlyInB = append(out.OnlyInB, rowB)
		}
	}

	// Surface biggest movers first. Tie-break on (month, block_id, kind)
	// so the order is deterministic across calls — important for tests
	// and reproducible audit references.
	sort.SliceStable(out.Shifted, func(i, j int) bool {
		if out.Shifted[i].Shift != out.Shifted[j].Shift {
			return out.Shifted[i].Shift > out.Shifted[j].Shift
		}
		ki, kj := out.Shifted[i].Key, out.Shifted[j].Key
		if ki.Month != kj.Month {
			return ki.Month < kj.Month
		}
		if ki.BlockID != kj.BlockID {
			return ki.BlockID < kj.BlockID
		}
		return ki.Kind < kj.Kind
	})

	return out
}

func keyOf(r DirectionChangeRow) DirectionChangeKey {
	return DirectionChangeKey{
		BlockID: r.BlockID,
		Month:   r.Month,
		Kind:    r.Kind,
	}
}
