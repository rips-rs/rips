package catalog

import (
	"context"
	"fmt"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
)

// ScenarioReserveRow is one row of the block_scenario_reserve table (migration
// 16) — a computed CALM / Bermuda SBA scenario-based reserve at one valuation
// month for one block. A CANDIDATE value (PV of the block's net liability
// cash-flow tail at the binding prescribed scenario's net earned rate); whether
// it is the binding reserve is decided downstream. See spec/scenario-based-reserve/.
type ScenarioReserveRow struct {
	BlockID         string
	ValuationMonth  uint32
	Name            string
	ReserveValue    float64
	ConsumptionMode string
	BindingScenario string
	RBase           float64
	Truncated       bool
}

// FetchScenarioReserves returns all block_scenario_reserve rows for a run,
// ordered by (block_id, name, valuation_month) so the per-series "unfolding"
// reads left-to-right by valuation month. Returns an empty slice (not an error)
// when the run configured none.
func FetchScenarioReserves(ctx context.Context, conn clickhouse.Conn, runID uuid.UUID) ([]ScenarioReserveRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT block_id, valuation_month, name, reserve_value,
		       consumption_mode, binding_scenario, r_base, truncated
		FROM block_scenario_reserve
		WHERE run_id = $1
		ORDER BY block_id, name, valuation_month
	`, runID)
	if err != nil {
		return nil, fmt.Errorf("query block_scenario_reserve: %w", err)
	}
	defer rows.Close()

	var out []ScenarioReserveRow
	for rows.Next() {
		var r ScenarioReserveRow
		var truncated uint8
		if err := rows.Scan(
			&r.BlockID, &r.ValuationMonth, &r.Name, &r.ReserveValue,
			&r.ConsumptionMode, &r.BindingScenario, &r.RBase, &truncated,
		); err != nil {
			return nil, fmt.Errorf("scan block_scenario_reserve row: %w", err)
		}
		r.Truncated = truncated == 1
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate block_scenario_reserve rows: %w", err)
	}
	return out, nil
}
