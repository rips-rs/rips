package ledger

import (
	"context"
	"fmt"
	"log/slog"
	"strings"

	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"
	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgxpool"
	"github.com/shopspring/decimal"
)

type chRowsConn interface {
	Query(ctx context.Context, query string, args ...any) (driver.Rows, error)
}

func isMissingSubAccountViewErr(err error) bool {
	if err == nil {
		return false
	}
	msg := err.Error()
	return strings.Contains(msg, "UNKNOWN_TABLE") ||
		(strings.Contains(msg, "v_run_subaccount_monthly") && strings.Contains(msg, "doesn't exist")) ||
		strings.Contains(msg, "Code: 60")
}

// AccountMeta is what the chart of accounts says about a code.
//
// ClickHouse carries the code and nothing else — the engine writes
// `account_code` on every entry and never the name — so a ledger a person can
// read has to join back to PostgreSQL, which is the book of record for the
// chart. An account absent from the chart still renders: its code is shown with
// an empty name rather than the row being dropped, because a posting to an
// account nobody declared is exactly the thing worth seeing.
type AccountMeta struct {
	Description string
	AccountType string
}

// LoadAccountMeta returns account_code → chart metadata for all accounts in the
// chart (including deactivated accounts, matching writer.go so historical runs
// retain account descriptions and types).
func LoadAccountMeta(ctx context.Context, pool *pgxpool.Pool) (map[string]AccountMeta, error) {
	rows, err := pool.Query(ctx,
		`SELECT account_code, description, account_type
		   FROM chart_of_accounts`)
	if err != nil {
		return nil, fmt.Errorf("query chart_of_accounts: %w", err)
	}
	defer rows.Close()

	m := make(map[string]AccountMeta)
	for rows.Next() {
		var code, desc, typ string
		if err := rows.Scan(&code, &desc, &typ); err != nil {
			return nil, fmt.Errorf("scan account: %w", err)
		}
		m[code] = AccountMeta{Description: desc, AccountType: typ}
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate chart_of_accounts: %w", err)
	}
	return m, nil
}

// TrialBalanceRow is one account's activity across a whole run.
type TrialBalanceRow struct {
	AccountCode string
	AccountType string
	Entries     uint64
	Debit       decimal.Decimal
	Credit      decimal.Decimal

	// Description is filled from the chart of accounts, empty when the code
	// is not in it.
	Description string
}

// Net is debit minus credit. Positive reads as a debit balance.
func (r TrialBalanceRow) Net() decimal.Decimal { return r.Debit.Sub(r.Credit) }

// FetchTrialBalance returns one row per account for a run, ordered by code.
//
// Reads the pre-aggregated `v_run_subaccount_monthly` SummingMergeTree view
// (which preserves `entry_count`, `sub_account`, and `projection_month`),
// falling back to raw `projection_transactions` only if migration 37 has not
// yet been applied in the target ClickHouse database.
func (c *CHClient) FetchTrialBalance(ctx context.Context, runID uuid.UUID) ([]TrialBalanceRow, error) {
	return fetchTrialBalanceConn(ctx, c.conn, runID)
}

