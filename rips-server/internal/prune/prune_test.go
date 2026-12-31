package prune

import (
	"bytes"
	"context"
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/ClickHouse/clickhouse-go/v2/lib/column"
	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"
)

func mkCand(name string, preserve bool, age time.Duration) RunCandidate {
	return RunCandidate{
		JobID:     uuid.New(),
		Status:    "completed",
		RunName:   name,
		Owner:     "test",
		CreatedAt: time.Now().Add(-age),
		Preserve:  preserve,
	}
}

// Newest-first ordering matches what the SQL ORDER BY created_at DESC
// produces. The helper builds that shape from a list of (name, preserve,
// "ago" duration).
func newestFirst(specs ...struct {
	name     string
	preserve bool
	age      time.Duration
}) []RunCandidate {
	out := make([]RunCandidate, 0, len(specs))
	for _, s := range specs {
		out = append(out, mkCand(s.name, s.preserve, s.age))
	}
	return out
}

func TestPartition_KeepN(t *testing.T) {
	cands := newestFirst(
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"newest", false, 1 * time.Minute},
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"middle", false, 2 * time.Minute},
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"oldest", false, 3 * time.Minute},
	)
	plan := partitionCandidates(cands, 1)
	if len(plan.Keep) != 1 || plan.Keep[0].RunName != "newest" {
		t.Errorf("expected to keep only `newest`, got %+v", plan.Keep)
	}
	if len(plan.Delete) != 2 {
		t.Errorf("expected to delete 2, got %d", len(plan.Delete))
	}
}

func TestPartition_PreservedAlwaysKept(t *testing.T) {
	// `preserved-old` is the oldest by far but preserved — must survive
	// even with keep=0.
	cands := newestFirst(
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"newest", false, 1 * time.Minute},
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"middle", false, 2 * time.Minute},
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"preserved-old", true, 10 * time.Minute},
	)
	plan := partitionCandidates(cands, 0)
	if len(plan.Delete) != 2 {
		t.Errorf("expected to delete the 2 non-preserved, got %d", len(plan.Delete))
	}
	if len(plan.Keep) != 1 || plan.Keep[0].RunName != "preserved-old" {
		t.Errorf("expected preserved-old to survive, got %+v", plan.Keep)
	}
	if plan.Keep[0].SkipReason != "preserved" {
		t.Errorf("expected SkipReason=preserved, got %q", plan.Keep[0].SkipReason)
	}
}

func TestPartition_PreservedDoesNotConsumeKeepSlot(t *testing.T) {
	// keep=2 with one preserved at the top. The preserved row must NOT
	// eat a keep slot — we should still keep the next 2 newest
	// non-preserved rows.
	cands := newestFirst(
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"preserved-newest", true, 1 * time.Minute},
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"a", false, 2 * time.Minute},
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"b", false, 3 * time.Minute},
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"c", false, 4 * time.Minute},
	)
	plan := partitionCandidates(cands, 2)
	if len(plan.Keep) != 3 {
		t.Errorf("expected 3 kept (1 preserved + 2 in keep window), got %d: %+v", len(plan.Keep), plan.Keep)
	}
	if len(plan.Delete) != 1 || plan.Delete[0].RunName != "c" {
		t.Errorf("expected to delete only `c`, got %+v", plan.Delete)
	}
}

func TestPartition_KeepLargerThanInput(t *testing.T) {
	cands := newestFirst(
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"a", false, 1 * time.Minute},
		struct {
			name     string
			preserve bool
			age      time.Duration
		}{"b", false, 2 * time.Minute},
	)
	plan := partitionCandidates(cands, 99)
	if len(plan.Delete) != 0 {
		t.Errorf("keep > N: nothing should be deleted, got %d", len(plan.Delete))
	}
	if len(plan.Keep) != 2 {
		t.Errorf("expected both kept, got %d", len(plan.Keep))
	}
}

func TestPartition_EmptyInput(t *testing.T) {
	plan := partitionCandidates(nil, 5)
	if len(plan.Delete) != 0 || len(plan.Keep) != 0 {
		t.Errorf("empty input: both lists should be empty")
	}
}

