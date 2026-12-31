// Package prune deletes old projection-run output from ClickHouse,
// PostgreSQL, and the local output directory.
//
// Pruning is a development convenience: each fully-traced run can occupy
// 10–14 MiB on ClickHouse (mostly the policy_calculation_trace table),
// plus ~5 MiB of projection_transactions. At a moderate iteration rate
// the working set grows into gigabytes within weeks.
//
// The package exposes a small surface:
//
//   - Sizes:   read-only summary of per-table row counts and disk usage,
//     plus a per-run breakdown for the largest table.
//   - Plan:    identify the runs that would be deleted to leave at most
//     `keep` most-recent runs, honoring the `preserve_results`
//     flag on the jobs table.
//   - Execute: drop CH partitions / DELETE rows, delete PG rows, remove
//     the manifest file. Best-effort: a failure deleting one
//     table doesn't block others.
//
// Default is dry-run safety. The CLI binary at cmd/rips-prune/ requires
// an explicit --execute flag to actually delete.
//
// Independently of this package, every run-scoped ClickHouse table expires
// its parts three months after insert by TTL (migration 26). That is the
// floor, and it does not honour preserve_results. See
// docs/migrations/run-tables-ttl.md.
//
// Runs made by `rips-engine run` directly (the ledger gate, the audit
// workbook, verification runs) have no jobs row. PlanEngineRuns finds them
// in ClickHouse and prunes those older than a cutoff, so scratch runs do
// not wait three months for the TTL.
package prune

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgxpool"
)

type chPruneConn interface {
	Query(ctx context.Context, query string, args ...any) (driver.Rows, error)
	Exec(ctx context.Context, query string, args ...any) error
}

// Pruner holds the connections needed to delete projection-run output.
type Pruner struct {
	PG        *pgxpool.Pool
	CH        clickhouse.Conn
	OutputDir string
}

// RunCandidate is one job (and its associated run, if any) under
// consideration for deletion.
type RunCandidate struct {
	JobID       uuid.UUID
	RunID       *uuid.UUID // nil when the job never produced a run (early failure)
	ParentJobID *uuid.UUID // non-nil for sensitivity child jobs referencing a baseline parent
	Status      string
	RunName     string
	Owner       string
	CreatedAt   time.Time
	Preserve    bool
	// SkipReason is set when this candidate is excluded from deletion.
	// Empty means the candidate is eligible.
	SkipReason string
}

// PlanResult is the outcome of Plan: the candidates that will be
// deleted and the ones that are excluded (preserved or in the keep
// window). Both lists are returned so a dry-run can render a useful
// summary.
type PlanResult struct {
	Delete []RunCandidate
	Keep   []RunCandidate
}

// Plan returns the candidates that would be deleted to reduce the jobs
// table to `keep` most-recent rows. Rows with `preserve_results = true`
// are always kept regardless of count. Failed jobs that never produced
// a run_id are still pruned from the jobs table — there's nothing in
// CH to drop, but the row itself is still removable.
func (p *Pruner) Plan(ctx context.Context, keep int) (*PlanResult, error) {
	if keep < 0 {
		return nil, fmt.Errorf("keep must be >= 0, got %d", keep)
	}
	rows, err := p.PG.Query(ctx, `
		SELECT id, run_id, status,
		       COALESCE(run_name, ''), COALESCE(owner, ''),
		       created_at, preserve_results, parent_job_id
		FROM jobs
		ORDER BY created_at DESC
	`)
	if err != nil {
		return nil, fmt.Errorf("list jobs: %w", err)
	}
	defer rows.Close()

	all := make([]RunCandidate, 0)
	for rows.Next() {
		var c RunCandidate
		var runID *uuid.UUID
		var parentJobID *uuid.UUID
		if err := rows.Scan(&c.JobID, &runID, &c.Status, &c.RunName, &c.Owner, &c.CreatedAt, &c.Preserve, &parentJobID); err != nil {
			return nil, fmt.Errorf("scan job: %w", err)
		}
		c.RunID = runID
		c.ParentJobID = parentJobID
		all = append(all, c)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("rows: %w", err)
	}

	return partitionCandidates(all, keep), nil
}

func isActiveJobStatus(status string) bool {
	switch status {
	case "pending", "queued", "running":
		return true
	default:
		return false
	}
}