func fetchTrialBalanceConn(ctx context.Context, conn chRowsConn, runID uuid.UUID) ([]TrialBalanceRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT
			account_code,
			toString(account_type) AS account_type,
			sum(entry_count)       AS entries,
			sum(total_debit)       AS total_debit,
			sum(total_credit)      AS total_credit
		FROM v_run_subaccount_monthly
		WHERE projection_run_id = $1
		GROUP BY account_code, account_type
		ORDER BY account_code
	`, runID)
	if err != nil {
		if !isMissingSubAccountViewErr(err) {
			return nil, fmt.Errorf("query v_run_subaccount_monthly: %w", err)
		}
		slog.Warn("v_run_subaccount_monthly absent; falling back to projection_transactions",
			"run_id", runID, "error", err)
		rows, err = conn.Query(ctx, `
			SELECT
				account_code,
				toString(account_type) AS account_type,
				count()                AS entries,
				sum(debit)             AS total_debit,
				sum(credit)            AS total_credit
			FROM projection_transactions
			WHERE projection_run_id = $1
			GROUP BY account_code, account_type
			ORDER BY account_code
		`, runID)
		if err != nil {
			return nil, fmt.Errorf("query projection_transactions: %w", err)
		}
	}
	defer rows.Close()

	var out []TrialBalanceRow
	for rows.Next() {
		var r TrialBalanceRow
		if err := rows.Scan(&r.AccountCode, &r.AccountType, &r.Entries, &r.Debit, &r.Credit); err != nil {
			return nil, fmt.Errorf("scan trial balance row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate trial balance: %w", err)
	}
	return out, nil
}

// SubAccountRow is one account's activity under a single sub-account tag.
//
// The untagged share carries an empty `SubAccount`. It is a real row, not a
// gap: an account whose entries are partly tagged and partly not is worth
// seeing as exactly that.
type SubAccountRow struct {
	SubAccount string
	Entries    uint64
	Debit      decimal.Decimal
	Credit     decimal.Decimal
}

// Net is debit minus credit.
func (r SubAccountRow) Net() decimal.Decimal { return r.Debit.Sub(r.Credit) }

// FetchAccountSubAccounts splits one account's run activity by sub-account tag,
// reading the `(projection_run_id, account_code, ...)`-keyed rollup view so
// ClickHouse prunes directly to the target account's granules.
func (c *CHClient) FetchAccountSubAccounts(ctx context.Context, runID uuid.UUID, accountCode string) ([]SubAccountRow, error) {
	return fetchAccountSubAccountsConn(ctx, c.conn, runID, accountCode)
}

func fetchAccountSubAccountsConn(ctx context.Context, conn chRowsConn, runID uuid.UUID, accountCode string) ([]SubAccountRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT
			sub_account,
			sum(entry_count) AS entries,
			sum(total_debit)  AS total_debit,
			sum(total_credit) AS total_credit
		FROM v_run_subaccount_monthly
		WHERE projection_run_id = $1 AND account_code = $2
		GROUP BY sub_account
		ORDER BY sub_account
	`, runID, accountCode)
	if err != nil {
		if !isMissingSubAccountViewErr(err) {
			return nil, fmt.Errorf("query sub_account split: %w", err)
		}
		slog.Warn("v_run_subaccount_monthly absent; falling back to projection_transactions",
			"run_id", runID, "account_code", accountCode, "error", err)
		rows, err = conn.Query(ctx, `
			SELECT
				sub_account,
				count()     AS entries,
				sum(debit)  AS total_debit,
				sum(credit) AS total_credit
			FROM projection_transactions
			WHERE projection_run_id = $1 AND account_code = $2
			GROUP BY sub_account
			ORDER BY sub_account
		`, runID, accountCode)
		if err != nil {
			return nil, fmt.Errorf("query sub_account split: %w", err)
		}
	}
	defer rows.Close()

	var out []SubAccountRow
	for rows.Next() {
		var r SubAccountRow
		if err := rows.Scan(&r.SubAccount, &r.Entries, &r.Debit, &r.Credit); err != nil {
			return nil, fmt.Errorf("scan sub-account row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate sub-account split: %w", err)
	}
	return out, nil
}

// MonthlyMovementRow is one account's movement in one projection month.
type MonthlyMovementRow struct {
	Month  uint32
	Debit  decimal.Decimal
	Credit decimal.Decimal
}

// Net is debit minus credit.
func (r MonthlyMovementRow) Net() decimal.Decimal { return r.Debit.Sub(r.Credit) }

// FetchAccountMonthly returns one account's movement per projection month,
// ordered by `projection_month`, reading `v_run_subaccount_monthly` so single-
// account drill-down matches the primary sorting key prefix.
func (c *CHClient) FetchAccountMonthly(ctx context.Context, runID uuid.UUID, accountCode string) ([]MonthlyMovementRow, error) {
	return fetchAccountMonthlyConn(ctx, c.conn, runID, accountCode)
}

func fetchAccountMonthlyConn(ctx context.Context, conn chRowsConn, runID uuid.UUID, accountCode string) ([]MonthlyMovementRow, error) {
	rows, err := conn.Query(ctx, `
		SELECT
			projection_month,
			sum(total_debit)  AS total_debit,
			sum(total_credit) AS total_credit
		FROM v_run_subaccount_monthly
		WHERE projection_run_id = $1 AND account_code = $2
		GROUP BY projection_month
		ORDER BY projection_month
	`, runID, accountCode)
	if err != nil {
		if !isMissingSubAccountViewErr(err) {
			return nil, fmt.Errorf("query monthly movement: %w", err)
		}
		slog.Warn("v_run_subaccount_monthly absent; falling back to projection_transactions",
			"run_id", runID, "account_code", accountCode, "error", err)
		rows, err = conn.Query(ctx, `
			SELECT
				projection_month,
				sum(debit)  AS total_debit,
				sum(credit) AS total_credit
			FROM projection_transactions
			WHERE projection_run_id = $1 AND account_code = $2
			GROUP BY projection_month
			ORDER BY projection_month
		`, runID, accountCode)
		if err != nil {
			return nil, fmt.Errorf("query monthly movement: %w", err)
		}
	}
	defer rows.Close()

	var out []MonthlyMovementRow
	for rows.Next() {
		var r MonthlyMovementRow
		if err := rows.Scan(&r.Month, &r.Debit, &r.Credit); err != nil {
			return nil, fmt.Errorf("scan monthly movement row: %w", err)
		}
		out = append(out, r)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate monthly movement: %w", err)
	}
	return out, nil
}