func TestSelectRunPartitioned_KeepsExactlyRunKeyedTables(t *testing.T) {
	got := selectRunPartitioned([]tableKey{
		{"policy_monthly_period", "run_id"},
		{"block_liability_monthly", "run_id"},
		{".inner_id.ec89f8c6-03cc-4484-8fbd-8dd9473b450e", "projection_run_id"},
		// Before 30_projection_transactions_by_run.sh: not droppable per run.
		{"projection_transactions", "(toYYYYMM(projection_date), projection_run_id)"},
		{"v_run_account_monthly", ""}, // the view name carries no key
		{"system_errors", "toYYYYMM(occurred_at)"},
	})
	want := []string{
		"policy_monthly_period",
		"block_liability_monthly",
		".inner_id.ec89f8c6-03cc-4484-8fbd-8dd9473b450e",
	}
	if len(got) != len(want) {
		t.Fatalf("got %v, want %v", got, want)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Errorf("got %v, want %v", got, want)
		}
	}
}

func TestPlanEngineRuns_DeletesOnlyOldUnjobbedUnprotectedRuns(t *testing.T) {
	now := time.Date(2026, 9, 28, 12, 0, 0, 0, time.UTC)
	cutoff := now.Add(-14 * 24 * time.Hour)
	old := now.Add(-30 * 24 * time.Hour)
	run := func(id string, first time.Time) EngineRun {
		return EngineRun{RunID: uuid.MustParse(id), FirstSeen: first}
	}
	withJob := run("11111111-0000-0000-0000-000000000001", old)
	protected := run("305d753e-0000-0000-0000-000000000002", old)
	recent := run("33333333-0000-0000-0000-000000000003", now.Add(-time.Hour))
	atCutoff := run("44444444-0000-0000-0000-000000000004", cutoff)
	scratch := run("55555555-0000-0000-0000-000000000005", old)

	plan := planEngineRuns(
		[]EngineRun{withJob, protected, recent, atCutoff, scratch},
		map[uuid.UUID]bool{withJob.RunID: true},
		[]string{"305d753e", "abc"}, // "abc" is too short to match anything
		cutoff,
	)
	if len(plan.Delete) != 1 || plan.Delete[0].RunID != scratch.RunID {
		t.Fatalf("expected only the old scratch run deleted, got %+v", plan.Delete)
	}
	reasons := map[uuid.UUID]string{}
	for _, r := range plan.Keep {
		reasons[r.RunID] = r.SkipReason
	}
	for id, want := range map[uuid.UUID]string{
		withJob.RunID:   "has a jobs row",
		protected.RunID: "protected",
		recent.RunID:    "newer than cutoff",
		atCutoff.RunID:  "newer than cutoff",
	} {
		if reasons[id] != want {
			t.Errorf("run %s: got %q, want %q", id, reasons[id], want)
		}
	}
}

func TestPartition_ExcludesActiveNonTerminalStatusesWithoutConsumingKeepSlots(t *testing.T) {
	now := time.Now()
	cands := []RunCandidate{
		{JobID: uuid.New(), Status: "pending", RunName: "p1", CreatedAt: now.Add(-1 * time.Minute)},
		{JobID: uuid.New(), Status: "queued", RunName: "q1", CreatedAt: now.Add(-2 * time.Minute)},
		{JobID: uuid.New(), Status: "running", RunName: "r1", CreatedAt: now.Add(-3 * time.Minute)},
		{JobID: uuid.New(), Status: "completed", RunName: "done-keep", CreatedAt: now.Add(-4 * time.Minute)},
		{JobID: uuid.New(), Status: "failed", RunName: "fail-prune", CreatedAt: now.Add(-5 * time.Minute)},
		{JobID: uuid.New(), Status: "cancelled", RunName: "cancel-prune", CreatedAt: now.Add(-6 * time.Minute)},
	}

	plan := partitionCandidates(cands, 1)
	if len(plan.Delete) != 2 {
		t.Fatalf("expected 2 deleted (fail-prune + cancel-prune), got %d: %+v", len(plan.Delete), plan.Delete)
	}
	if plan.Delete[0].RunName != "fail-prune" || plan.Delete[1].RunName != "cancel-prune" {
		t.Fatalf("unexpected delete list: %+v", plan.Delete)
	}

	reasons := map[string]string{}
	for _, k := range plan.Keep {
		reasons[k.RunName] = k.SkipReason
	}
	for name, want := range map[string]string{
		"p1":        "active (pending)",
		"q1":        "active (queued)",
		"r1":        "active (running)",
		"done-keep": "within keep window",
	} {
		if reasons[name] != want {
			t.Errorf("%s: SkipReason = %q, want %q", name, reasons[name], want)
		}
	}

	// Even with keep=0, active statuses are never deleted.
	planZero := partitionCandidates(cands, 0)
	for _, d := range planZero.Delete {
		if d.Status == "pending" || d.Status == "queued" || d.Status == "running" {
			t.Errorf("active job %s (%s) must never appear in Delete", d.RunName, d.Status)
		}
	}
}