// partitionCandidates splits a newest-first list of jobs into "keep"
// and "delete". Active jobs (pending/queued/running) and preserved rows
// always go to keep and don't consume a keep slot. Parent jobs referenced
// by any kept child's parent_job_id are also kept to respect the PG foreign
// key, and deleted children are ordered before their deleted parents.
// Pure function — testable without a database.
func partitionCandidates(all []RunCandidate, keep int) *PlanResult {
	result := &PlanResult{}
	if len(all) == 0 {
		return result
	}

	skipReasons := make([]string, len(all))
	kept := 0
	for i, c := range all {
		if isActiveJobStatus(c.Status) {
			skipReasons[i] = "active (" + c.Status + ")"
			continue
		}
		if c.Preserve {
			skipReasons[i] = "preserved"
			continue
		}
		if kept < keep {
			skipReasons[i] = "within keep window"
			kept++
			continue
		}
	}

	// Transitively protect any parent job referenced by an unpruned child's
	// parent_job_id so PG foreign-key constraints are never violated.
	for {
		referencedParents := make(map[uuid.UUID]bool)
		for i, c := range all {
			if skipReasons[i] != "" && c.ParentJobID != nil {
				referencedParents[*c.ParentJobID] = true
			}
		}
		changed := false
		for i, c := range all {
			if skipReasons[i] == "" && referencedParents[c.JobID] {
				skipReasons[i] = "has unpruned child"
				changed = true
			}
		}
		if !changed {
			break
		}
	}

	var rawDelete []RunCandidate
	for i, c := range all {
		if skipReasons[i] != "" {
			c.SkipReason = skipReasons[i]
			result.Keep = append(result.Keep, c)
		} else {
			rawDelete = append(rawDelete, c)
		}
	}

	result.Delete = orderChildrenBeforeParents(rawDelete)
	return result
}

// orderChildrenBeforeParents orders deletion candidates so any child whose
// parent_job_id is also being deleted comes strictly before its parent,
// preserving relative order otherwise.
func orderChildrenBeforeParents(cands []RunCandidate) []RunCandidate {
	n := len(cands)
	if n <= 1 {
		return cands
	}
	idxByID := make(map[uuid.UUID]int, n)
	for i, c := range cands {
		idxByID[c.JobID] = i
	}

	// If child i references parent p, child i must execute before parent p.
	inDegree := make([]int, n)
	parentsOf := make([][]int, n)
	for i, c := range cands {
		if c.ParentJobID == nil {
			continue
		}
		if pIdx, ok := idxByID[*c.ParentJobID]; ok && pIdx != i {
			inDegree[pIdx]++
			parentsOf[i] = append(parentsOf[i], pIdx)
		}
	}

	emitted := make([]bool, n)
	out := make([]RunCandidate, 0, n)
	for len(out) < n {
		progressed := false
		for i := 0; i < n; i++ {
			if !emitted[i] && inDegree[i] == 0 {
				emitted[i] = true
				out = append(out, cands[i])
				for _, pIdx := range parentsOf[i] {
					inDegree[pIdx]--
				}
				progressed = true
				break
			}
		}
		if !progressed {
			// Defensive fallback in case of synthetic cyclic test data.
			for i := 0; i < n; i++ {
				if !emitted[i] {
					out = append(out, cands[i])
				}
			}
			break
		}
	}
	return out
}

// DeleteJob removes all artifacts for a single job by ID. Used by the
// per-run UI delete button. Refuses to delete jobs that are still
// running or queued — cancel them first. Returns the run_id (if any)
// that was scrubbed so the caller can render a confirmation.
func (p *Pruner) DeleteJob(ctx context.Context, jobID uuid.UUID) (*uuid.UUID, error) {
	var runID *uuid.UUID
	var status string
	err := p.PG.QueryRow(ctx,
		`SELECT run_id, status FROM jobs WHERE id = $1`, jobID,
	).Scan(&runID, &status)
	if err != nil {
		return nil, fmt.Errorf("look up job: %w", err)
	}
	switch status {
	case "running", "queued", "pending":
		return nil, fmt.Errorf("cannot delete a %s job — cancel it first", status)
	}
	c := RunCandidate{JobID: jobID, RunID: runID, Status: status}
	if err := p.deleteOne(ctx, c); err != nil {
		return nil, err
	}
	// Tidy up any run_set the job belonged to, if it's now empty.
	if _, err := p.PG.Exec(ctx, `
		DELETE FROM run_sets
		WHERE id NOT IN (SELECT DISTINCT run_set_id FROM jobs WHERE run_set_id IS NOT NULL)
	`); err != nil {
		slog.Warn("prune: clean empty run_sets failed", "error", err)
	}
	return runID, nil
}

