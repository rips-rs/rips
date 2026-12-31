package contractsource

import (
	"context"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"
)

// PostgresSource lists available inforce loads from PostgreSQL.
// The actual data extraction is done by the Rust engine, which reads
// inforce_policies (plus product-specific detail tables) directly —
// the Go server only provides the load metadata for the UI dropdown.
type PostgresSource struct {
	pool *pgxpool.Pool
}

// NewPostgresSource creates a PostgreSQL-based contract source backed
// by the inforce_loads / inforce_policies schema.
func NewPostgresSource(pool *pgxpool.Pool) *PostgresSource {
	return &PostgresSource{pool: pool}
}

func (s *PostgresSource) Name() string { return "PostgreSQL" }

func (s *PostgresSource) Available() bool {
	return s.pool != nil && s.pool.Ping(context.Background()) == nil
}

func (s *PostgresSource) ListSnapshots(ctx context.Context) ([]Snapshot, error) {
	const query = `
		SELECT l.load_id,
		       l.name,
		       l.valuation_date,
		       COALESCE(COUNT(p.policy_id), 0) AS record_count
		FROM inforce_loads l
		LEFT JOIN inforce_policies p USING (load_id)
		GROUP BY l.load_id, l.name, l.valuation_date
		ORDER BY l.valuation_date DESC, l.load_id DESC
	`

	rows, err := s.pool.Query(ctx, query)
	if err != nil {
		return nil, fmt.Errorf("list inforce_loads: %w", err)
	}
	defer rows.Close()

	var snapshots []Snapshot
	for rows.Next() {
		var loadID int64
		var name string
		var valuationDate time.Time
		var count int
		if err := rows.Scan(&loadID, &name, &valuationDate, &count); err != nil {
			return nil, fmt.Errorf("scan inforce_load row: %w", err)
		}
		snapshots = append(snapshots, Snapshot{
			ID:          fmt.Sprintf("%d", loadID),
			Label:       fmt.Sprintf("%s — valuation %s (%d policies)", name, valuationDate.Format("2006-01-02"), count),
			RecordCount: count,
		})
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate inforce_loads: %w", err)
	}
	return snapshots, nil
}