func TestPartition_ProtectsParentOfUnprunedChildAndOrdersDeletedChildrenBeforeParents(t *testing.T) {
	now := time.Now()
	grandparentKeptID := uuid.New()
	parentKeptID := uuid.New()
	childKeptID := uuid.New()

	parentDelID := uuid.New()
	childDel1ID := uuid.New()
	childDel2ID := uuid.New()

	// Construct candidates where:
	// 1. childKept is kept (running) -> protects parentKept -> protects grandparentKept.
	// 2. parentDel and childDel1/childDel2 are all eligible for deletion, AND parentDel
	//    appears BEFORE childDel1/childDel2 in the input slice (simulating timestamp ties)
	//    to verify orderChildrenBeforeParents reorders children strictly before parent.
	cands := []RunCandidate{
		{JobID: childKeptID, ParentJobID: &parentKeptID, Status: "running", RunName: "kept-child", CreatedAt: now.Add(-1 * time.Minute)},
		{JobID: parentDelID, Status: "completed", RunName: "del-parent", CreatedAt: now.Add(-5 * time.Minute)},
		{JobID: childDel1ID, ParentJobID: &parentDelID, Status: "completed", RunName: "del-child-1", CreatedAt: now.Add(-5 * time.Minute)},
		{JobID: childDel2ID, ParentJobID: &parentDelID, Status: "completed", RunName: "del-child-2", CreatedAt: now.Add(-5 * time.Minute)},
		{JobID: parentKeptID, ParentJobID: &grandparentKeptID, Status: "completed", RunName: "kept-parent", CreatedAt: now.Add(-10 * time.Minute)},
		{JobID: grandparentKeptID, Status: "completed", RunName: "kept-grandparent", CreatedAt: now.Add(-20 * time.Minute)},
	}

	plan := partitionCandidates(cands, 0)

	keptReasons := map[string]string{}
	for _, k := range plan.Keep {
		keptReasons[k.RunName] = k.SkipReason
	}
	if keptReasons["kept-parent"] != "has unpruned child" {
		t.Errorf("kept-parent SkipReason = %q, want 'has unpruned child'", keptReasons["kept-parent"])
	}
	if keptReasons["kept-grandparent"] != "has unpruned child" {
		t.Errorf("kept-grandparent SkipReason = %q, want 'has unpruned child'", keptReasons["kept-grandparent"])
	}

	if len(plan.Delete) != 3 {
		t.Fatalf("expected 3 deleted candidates, got %d: %+v", len(plan.Delete), plan.Delete)
	}
	gotOrder := []string{plan.Delete[0].RunName, plan.Delete[1].RunName, plan.Delete[2].RunName}
	wantOrder := []string{"del-child-1", "del-child-2", "del-parent"}
	if !reflect.DeepEqual(gotOrder, wantOrder) {
		t.Fatalf("Delete order = %v, want children before parent %v", gotOrder, wantOrder)
	}
}