// Execute deletes the candidates in `plan.Delete`. It does NOT re-check
// the plan against current state — call Plan immediately before, to
// minimize the window where a freshly-submitted job could fall into
// scope.
//
// Errors deleting one candidate are logged and execution continues with
// the next; the returned error is non-nil only when the loop itself
// fails. The caller decides how to surface partial-success.
func (p *Pruner) Execute(ctx context.Context, plan *PlanResult) (deleted int, err error) {
	if plan == nil {
		return 0, errors.New("nil plan")
	}
	// Hoist the ClickHouse system.tables discovery ONCE per sweep instead of
	// running N+1 system.tables queries across every candidate.
	var partitioned []string
	if p.CH != nil && len(plan.Delete) > 0 {
		var listErr error
		partitioned, listErr = runPartitionedTablesConn(ctx, p.CH)
		if listErr != nil {
			slog.Error("prune: cannot list run-partitioned tables; dropping nothing by partition", "error", listErr)
		}
	}
	for _, c := range plan.Delete {
		if execErr := p.deleteOneWithTables(ctx, c, partitioned); execErr != nil {
			slog.Error("prune: delete failed", "job_id", c.JobID, "run_id", c.RunID, "error", execErr)
			continue
		}
		deleted++
	}
	// Final tidy: empty run_sets after children deleted.
	if _, dbErr := p.PG.Exec(ctx, `
		DELETE FROM run_sets
		WHERE id NOT IN (SELECT DISTINCT run_set_id FROM jobs WHERE run_set_id IS NOT NULL)
	`); dbErr != nil {
		slog.Warn("prune: clean empty run_sets failed", "error", dbErr)
	}
	return deleted, nil
}

// deleteOne removes all artifacts for a single candidate (looking up the
// ClickHouse run-partitioned tables once). Order: Postgres FIRST (where
// foreign keys live, so an FK failure aborts before wiping ClickHouse or
// manifest data), then ClickHouse, then manifest/trace files.
func (p *Pruner) deleteOne(ctx context.Context, c RunCandidate) error {
	var partitioned []string
	if p.CH != nil && c.RunID != nil {
		var err error
		partitioned, err = runPartitionedTablesConn(ctx, p.CH)
		if err != nil {
			slog.Error("prune: cannot list run-partitioned tables; dropping nothing by partition",
				"run_id", c.RunID.String(), "error", err)
		}
	}
	return p.deleteOneWithTables(ctx, c, partitioned)
}

func (p *Pruner) deleteOneWithTables(ctx context.Context, c RunCandidate, partitioned []string) error {
	return deleteCandidate(ctx, c,
		func(ctx context.Context, jobID uuid.UUID) error {
			_, err := p.PG.Exec(ctx, `DELETE FROM jobs WHERE id = $1`, jobID)
			return err
		},
		func(ctx context.Context, runID uuid.UUID) {
			if p.CH != nil {
				dropClickhouseRunWithTables(ctx, p.CH, runID, partitioned)
			}
		},
		p.deleteManifest,
	)
}

func deleteCandidate(
	ctx context.Context,
	c RunCandidate,
	deletePGJob func(context.Context, uuid.UUID) error,
	dropCHRun func(context.Context, uuid.UUID),
	deleteManifest func(uuid.UUID),
) error {
	// Delete the PG jobs row before dropping CH partitions or manifest files so
	// an FK failure never leaves a PG job row whose run data was already wiped.
	if err := deletePGJob(ctx, c.JobID); err != nil {
		return fmt.Errorf("delete job %s: %w", c.JobID, err)
	}
	if c.RunID != nil {
		dropCHRun(ctx, *c.RunID)
		deleteManifest(*c.RunID)
	}
	return nil
}

const (
	chListTablesSQL = `
		SELECT name, partition_key FROM system.tables
		WHERE database = currentDatabase()
	`
	chListEngineRunsSQL = `
		SELECT id, min(first_seen) FROM (
			SELECT run_id AS id, min(insert_time) AS first_seen
			FROM block_asset_monthly GROUP BY run_id
			UNION ALL
			SELECT projection_run_id AS id, min(insert_time) AS first_seen
			FROM projection_transactions GROUP BY projection_run_id
		) GROUP BY id
	`
	chSizesSQL = `
		SELECT name, total_rows, formatReadableSize(total_bytes)
		FROM system.tables
		WHERE database = currentDatabase()
		  AND engine NOT IN ('View', 'MaterializedView')
		ORDER BY total_bytes DESC
	`
)

