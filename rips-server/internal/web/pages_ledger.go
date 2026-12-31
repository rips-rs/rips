package web

import (
	"context"
	"log/slog"
	"net/http"
	"sort"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"
	"github.com/shopspring/decimal"
	"golang.org/x/sync/errgroup"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

const (
	ledgerBasisCarrying  = "carrying"
	ledgerBasisStatutory = "statutory"
	ledgerBasisGAAP      = "gaap"
	ledgerBasisTax       = "tax"
)

type trialBalanceFetcher interface {
	FetchTrialBalance(ctx context.Context, runID uuid.UUID) ([]ledger.TrialBalanceRow, error)
}

func parseLedgerBasis(raw string) (string, bool) {
	switch raw {
	case "", ledgerBasisCarrying:
		return ledgerBasisCarrying, true
	case ledgerBasisStatutory:
		return ledgerBasisStatutory, true
	case ledgerBasisGAAP:
		return ledgerBasisGAAP, true
	case ledgerBasisTax:
		return ledgerBasisTax, true
	default:
		return "", false
	}
}

// runLedgerData drives the trial-balance page.
//
// Four states, the same convention the diagnostics and direction-change
// viewers use: ClickHouse unavailable, query failed, no rows, rows present.
// They are distinct on purpose — "no postings" and "could not ask" look
// identical to a reader who is only shown an empty table.
type runLedgerData struct {
	RunID     string
	Basis     string
	Available bool
	ErrorMsg  string
	Rows      []ledgerAccountRow
	Groups    []ledgerClassGroup

	TotalDebit   decimal.Decimal
	TotalCredit  decimal.Decimal
	Balanced     bool
	OutOfBalance decimal.Decimal

	TotalEntries uint64
	// ChartMissing lists codes that were posted to but are not in the chart
	// of accounts. Normally empty; when it is not, it is the most important
	// thing on the page.
	ChartMissing []string
	// BasisReserveNote explains when a GAAP or Tax statement view omitted
	// statutory-only reserve postings because this run did not book reserves
	// on the requested basis (e.g. Term/WL statutory-only runs or products
	// that do not compute a gaap/tax basis and declare gaap_reserve/tax_reserve).
	BasisReserveNote string
}

// ledgerAccountRow is one line of the trial balance.
type ledgerAccountRow struct {
	AccountCode   string
	Description   string
	AccountType   string
	CarryingType  string
	StatementLine string
	Reclassified  bool
	Entries       uint64
	Debit         decimal.Decimal
	Credit        decimal.Decimal
	Net           decimal.Decimal
	InChart       bool
}

// ledgerLineSubtotal aggregates one or more accounts sharing a statement line
// within a presentation class (e.g. 30411001 + 30411002 -> "Policyholder Deposits").
type ledgerLineSubtotal struct {
	Line    string
	Entries uint64
	Debit   decimal.Decimal
	Credit  decimal.Decimal
	Net     decimal.Decimal
}

// ledgerClassGroup groups accounts and statement-line subtotals under one
// statement class (Asset, Liability, Equity, Revenue, Expense).
type ledgerClassGroup struct {
	Class   string
	Lines   []ledgerLineSubtotal
	Rows    []ledgerAccountRow
	Entries uint64
	Debit   decimal.Decimal
	Credit  decimal.Decimal
	Net     decimal.Decimal
}

func fallbackStatementLine(row ledgerAccountRow) string {
	if row.Description != "" {
		return row.Description
	}
	return row.AccountCode
}

var canonicalClassOrder = []string{"Asset", "Liability", "Equity", "Revenue", "Expense"}

// applyLedgerBasis reclassifies trial-balance rows according to basis
// ("carrying", "statutory", or "gaap") using [[presentation]] entries from the
// inspect catalog, and groups them by class with statement-line and class subtotals.
func applyLedgerBasis(
	rows []ledgerAccountRow,
	basis string,
	presentation map[string]catalog.PresentationEntry,
) ([]ledgerAccountRow, []ledgerClassGroup) {
	out := make([]ledgerAccountRow, 0, len(rows))
	byClass := make(map[string][]ledgerAccountRow)
	var extraClasses []string
	knownClass := map[string]bool{
		"Asset":     true,
		"Liability": true,
		"Equity":    true,
		"Revenue":   true,
		"Expense":   true,
	}

	for _, row := range rows {
		carrying := row.CarryingType
		if carrying == "" {
			carrying = row.AccountType
		}
		row.CarryingType = carrying

		presentedClass := carrying
		stmtLine := ""

		switch basis {
		case ledgerBasisStatutory:
			if pres, ok := presentation[row.AccountCode]; ok {
				if pres.Statutory != nil {
					presentedClass = pres.Statutory.Class
					stmtLine = pres.Statutory.Line
				} else if pres.BasisOnly {
					// Basis-specific account (e.g. GAAP/Tax reserves) omitted
					// from the statutory financial statement.
					continue
				} else {
					stmtLine = fallbackStatementLine(row)
				}
			} else {
				stmtLine = fallbackStatementLine(row)
			}
		case ledgerBasisGAAP:
			if pres, ok := presentation[row.AccountCode]; ok {
				if pres.GAAP != nil {
					presentedClass = pres.GAAP.Class
					stmtLine = pres.GAAP.Line
				} else if pres.BasisOnly {
					// Basis-specific account (e.g. Statutory/Tax reserves) omitted
					// from the GAAP financial statement.
					continue
				} else {
					stmtLine = fallbackStatementLine(row)
				}
			} else {
				stmtLine = fallbackStatementLine(row)
			}
		case ledgerBasisTax:
			if pres, ok := presentation[row.AccountCode]; ok {
				if pres.Tax != nil {
					presentedClass = pres.Tax.Class
					stmtLine = pres.Tax.Line
				} else if pres.BasisOnly {
					// Basis-specific account (e.g. Statutory/GAAP reserves) omitted
					// from the Tax financial statement.
					continue
				} else {
					stmtLine = fallbackStatementLine(row)
				}
			} else {
				stmtLine = fallbackStatementLine(row)
			}
		default:
			presentedClass = carrying
			stmtLine = ""
		}

		row.AccountType = presentedClass
		row.StatementLine = stmtLine
		row.Reclassified = presentedClass != carrying && carrying != ""
		out = append(out, row)

		if !knownClass[presentedClass] {
			if _, seen := byClass[presentedClass]; !seen {
				extraClasses = append(extraClasses, presentedClass)
			}
		}
		byClass[presentedClass] = append(byClass[presentedClass], row)
	}

	sort.Strings(extraClasses)
	order := append(append([]string(nil), canonicalClassOrder...), extraClasses...)

	var groups []ledgerClassGroup
	for _, cls := range order {
		clsRows := byClass[cls]
		if len(clsRows) == 0 {
			continue
		}
		grp := ledgerClassGroup{
			Class: cls,
			Rows:  clsRows,
		}
		lineIdx := make(map[string]int)
		for _, r := range clsRows {
			grp.Entries += r.Entries
			grp.Debit = grp.Debit.Add(r.Debit)
			grp.Credit = grp.Credit.Add(r.Credit)
			grp.Net = grp.Net.Add(r.Net)

			lineKey := r.StatementLine
			if lineKey == "" {
				lineKey = fallbackStatementLine(r)
			}
			idx, exists := lineIdx[lineKey]
			if !exists {
				idx = len(grp.Lines)
				lineIdx[lineKey] = idx
				grp.Lines = append(grp.Lines, ledgerLineSubtotal{Line: lineKey})
			}
			sub := &grp.Lines[idx]
			sub.Entries += r.Entries
			sub.Debit = sub.Debit.Add(r.Debit)
			sub.Credit = sub.Credit.Add(r.Credit)
			sub.Net = sub.Net.Add(r.Net)
		}
		groups = append(groups, grp)
	}

	return out, groups
}

// basisReserveNote returns an explanatory note when viewing a GAAP or Tax
// statement on a run that posted statutory-only reserve accounts (e.g., Term/WL
// runs or products that do not compute a gaap/tax basis and declare
// gaap_reserve/tax_reserve in product_mappings.toml).
func basisReserveNote(
	rawRows []ledgerAccountRow,
	basis string,
	presentation map[string]catalog.PresentationEntry,
) string {
	if basis != ledgerBasisGAAP && basis != ledgerBasisTax {
		return ""
	}
	omittedBasisOnly := false
	matchedTargetBasisOnly := false
	for _, row := range rawRows {
		pres, ok := presentation[row.AccountCode]
		if !ok || !pres.BasisOnly {
			continue
		}
		if basis == ledgerBasisGAAP && pres.GAAP != nil {
			matchedTargetBasisOnly = true
		} else if basis == ledgerBasisTax && pres.Tax != nil {
			matchedTargetBasisOnly = true
		} else {
			omittedBasisOnly = true
		}
	}
	if omittedBasisOnly && !matchedTargetBasisOnly {
		if basis == ledgerBasisGAAP {
			return "No GAAP reserve postings were booked for this run (statutory-only reserve accounts are omitted from the GAAP statement; a product must compute a gaap valuation basis and declare gaap_reserve / gaap_reserve_expense in product_mappings.toml to book GAAP reserves)."
		}
		return "No Tax reserve postings were booked for this run (statutory/GAAP-only reserve accounts are omitted from the Tax statement; a product must compute a tax valuation basis and declare tax_reserve / tax_reserve_expense in product_mappings.toml to book Tax reserves)."
	}
	return ""
}

func (p *pageHandlers) presentationMap(ctx context.Context) map[string]catalog.PresentationEntry {
	cat := p.currentCatalog()
	if cat == nil {
		p.refreshCatalog(ctx)
		cat = p.currentCatalog()
	}
	if cat == nil || len(cat.Presentation) == 0 {
		return nil
	}
	m := make(map[string]catalog.PresentationEntry, len(cat.Presentation))
	for _, e := range cat.Presentation {
		m[e.Account] = e
	}
	return m
}

// runLedger renders GET /runs/{id}/ledger — the run's trial balance.
//
// The headline is the balance check. Double entry is principle 2 of this
// system, and a trial balance is where it either holds or does not; showing
// the accounts without showing whether they balance would be a report that
// cannot fail.
func (p *pageHandlers) runLedger(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	basis, ok := parseLedgerBasis(r.URL.Query().Get("basis"))
	if !ok {
		http.Error(w, "Invalid basis: must be carrying, statutory, gaap, or tax", http.StatusBadRequest)
		return
	}
	data := runLedgerData{RunID: id, Basis: basis}

	fetcher := p.tbFetcher
	if fetcher == nil && p.chClient != nil {
		fetcher = p.chClient
	}
	if fetcher == nil {
		p.renderLedger(w, r, &data)
		return
	}

	runUUID, err := uuid.Parse(id)
	if err != nil {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	data.Available = true
	rows, err := fetcher.FetchTrialBalance(r.Context(), runUUID)
	if err != nil {
		slog.Error("fetch trial balance failed", "run_id", id, "error", err)
		data.ErrorMsg = err.Error()
		p.renderLedger(w, r, &data)
		return
	}

	meta := p.accountMeta(r)
	for _, row := range rows {
		m, inChart := meta[row.AccountCode]
		line := ledgerAccountRow{
			AccountCode:  row.AccountCode,
			Description:  m.Description,
			AccountType:  row.AccountType,
			CarryingType: row.AccountType,
			Entries:      row.Entries,
			Debit:        row.Debit,
			Credit:       row.Credit,
			Net:          row.Net(),
			InChart:      inChart,
		}
		// The chart's own type wins when it has one: ClickHouse stores the
		// type the engine stamped at posting time, and the chart is the book
		// of record. They agree today; a disagreement would be worth seeing,
		// and preferring the chart is what makes it visible as a changed
		// label rather than hidden as two sources quietly differing.
		if inChart && m.AccountType != "" {
			line.AccountType = m.AccountType
			line.CarryingType = m.AccountType
		}
		if !inChart && len(meta) > 0 {
			data.ChartMissing = append(data.ChartMissing, row.AccountCode)
		}
		data.TotalDebit = data.TotalDebit.Add(row.Debit)
		data.TotalCredit = data.TotalCredit.Add(row.Credit)
		data.TotalEntries += row.Entries
		data.Rows = append(data.Rows, line)
	}

	if len(data.Rows) > 0 {
		presMap := p.presentationMap(r.Context())
		rawRows := data.Rows
		data.Rows, data.Groups = applyLedgerBasis(rawRows, basis, presMap)
		data.BasisReserveNote = basisReserveNote(rawRows, basis, presMap)
	}

	data.OutOfBalance = data.TotalDebit.Sub(data.TotalCredit)
	data.Balanced = data.OutOfBalance.IsZero()

	p.renderLedger(w, r, &data)
}

func (p *pageHandlers) renderLedger(w http.ResponseWriter, r *http.Request, data *runLedgerData) {
	renderTemplate(w, p.errWriter, r, runLedgerTmpl, "layout", "run_ledger.html", data)
}

// accountMeta reads the chart of accounts, or returns an empty map.
//
// A PostgreSQL failure here is deliberately NOT a page failure: the ledger is
// in ClickHouse and is perfectly readable by code alone. Losing the names
// costs legibility, not correctness, and a page that refuses to render because
// it could not fetch a label is worse than one that shows `30411002`.
func (p *pageHandlers) accountMeta(r *http.Request) map[string]ledger.AccountMeta {
	if p.accountMetaFn != nil {
		return p.accountMetaFn()
	}
	if p.dbPool == nil {
		return nil
	}
	meta, err := ledger.LoadAccountMeta(r.Context(), p.dbPool)
	if err != nil {
		slog.Warn("chart of accounts unavailable; ledger shows codes only", "error", err)
		return nil
	}
	return meta
}

// runLedgerAccountData drives the per-account detail page.
type runLedgerAccountData struct {
	RunID       string
	AccountCode string
	Description string
	AccountType string
	Available   bool
	ErrorMsg    string

	SubAccounts []ledger.SubAccountRow
	Monthly     []monthlyMovementLine

	Debit   decimal.Decimal
	Credit  decimal.Decimal
	Net     decimal.Decimal
	Entries uint64

	// Tagged reports whether any entry carries a sub-account. False means the
	// split has nothing to say about this account, which is the normal case:
	// tags are for the handful of accounts that carry more than one kind of
	// thing.
	Tagged bool
}

// monthlyMovementLine is one month's movement plus the balance it leaves.
type monthlyMovementLine struct {
	Month   uint32
	Debit   decimal.Decimal
	Credit  decimal.Decimal
	Net     decimal.Decimal
	Balance decimal.Decimal
}

// runLedgerAccount renders GET /runs/{id}/ledger/{account}.
//
// Two views of one account: its sub-account split (T-400 of
// `spec/transaction-account-mapping` — the detail the data has carried since
// sub-accounts were added, with nowhere to show it), and its month-by-month
// movement with a running balance.
//
// The running balance is accumulated here rather than queried, because it is
// the reader's question — "what did this account stand at in month 14?" — and
// for a memo account it is the whole point: those post a CHANGE each month
// precisely so the accumulation equals the level.
func (p *pageHandlers) runLedgerAccount(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	code := chi.URLParam(r, "account")
	data := runLedgerAccountData{RunID: id, AccountCode: code}

	if p.chClient == nil {
		p.renderLedgerAccount(w, r, &data)
		return
	}

	runUUID, err := uuid.Parse(id)
	if err != nil {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	if meta := p.accountMeta(r); meta != nil {
		if m, ok := meta[code]; ok {
			data.Description = m.Description
			data.AccountType = m.AccountType
		}
	}

	data.Available = true

	var (
		subs   []ledger.SubAccountRow
		months []ledger.MonthlyMovementRow
	)
	g, gctx := errgroup.WithContext(r.Context())
	g.Go(func() error {
		var fetchErr error
		subs, fetchErr = p.chClient.FetchAccountSubAccounts(gctx, runUUID, code)
		if fetchErr != nil {
			slog.Error("fetch sub-account split failed", "run_id", id, "account", code, "error", fetchErr)
		}
		return fetchErr
	})
	g.Go(func() error {
		var fetchErr error
		months, fetchErr = p.chClient.FetchAccountMonthly(gctx, runUUID, code)
		if fetchErr != nil {
			slog.Error("fetch monthly movement failed", "run_id", id, "account", code, "error", fetchErr)
		}
		return fetchErr
	})
	if err := g.Wait(); err != nil {
		data.ErrorMsg = err.Error()
		p.renderLedgerAccount(w, r, &data)
		return
	}

	data.SubAccounts = subs
	for _, s := range subs {
		data.Debit = data.Debit.Add(s.Debit)
		data.Credit = data.Credit.Add(s.Credit)
		data.Entries += s.Entries
		if s.SubAccount != "" {
			data.Tagged = true
		}
	}
	data.Net = data.Debit.Sub(data.Credit)

	balance := decimal.Zero
	for _, m := range months {
		balance = balance.Add(m.Net())
		data.Monthly = append(data.Monthly, monthlyMovementLine{
			Month:   m.Month,
			Debit:   m.Debit,
			Credit:  m.Credit,
			Net:     m.Net(),
			Balance: balance,
		})
	}

	sort.Slice(data.SubAccounts, func(i, j int) bool {
		return data.SubAccounts[i].SubAccount < data.SubAccounts[j].SubAccount
	})

	p.renderLedgerAccount(w, r, &data)
}

func (p *pageHandlers) renderLedgerAccount(w http.ResponseWriter, r *http.Request, data *runLedgerAccountData) {
	renderTemplate(w, p.errWriter, r, runLedgerAccountTmpl, "layout", "run_ledger_account.html", data)
}