func TestDeleteCandidate_PGFirstOrderAndAbortsOnFKError(t *testing.T) {
	ctx := context.Background()
	runID := uuid.New()
	cand := RunCandidate{
		JobID:  uuid.New(),
		RunID:  &runID,
		Status: "completed",
	}

	// 1. Happy path: PG deletion executes strictly before ClickHouse and manifest deletion.
	var order []string
	err := deleteCandidate(ctx, cand,
		func(_ context.Context, _ uuid.UUID) error {
			order = append(order, "pg")
			return nil
		},
		func(_ context.Context, _ uuid.UUID) {
			order = append(order, "ch")
		},
		func(_ uuid.UUID) {
			order = append(order, "manifest")
		},
	)
	if err != nil {
		t.Fatalf("unexpected error on happy path: %v", err)
	}
	wantOrder := []string{"pg", "ch", "manifest"}
	if !reflect.DeepEqual(order, wantOrder) {
		t.Fatalf("deletion order = %v, want %v", order, wantOrder)
	}

	// 2. PG FK failure: neither ClickHouse nor on-disk manifest/trace files are touched.
	tmpOut := t.TempDir()
	runsDir := filepath.Join(tmpOut, "runs")
	traceDir := filepath.Join(runsDir, runID.String()+"_trace")
	if err := os.MkdirAll(traceDir, 0755); err != nil {
		t.Fatalf("mkdir traceDir: %v", err)
	}
	manifestPath := filepath.Join(runsDir, runID.String()+".json")
	traceFile := filepath.Join(traceDir, "policy_POL-1.jsonl")
	_ = os.WriteFile(manifestPath, []byte(`{}`), 0644)
	_ = os.WriteFile(traceFile, []byte(`{"month":1}`), 0644)

	pruner := &Pruner{OutputDir: tmpOut}
	chCalled := false
	fkErr := deleteCandidate(ctx, cand,
		func(_ context.Context, _ uuid.UUID) error {
			return errors.New("ERROR: update or delete on table \"jobs\" violates foreign key constraint \"jobs_parent_job_id_fkey\"")
		},
		func(_ context.Context, _ uuid.UUID) {
			chCalled = true
		},
		pruner.deleteManifest,
	)
	if fkErr == nil {
		t.Fatal("expected PG FK error to propagate")
	}
	if chCalled {
		t.Error("dropCHRun must not run when PG delete fails")
	}
	if _, err := os.Stat(manifestPath); err != nil {
		t.Errorf("manifest file should remain intact after PG delete failure: %v", err)
	}
	if _, err := os.Stat(traceFile); err != nil {
		t.Errorf("trace directory should remain intact after PG delete failure: %v", err)
	}
}

func TestDeleteManifest_RemovesJsonPanicAndTraceDir(t *testing.T) {
	tmpOut := t.TempDir()
	runsDir := filepath.Join(tmpOut, "runs")
	runID := uuid.New()
	traceDir := filepath.Join(runsDir, runID.String()+"_trace")
	if err := os.MkdirAll(traceDir, 0755); err != nil {
		t.Fatalf("mkdir traceDir: %v", err)
	}

	manifestPath := filepath.Join(runsDir, runID.String()+".json")
	panicPath := filepath.Join(runsDir, runID.String()+"_panic.json")
	blockMapPath := filepath.Join(traceDir, "block_map.json")
	policyTracePath := filepath.Join(traceDir, "policy_P001.jsonl")

	for _, p := range []string{manifestPath, panicPath, blockMapPath, policyTracePath} {
		if err := os.WriteFile(p, []byte("test"), 0644); err != nil {
			t.Fatalf("write %s: %v", p, err)
		}
	}

	pruner := &Pruner{OutputDir: tmpOut}
	pruner.deleteManifest(runID)

	for _, p := range []string{manifestPath, panicPath, traceDir} {
		if _, err := os.Stat(p); !os.IsNotExist(err) {
			t.Errorf("expected %s to be removed, stat err = %v", p, err)
		}
	}
}

func TestClickHouseStatementsUseCurrentDatabaseWithoutHardcodedQualifier(t *testing.T) {
	runID := "11111111-2222-3333-4444-555555555555"
	stmts := []string{
		chListTablesSQL,
		chListEngineRunsSQL,
		chSizesSQL,
		chDropPartitionStmt("policy_monthly_period", runID),
		chDeleteByRunStmt("projection_transactions", "projection_run_id", runID),
	}
	for _, s := range stmts {
		if strings.Contains(s, "projections.") || strings.Contains(s, "'projections'") {
			t.Errorf("ClickHouse SQL still hardcodes 'projections':\n%s", s)
		}
	}
	if !strings.Contains(chListTablesSQL, "currentDatabase()") || !strings.Contains(chSizesSQL, "currentDatabase()") {
		t.Errorf("system.tables queries must filter by currentDatabase()")
	}
}

type fakePruneRows struct {
	rows [][]any
	idx  int
	err  error
}