func chDropPartitionStmt(table, runID string) string {
	return fmt.Sprintf("ALTER TABLE `%s` DROP PARTITION '%s'", table, runID)
}

func chDeleteByRunStmt(table, col, runID string) string {
	return fmt.Sprintf("ALTER TABLE %s DELETE WHERE %s = '%s'", table, col, runID)
}

// runPartitionKeys are the partition keys that make a table droppable one
// run at a time: DROP PARTITION '<run id>' is O(1) regardless of rows.
var runPartitionKeys = map[string]bool{"run_id": true, "projection_run_id": true}

// runPartitionedTables asks ClickHouse which tables are partitioned by run
// rather than keeping a list: a list drifted (it missed four tables, so a
// prune left their rows behind), and projection_transactions joins the set
// once 30_projection_transactions_by_run.sh has re-partitioned it. The
// materialized views are covered through their `.inner_id.<uuid>` storage
// tables, which carry the partition key; the view names themselves do not.
func (p *Pruner) runPartitionedTables(ctx context.Context) ([]string, error) {
	return runPartitionedTablesConn(ctx, p.CH)
}

func runPartitionedTablesConn(ctx context.Context, ch chPruneConn) ([]string, error) {
	rows, err := ch.Query(ctx, chListTablesSQL)
	if err != nil {
		return nil, fmt.Errorf("list CH tables: %w", err)
	}
	defer rows.Close()
	var tables []tableKey
	for rows.Next() {
		var t tableKey
		if err := rows.Scan(&t.Name, &t.PartitionKey); err != nil {
			return nil, fmt.Errorf("scan CH table: %w", err)
		}
		tables = append(tables, t)
	}
	return selectRunPartitioned(tables), rows.Err()
}

type tableKey struct{ Name, PartitionKey string }

// selectRunPartitioned keeps the tables partitioned by exactly the run id.
// Pure function — testable without a database.
func selectRunPartitioned(tables []tableKey) []string {
	var out []string
	for _, t := range tables {
		if runPartitionKeys[t.PartitionKey] {
			out = append(out, t.Name)
		}
	}
	return out
}

// chRunDeleteTables: tables that store run_id but aren't partitioned by
// it (or use a composite partition). DELETE WHERE is correct but slower;
// it's an async ClickHouse mutation. A table found partitioned by run is
// dropped by partition instead and skipped here.
//
// Each entry maps the table name to the run-id column name.
var chRunDeleteTables = map[string]string{
	"projection_transactions":    "projection_run_id",
	"policy_snapshots":           "projection_run_id",
	"projection_results_summary": "projection_run_id",
	"projection_runs_metadata":   "id",
	"block_diagnostic_counts":    "run_id",
	"direction_changes":          "run_id",
}

// isBenignClickHouseDropErr returns true only when ClickHouse reports that the
// target partition or table does not exist (expected when a run never wrote to
// an optional table). Real operational errors (connectivity, permissions,
// timeouts, readonly replicas) return false so callers log at Warn instead of
// hiding them at Debug.
func isBenignClickHouseDropErr(err error) bool {
	if err == nil {
		return false
	}
	msg := err.Error()
	return strings.Contains(msg, "NO_SUCH_DATA_PART") ||
		strings.Contains(msg, "Code: 232") ||
		strings.Contains(msg, "UNKNOWN_TABLE") ||
		strings.Contains(msg, "Code: 60") ||
		strings.Contains(msg, "Cannot find partition") ||
		strings.Contains(msg, "does not exist") ||
		strings.Contains(msg, "doesn't exist")
}

