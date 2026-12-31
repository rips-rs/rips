package catalog

import (
	"context"
	"fmt"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
)

// BlockReserveMonthRow is one (basis, month) of the block_reserve_monthly
// table (migration 14, provenance and the movement split since migration 27),
// summed across the run's blocks. `Fired` / `Carried` / `Held` say whether any
// block's reserve for the basis was struck by an inner-loop firing that month,
// carried from the last firing's path × actual in force, or held flat
// (spec/reserve-carry-path FR-4). `Release + Accrual + TrueUp` is the change
// in `Reserve` from the previous month (FR-5); the true-up is non-zero only on
// a firing month and is the fired value less what the path expected.
type BlockReserveMonthRow struct {
	BasisName string
	Month     uint32
	Reserve   float64
	Release   float64
	Accrual   float64
	TrueUp    float64
	Fired     bool
	Carried   bool
	Held      bool
	// Struck: the basis's value was computed this month outside the carry
	// (a MaxOf child, a block stochastic reserve, a fixed schedule, a block
	// adjustment, a dispatch); the movement columns are 0, not a split.
	Struck bool
	// ModelTier (migration 39, A5): "full_engine", "simplified_kernel", or
	// "mixed" when blocks in the same (basis, month) used different tiers.
	ModelTier string
}

// FetchBlockReserveMonthly reads the per-basis block reserve series for a run,
// summed across blocks, in (basis, month) order. Rows written before
// migration 27 read as neither fired, carried, held nor struck, with zero
// movement; `Struck` (migration 28) marks a basis the carry does not cover.
func FetchBlockReserveMonthly(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID) ([]BlockReserveMonthRow, error) {
	return fetchBlockReserveMonthlyConn(ctx, conn, runID)
}

func fetchBlockReserveMonthlyConn(ctx context.Context, conn chQueryConn, runID uuid.UUID) ([]BlockReserveMonthRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT basis_name, month,
		       sum(reserve), sum(release), sum(accrual), sum(true_up),
		       max(source = 'fired'), max(source = 'carried'), max(source = 'carried_flat'),
		       max(source = 'struck'),
		       if(uniqExact(model_tier) > 1, 'mixed', any(model_tier))
		FROM block_reserve_monthly
		WHERE run_id = $1
		GROUP BY basis_name, month
		ORDER BY basis_name, month
	`, runID)
	if err != nil {
		return nil, fmt.Errorf("query block_reserve_monthly: %w", err)
	}
	defer rows.Close()

	var out []BlockReserveMonthRow
	for rows.Next() {
		var r BlockReserveMonthRow
		var fired, carried, held, struck uint8
		if err := rows.Scan(
			&r.BasisName, &r.Month,
			&r.Reserve, &r.Release, &r.Accrual, &r.TrueUp,
			&fired, &carried, &held, &struck,
			&r.ModelTier,
		); err != nil {
			return nil, fmt.Errorf("scan block_reserve_monthly row: %w", err)
		}
		r.Fired, r.Carried, r.Held, r.Struck = fired == 1, carried == 1, held == 1, struck == 1
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate block_reserve_monthly rows: %w", err)
	}
	return out, nil
}
