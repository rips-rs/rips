package jobs

import (
	"fmt"
	"math/rand"
	"testing"
)

// BenchmarkSortByMonth measures the cost of sortByMonth at projection-realistic
// sizes. Production entries arrive in random order from `map[uint32]*…`
// iteration, so we pre-shuffle a pool of N copies and rotate through them
// — keeps the timed region pure sort, no per-iter shuffle overhead.
func BenchmarkSortByMonth(b *testing.B) {
	for _, n := range []int{12, 60, 120, 600, 1200} {
		b.Run(fmt.Sprintf("n=%d", n), func(b *testing.B) {
			runSortBench(b, n, sortByMonth)
		})
	}
}

// BenchmarkSortByMonthInsertion is the pre-fix insertion-sort baseline so
// the perf win can be measured directly. Same shuffled inputs.
func BenchmarkSortByMonthInsertion(b *testing.B) {
	for _, n := range []int{12, 60, 120, 600, 1200} {
		b.Run(fmt.Sprintf("n=%d", n), func(b *testing.B) {
			runSortBench(b, n, sortByMonthInsertion)
		})
	}
}

// sortByMonthInsertion is the pre-fix implementation kept here for A/B.
func sortByMonthInsertion(entries []*BlockMonthResultEntry) {
	for i := 1; i < len(entries); i++ {
		for j := i; j > 0 && entries[j].Month < entries[j-1].Month; j-- {
			entries[j], entries[j-1] = entries[j-1], entries[j]
		}
	}
}

const benchPoolSize = 32 // distinct shuffles to rotate through

func runSortBench(b *testing.B, n int, sortFn func([]*BlockMonthResultEntry)) {
	r := rand.New(rand.NewSource(1))

	// Build `benchPoolSize` independent shuffled inputs upfront.
	pool := make([][]*BlockMonthResultEntry, benchPoolSize)
	for p := range pool {
		entries := make([]*BlockMonthResultEntry, n)
		for i := range entries {
			entries[i] = &BlockMonthResultEntry{Month: uint32(i)}
		}
		r.Shuffle(n, func(i, j int) { entries[i], entries[j] = entries[j], entries[i] })
		pool[p] = entries
	}

	// Working copy reused per iteration; we copy the source pool entry's
	// pointers into it so each timed call starts from a freshly shuffled
	// state without allocating.
	work := make([]*BlockMonthResultEntry, n)

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		copy(work, pool[i&(benchPoolSize-1)])
		sortFn(work)
	}
}