func dropClickhouseRunWithTables(ctx context.Context, ch chPruneConn, runID uuid.UUID, partitioned []string) {
	if ch == nil {
		return
	}
	id := runID.String()
	dropped := map[string]bool{}
	for _, table := range partitioned {
		dropped[table] = true
		stmt := chDropPartitionStmt(table, id)
		if err := ch.Exec(ctx, stmt); err != nil {
			if isBenignClickHouseDropErr(err) {
				slog.Debug("prune: drop partition skipped (partition absent)",
					"table", table, "run_id", id, "error", err)
			} else {
				slog.Warn("prune: drop partition failed",
					"table", table, "run_id", id, "error", err)
			}
		}
	}
	for table, col := range chRunDeleteTables {
		if dropped[table] {
			continue
		}
		stmt := chDeleteByRunStmt(table, col, id)
		if err := ch.Exec(ctx, stmt); err != nil {
			if isBenignClickHouseDropErr(err) {
				slog.Debug("prune: delete skipped (table absent)",
					"table", table, "run_id", id, "error", err)
			} else {
				slog.Warn("prune: delete failed",
					"table", table, "run_id", id, "error", err)
			}
		}
	}
}

// EngineRun is a run found in ClickHouse, with when it was first written.
type EngineRun struct {
	RunID     uuid.UUID
	FirstSeen time.Time
	// SkipReason is set when the run is kept; empty means it is deleted.
	SkipReason string
}

// EngineRunPlan splits the runs that have no jobs row into delete and keep.
type EngineRunPlan struct {
	Delete []EngineRun
	Keep   []EngineRun
}