func (f *fakePruneRows) Next() bool {
	if f.idx >= len(f.rows) {
		return false
	}
	f.idx++
	return true
}

func (f *fakePruneRows) Scan(dest ...any) error {
	row := f.rows[f.idx-1]
	for i := range dest {
		reflect.ValueOf(dest[i]).Elem().Set(reflect.ValueOf(row[i]))
	}
	return nil
}
func (f *fakePruneRows) ScanStruct(_ any) error            { return nil }
func (f *fakePruneRows) ColumnTypes() []driver.ColumnType  { return nil }
func (f *fakePruneRows) Totals(_ ...any) error             { return nil }
func (f *fakePruneRows) Columns() []string                 { return nil }
func (f *fakePruneRows) Close() error                      { return nil }
func (f *fakePruneRows) Err() error                        { return f.err }
func (f *fakePruneRows) HasData() bool                     { return len(f.rows) > 0 }
func (f *fakePruneRows) ColumnType(_ int) column.Interface { return nil }

type fakePruneCHConn struct {
	queryFn func(query string, args []any) (driver.Rows, error)
	execFn  func(query string, args []any) error
}

func (c *fakePruneCHConn) Query(_ context.Context, query string, args ...any) (driver.Rows, error) {
	return c.queryFn(query, args)
}

func (c *fakePruneCHConn) Exec(_ context.Context, query string, args ...any) error {
	if c.execFn != nil {
		return c.execFn(query, args)
	}
	return nil
}

func TestExecuteEngineRuns_HoistsTableDiscoveryAndDistinguishesCHErrors(t *testing.T) {
	tableQueries := 0
	execCalls := 0
	conn := &fakePruneCHConn{
		queryFn: func(q string, _ []any) (driver.Rows, error) {
			if strings.Contains(q, "FROM system.tables") {
				tableQueries++
				return &fakePruneRows{rows: [][]any{
					{"policy_monthly_period", "run_id"},
				}}, nil
			}
			return &fakePruneRows{}, nil
		},
		execFn: func(q string, _ []any) error {
			execCalls++
			if strings.Contains(q, "DROP PARTITION") {
				// Simulate a real operational failure (not a benign missing partition).
				return errors.New("ACCESS_DENIED: cannot alter table")
			}
			// Simulate benign missing table on DELETE WHERE.
			return errors.New("Code: 60 (UNKNOWN_TABLE)")
		},
	}

	var logBuf bytes.Buffer
	prevLogger := slog.Default()
	slog.SetDefault(slog.New(slog.NewTextHandler(&logBuf, &slog.HandlerOptions{Level: slog.LevelWarn})))
	defer slog.SetDefault(prevLogger)

	plan := &EngineRunPlan{
		Delete: []EngineRun{
			{RunID: uuid.New()},
			{RunID: uuid.New()},
			{RunID: uuid.New()},
		},
	}
	n := executeEngineRunsWithConn(context.Background(), conn, plan, nil)
	if n != 3 {
		t.Fatalf("deleted = %d, want 3", n)
	}
	if tableQueries != 1 {
		t.Fatalf("system.tables queried %d times for 3 runs, want hoisted single query (1)", tableQueries)
	}
	if execCalls == 0 {
		t.Fatalf("expected ClickHouse exec calls")
	}
	logs := logBuf.String()
	if !strings.Contains(logs, "ACCESS_DENIED") {
		t.Errorf("expected real CH error ACCESS_DENIED logged at Warn, got logs: %q", logs)
	}
	if strings.Contains(logs, "UNKNOWN_TABLE") {
		t.Errorf("expected benign UNKNOWN_TABLE to stay at Debug (not Warn), got logs: %q", logs)
	}
}

func TestQueryCHSizes_PropagatesRowsErr(t *testing.T) {
	conn := &fakePruneCHConn{
		queryFn: func(_ string, _ []any) (driver.Rows, error) {
			return &fakePruneRows{
				rows: [][]any{{"policy_monthly_period", uint64(10), "1.0 KiB"}},
				err:  errors.New("stream truncated"),
			}, nil
		},
	}
	if _, err := queryCHSizes(context.Background(), conn); err == nil || !strings.Contains(err.Error(), "stream truncated") {
		t.Fatalf("queryCHSizes expected rows.Err() propagation, got %v", err)
	}
}