// PlanEngineRuns finds runs in ClickHouse with no jobs row (made by
// `rips-engine run` directly) and plans deleting those first written before
// now − olderThan. Runs with a jobs row are left to Plan / --keep, which
// honours preserve_results. protect lists run ids, or id prefixes of at
// least 8 characters, that are never deleted (golden and seed runs).
func (p *Pruner) PlanEngineRuns(ctx context.Context, olderThan time.Duration, protect []string, now time.Time) (*EngineRunPlan, error) {
	if p.CH == nil {
		return nil, errors.New("ClickHouse is unreachable")
	}
	// block_asset_monthly is written for every live run regardless of audit
	// settings; projection_transactions catches runs that only wrote the
	// ledger.
	rows, err := p.CH.Query(ctx, chListEngineRunsSQL)
	if err != nil {
		return nil, fmt.Errorf("list CH runs: %w", err)
	}
	defer rows.Close()
	var runs []EngineRun
	for rows.Next() {
		var r EngineRun
		if err := rows.Scan(&r.RunID, &r.FirstSeen); err != nil {
			return nil, fmt.Errorf("scan CH run: %w", err)
		}
		runs = append(runs, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("rows: %w", err)
	}

	jobRuns := map[uuid.UUID]bool{}
	jr, err := p.PG.Query(ctx, `SELECT run_id FROM jobs WHERE run_id IS NOT NULL`)
	if err != nil {
		return nil, fmt.Errorf("list job runs: %w", err)
	}
	defer jr.Close()
	for jr.Next() {
		var id uuid.UUID
		if err := jr.Scan(&id); err != nil {
			return nil, fmt.Errorf("scan job run: %w", err)
		}
		jobRuns[id] = true
	}
	if err := jr.Err(); err != nil {
		return nil, fmt.Errorf("rows: %w", err)
	}
	return planEngineRuns(runs, jobRuns, protect, now.Add(-olderThan)), nil
}

// planEngineRuns keeps runs that have a jobs row, are protected, or were
// first written at or after cutoff; everything else is deleted. Pure
// function — testable without a database.
func planEngineRuns(runs []EngineRun, jobRuns map[uuid.UUID]bool, protect []string, cutoff time.Time) *EngineRunPlan {
	plan := &EngineRunPlan{}
	for _, r := range runs {
		switch {
		case jobRuns[r.RunID]:
			r.SkipReason = "has a jobs row"
		case isProtected(r.RunID, protect):
			r.SkipReason = "protected"
		case !r.FirstSeen.Before(cutoff):
			r.SkipReason = "newer than cutoff"
		}
		if r.SkipReason == "" {
			plan.Delete = append(plan.Delete, r)
		} else {
			plan.Keep = append(plan.Keep, r)
		}
	}
	return plan
}

// isProtected matches full ids and prefixes of at least 8 characters, the
// shape run ids take when docs cite them (`305d753e`).
func isProtected(id uuid.UUID, protect []string) bool {
	s := id.String()
	for _, p := range protect {
		if len(p) >= 8 && strings.HasPrefix(s, strings.ToLower(p)) {
			return true
		}
	}
	return false
}

// ExecuteEngineRuns deletes the planned runs' ClickHouse rows and
// manifests. Best-effort per run, like Execute. Hoists the ClickHouse
// system.tables discovery once per sweep instead of per run.
func (p *Pruner) ExecuteEngineRuns(ctx context.Context, plan *EngineRunPlan) int {
	return executeEngineRunsWithConn(ctx, p.CH, plan, p.deleteManifest)
}

func executeEngineRunsWithConn(ctx context.Context, ch chPruneConn, plan *EngineRunPlan, deleteManifest func(uuid.UUID)) int {
	if plan == nil || len(plan.Delete) == 0 {
		return 0
	}
	var partitioned []string
	if ch != nil {
		var err error
		partitioned, err = runPartitionedTablesConn(ctx, ch)
		if err != nil {
			slog.Error("prune: cannot list run-partitioned tables; dropping nothing by partition", "error", err)
		}
	}
	for _, r := range plan.Delete {
		dropClickhouseRunWithTables(ctx, ch, r.RunID, partitioned)
		if deleteManifest != nil {
			deleteManifest(r.RunID)
		}
	}
	return len(plan.Delete)
}

func (p *Pruner) deleteManifest(runID uuid.UUID) {
	if p.OutputDir == "" {
		return
	}
	runsDir := filepath.Join(p.OutputDir, "runs")

	// Remove the run manifest JSON (primary output artifact).
	path := filepath.Join(runsDir, runID.String()+".json")
	if err := os.Remove(path); err != nil && !os.IsNotExist(err) {
		slog.Warn("prune: remove manifest failed", "path", path, "error", err)
	}

	// Remove the Rust panic file if one was left behind (REQ-030).
	// Normally readPanicFile in the engine package deletes this immediately
	// after a failed run, but a mid-flight crash or a prune of a run that
	// was never started may leave an orphan.
	panicPath := filepath.Join(runsDir, runID.String()+"_panic.json")
	if err := os.Remove(panicPath); err != nil && !os.IsNotExist(err) {
		slog.Warn("prune: remove panic file failed", "path", panicPath, "error", err)
	}

	// Remove the per-run JSONL calculation trace directory if present.
	traceDir := filepath.Join(runsDir, runID.String()+"_trace")
	if err := os.RemoveAll(traceDir); err != nil {
		slog.Warn("prune: remove trace dir failed", "path", traceDir, "error", err)
	}
}

// SizeRow describes one table's footprint. CH rows carry both compressed
// and uncompressed estimates; PG rows fill only `Rows` and `Size`.
type SizeRow struct {
	Source string // "clickhouse" or "postgres"
	Table  string
	Rows   int64
	Size   string // human-readable (e.g. "13.6 MiB")
}

// Sizes returns a snapshot of per-table footprint across both stores.
// Read-only; safe to run any time.
func (p *Pruner) Sizes(ctx context.Context) ([]SizeRow, error) {
	out := []SizeRow{}

	// ClickHouse: every table in the active database.
	if p.CH != nil {
		chRows, err := queryCHSizes(ctx, p.CH)
		if err != nil {
			return nil, err
		}
		out = append(out, chRows...)
	}

	// Postgres: just the rowcounts on jobs / transactions / journal_entries.
	// Sizes are negligible compared to CH; rows are the useful signal.
	pgTables := []string{"jobs", "run_sets", "transactions", "journal_entries"}
	for _, t := range pgTables {
		var rowCount int64
		if err := p.PG.QueryRow(ctx,
			fmt.Sprintf(`SELECT COUNT(*) FROM %s`, t),
		).Scan(&rowCount); err != nil {
			// Some tables might not exist depending on migration state.
			slog.Debug("prune: PG count failed", "table", t, "error", err)
			continue
		}
		out = append(out, SizeRow{Source: "postgres", Table: t, Rows: rowCount, Size: "—"})
	}
	return out, nil
}

func queryCHSizes(ctx context.Context, ch chPruneConn) ([]SizeRow, error) {
	rows, err := ch.Query(ctx, chSizesSQL)
	if err != nil {
		return nil, fmt.Errorf("query CH sizes: %w", err)
	}
	defer rows.Close()
	var out []SizeRow
	for rows.Next() {
		var s SizeRow
		s.Source = "clickhouse"
		var totalRows uint64
		if err := rows.Scan(&s.Table, &totalRows, &s.Size); err != nil {
			return nil, fmt.Errorf("scan CH size: %w", err)
		}
		s.Rows = int64(totalRows)
		out = append(out, s)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate CH sizes: %w", err)
	}
	return out, nil
}
