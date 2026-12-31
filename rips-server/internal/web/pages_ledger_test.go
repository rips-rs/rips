package web

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"
	"github.com/shopspring/decimal"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

func dec(s string) decimal.Decimal {
	d, err := decimal.NewFromString(s)
	if err != nil {
		panic(err)
	}
	return d
}

// A balanced trial balance renders, and says so.
func TestRunLedgerBalancedExecutes(t *testing.T) {
	data := runLedgerData{
		RunID:     "test-run",
		Available: true,
		Rows: []ledgerAccountRow{
			{AccountCode: "00110100", Description: "Cash and Cash Equivalents",
				AccountType: "Asset", Entries: 374, Debit: dec("100"), Credit: dec("40"),
				Net: dec("60"), InChart: true},
			{AccountCode: "30411002", Description: "Premium - Universal Life - Renewal",
				AccountType: "Revenue", Entries: 110, Debit: dec("0"), Credit: dec("60"),
				Net: dec("-60"), InChart: true},
		},
		TotalDebit:   dec("100"),
		TotalCredit:  dec("100"),
		OutOfBalance: decimal.Zero,
		Balanced:     true,
		TotalEntries: 484,
	}
	var sb strings.Builder
	if err := runLedgerTmpl.ExecuteTemplate(&sb, "layout", data); err != nil {
		t.Fatalf("ledger template execute: %v", err)
	}
	if !strings.Contains(sb.String(), "In balance") {
		t.Error("a balanced run must say so — the balance check is the point of the page")
	}
}

// An out-of-balance trial balance renders the alarm, not a quiet total.
//
// The whole value of a trial balance is that it can fail. A page that rendered
// the same either way would be a report that cannot tell you anything.
func TestRunLedgerOutOfBalanceRendersTheAlarm(t *testing.T) {
	data := runLedgerData{
		RunID:        "test-run",
		Available:    true,
		Rows:         []ledgerAccountRow{{AccountCode: "00110100", Debit: dec("100"), Credit: dec("40"), Net: dec("60")}},
		TotalDebit:   dec("100"),
		TotalCredit:  dec("40"),
		OutOfBalance: dec("60"),
		Balanced:     false,
		TotalEntries: 1,
	}
	var sb strings.Builder
	if err := runLedgerTmpl.ExecuteTemplate(&sb, "layout", data); err != nil {
		t.Fatalf("ledger template execute: %v", err)
	}
	out := sb.String()
	if !strings.Contains(out, "Out of balance") {
		t.Error("an unbalanced run must say so")
	}
	if strings.Contains(out, "In balance") {
		t.Error("must not also claim balance")
	}
}

// A code posted to but absent from the chart is surfaced, not silently blank.
func TestRunLedgerNamesAccountsMissingFromTheChart(t *testing.T) {
	data := runLedgerData{
		RunID:        "test-run",
		Available:    true,
		Rows:         []ledgerAccountRow{{AccountCode: "99999999", Entries: 3, InChart: false}},
		Balanced:     true,
		ChartMissing: []string{"99999999"},
	}
	var sb strings.Builder
	if err := runLedgerTmpl.ExecuteTemplate(&sb, "layout", data); err != nil {
		t.Fatalf("ledger template execute: %v", err)
	}
	if !strings.Contains(sb.String(), "not in the chart") {
		t.Error("a posting to an undeclared account is the most important thing on the page")
	}
}

// The three degraded states each render their own explanation.
func TestRunLedgerDegradedStatesExecute(t *testing.T) {
	for _, tc := range []struct {
		name string
		data runLedgerData
		want string
	}{
		{"ch unavailable", runLedgerData{RunID: "r"}, "ClickHouse unavailable"},
		{"query failed", runLedgerData{RunID: "r", Available: true, ErrorMsg: "boom"}, "Query failed"},
		{"no rows", runLedgerData{RunID: "r", Available: true}, "No transactions"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var sb strings.Builder
			if err := runLedgerTmpl.ExecuteTemplate(&sb, "layout", tc.data); err != nil {
				t.Fatalf("execute: %v", err)
			}
			if !strings.Contains(sb.String(), tc.want) {
				t.Errorf("expected %q — the four states must stay distinguishable", tc.want)
			}
		})
	}
}

// The account detail page renders both views, and the running balance is the
// accumulation rather than the month's movement.
func TestRunLedgerAccountExecutes(t *testing.T) {
	data := runLedgerAccountData{
		RunID:       "test-run",
		AccountCode: "30616020",
		Description: "Memo - Insurance In Force",
		AccountType: "Asset",
		Available:   true,
		Tagged:      true,
		SubAccounts: []ledger.SubAccountRow{
			{SubAccount: "face_amount", Entries: 100, Debit: dec("90"), Credit: dec("10")},
			{SubAccount: "", Entries: 2, Debit: dec("1"), Credit: dec("0")},
		},
		Monthly: []monthlyMovementLine{
			{Month: 0, Debit: dec("50"), Credit: dec("0"), Net: dec("50"), Balance: dec("50")},
			{Month: 1, Debit: dec("40"), Credit: dec("10"), Net: dec("30"), Balance: dec("80")},
		},
		Debit:   dec("91"),
		Credit:  dec("10"),
		Net:     dec("81"),
		Entries: 102,
	}
	var sb strings.Builder
	if err := runLedgerAccountTmpl.ExecuteTemplate(&sb, "layout", data); err != nil {
		t.Fatalf("ledger account template execute: %v", err)
	}
	out := sb.String()
	for _, want := range []string{"Sub-account split", "face_amount", "untagged", "Monthly movement"} {
		if !strings.Contains(out, want) {
			t.Errorf("expected %q in the account page", want)
		}
	}
}

// An untagged account says so rather than showing an empty split with no
// explanation. Most accounts carry no tags and that is not a fault.
func TestRunLedgerAccountUntaggedExplainsItself(t *testing.T) {
	data := runLedgerAccountData{
		RunID:       "test-run",
		AccountCode: "00110100",
		Available:   true,
		Tagged:      false,
		SubAccounts: []ledger.SubAccountRow{{SubAccount: "", Entries: 374, Debit: dec("1"), Credit: dec("0")}},
	}
	var sb strings.Builder
	if err := runLedgerAccountTmpl.ExecuteTemplate(&sb, "layout", data); err != nil {
		t.Fatalf("execute: %v", err)
	}
	if !strings.Contains(sb.String(), "No entries on this account carry a sub-account tag") {
		t.Error("an untagged account must explain itself")
	}
}

// Discard-only smoke test for the degraded states of the detail page.
func TestRunLedgerAccountDegradedStatesExecute(t *testing.T) {
	for _, d := range []runLedgerAccountData{
		{RunID: "r", AccountCode: "a"},
		{RunID: "r", AccountCode: "a", Available: true, ErrorMsg: "boom"},
		{RunID: "r", AccountCode: "a", Available: true},
	} {
		if err := runLedgerAccountTmpl.ExecuteTemplate(io.Discard, "layout", d); err != nil {
			t.Fatalf("execute: %v", err)
		}
	}
}

// The run page links to the ledger.
//
// A page nothing links to is a page nobody finds. Asserted here rather than
// checked once by hand, because the run page's action bar is edited often and
// a dropped link leaves no other trace — the route still answers, and the
// ledger simply stops being reachable by navigation.
func TestRunDetailLinksToTheLedger(t *testing.T) {
	var sb strings.Builder
	data := runDetailData{Run: &catalog.Run{RunID: "test-run"}}
	if err := runDetailTmpl.ExecuteTemplate(&sb, "layout", data); err != nil {
		t.Fatalf("run_detail template execute: %v", err)
	}
	if !strings.Contains(sb.String(), `href="/runs/test-run/ledger"`) {
		t.Error("the run page must link to the ledger")
	}
}

type stubTrialBalanceFetcher struct {
	rows []ledger.TrialBalanceRow
}

func (s *stubTrialBalanceFetcher) FetchTrialBalance(_ context.Context, _ uuid.UUID) ([]ledger.TrialBalanceRow, error) {
	return s.rows, nil
}

func TestRunLedgerBasisReclassifies30411001And30417541(t *testing.T) {
	runID := uuid.New()
	cat := &catalog.InspectCatalog{
		Presentation: []catalog.PresentationEntry{
			{
				Account:   "30411001",
				Statutory: &catalog.StatementLine{Line: "Premium Income", Class: "Revenue"},
				GAAP:      &catalog.StatementLine{Line: "Policyholder Deposits", Class: "Liability"},
			},
			{
				Account:   "30417541",
				Statutory: &catalog.StatementLine{Line: "Policyholder Account Values", Class: "Liability"},
				GAAP:      &catalog.StatementLine{Line: "Cost of Insurance Charges", Class: "Revenue"},
			},
		},
	}

	p := &pageHandlers{
		tbFetcher: &stubTrialBalanceFetcher{
			rows: []ledger.TrialBalanceRow{
				{AccountCode: "00110100", AccountType: "Asset", Entries: 10, Debit: dec("1000"), Credit: dec("0")},
				{AccountCode: "30214010", AccountType: "Liability", Entries: 10, Debit: dec("200"), Credit: dec("0")},
				{AccountCode: "30411001", AccountType: "Revenue", Entries: 10, Debit: dec("0"), Credit: dec("1000")},
				{AccountCode: "30417541", AccountType: "Revenue", Entries: 10, Debit: dec("0"), Credit: dec("200")},
			},
		},
		accountMetaFn: func() map[string]ledger.AccountMeta {
			return map[string]ledger.AccountMeta{
				"00110100": {Description: "Cash and Cash Equivalents", AccountType: "Asset"},
				"30214010": {Description: "Policyholder Account Values", AccountType: "Liability"},
				"30411001": {Description: "Premium - Universal Life - First Year", AccountType: "Revenue"},
				"30417541": {Description: "Cost of Insurance Charges", AccountType: "Revenue"},
			}
		},
	}
	p.catalog.Store(cat)
	p.catalogRefreshedAt.Store(time.Now().UnixNano())

	r := chi.NewRouter()
	r.Get("/runs/{id}/ledger", p.runLedger)

	// 1. Statutory basis:
	//    - 30411001 -> Revenue ("Premium Income")
	//    - 30417541 -> Liability ("Policyholder Account Values", rolled up with 30214010)
	statReq := httptest.NewRequest(http.MethodGet, "/runs/"+runID.String()+"/ledger?basis=statutory", nil)
	statRec := httptest.NewRecorder()
	r.ServeHTTP(statRec, statReq)
	if statRec.Code != http.StatusOK {
		t.Fatalf("GET ?basis=statutory status = %d; body = %s", statRec.Code, statRec.Body.String())
	}
	statHTML := statRec.Body.String()
	if !strings.Contains(statHTML, `data-account="30411001" data-class="Revenue"`) {
		t.Errorf("expected 30411001 classified as Revenue on statutory basis")
	}
	if !strings.Contains(statHTML, `data-account="30417541" data-class="Liability"`) {
		t.Errorf("expected 30417541 classified as Liability on statutory basis")
	}
	for _, want := range []string{
		"Statement Presentation (Statutory)",
		"Premium Income",
		"Policyholder Account Values",
		"Subtotal — Liability",
		"Subtotal — Revenue",
		`/runs/` + runID.String() + `/ledger?basis=carrying`,
		`/runs/` + runID.String() + `/ledger?basis=statutory`,
		`/runs/` + runID.String() + `/ledger?basis=gaap`,
	} {
		if !strings.Contains(statHTML, want) {
			t.Errorf("statutory HTML missing %q", want)
		}
	}

	// 2. GAAP basis:
	//    - 30411001 reclassifies Revenue -> Liability ("Policyholder Deposits")
	//    - 30417541 reclassifies Liability -> Revenue ("Cost of Insurance Charges")
	gaapReq := httptest.NewRequest(http.MethodGet, "/runs/"+runID.String()+"/ledger?basis=gaap", nil)
	gaapRec := httptest.NewRecorder()
	r.ServeHTTP(gaapRec, gaapReq)
	if gaapRec.Code != http.StatusOK {
		t.Fatalf("GET ?basis=gaap status = %d; body = %s", gaapRec.Code, gaapRec.Body.String())
	}
	gaapHTML := gaapRec.Body.String()
	if !strings.Contains(gaapHTML, `data-account="30411001" data-class="Liability"`) {
		t.Errorf("expected 30411001 reclassified Revenue -> Liability on GAAP basis")
	}
	if !strings.Contains(gaapHTML, `data-account="30417541" data-class="Revenue"`) {
		t.Errorf("expected 30417541 classified as Revenue on GAAP basis (Liability -> Revenue vs statutory)")
	}
	for _, want := range []string{
		"Statement Presentation (GAAP)",
		"Policyholder Deposits",
		"Cost of Insurance Charges",
	} {
		if !strings.Contains(gaapHTML, want) {
			t.Errorf("GAAP HTML missing %q", want)
		}
	}

	// Verify exact class subtotal math via applyLedgerBasis:
	// Statutory: Liability has 30214010 (DR 200) + 30417541 (CR 200) -> Net 0; Revenue has 30411001 (CR 1000) -> Net -1000.
	// GAAP:      Liability has 30214010 (DR 200) + 30411001 (CR 1000) -> Net -800; Revenue has 30417541 (CR 200) -> Net -200.
	baseRows := []ledgerAccountRow{
		{AccountCode: "00110100", AccountType: "Asset", CarryingType: "Asset", Entries: 10, Debit: dec("1000"), Credit: dec("0"), Net: dec("1000"), InChart: true},
		{AccountCode: "30214010", AccountType: "Liability", CarryingType: "Liability", Description: "Policyholder Account Values", Entries: 10, Debit: dec("200"), Credit: dec("0"), Net: dec("200"), InChart: true},
		{AccountCode: "30411001", AccountType: "Revenue", CarryingType: "Revenue", Description: "Premium - UL - FY", Entries: 10, Debit: dec("0"), Credit: dec("1000"), Net: dec("-1000"), InChart: true},
		{AccountCode: "30417541", AccountType: "Revenue", CarryingType: "Revenue", Description: "Cost of Insurance Charges", Entries: 10, Debit: dec("0"), Credit: dec("200"), Net: dec("-200"), InChart: true},
	}
	presMap := p.presentationMap(context.Background())

	_, statGroups := applyLedgerBasis(baseRows, ledgerBasisStatutory, presMap)
	_, gaapGroups := applyLedgerBasis(baseRows, ledgerBasisGAAP, presMap)

	findGroup := func(gs []ledgerClassGroup, cls string) ledgerClassGroup {
		for _, g := range gs {
			if g.Class == cls {
				return g
			}
		}
		t.Fatalf("missing group %s", cls)
		return ledgerClassGroup{}
	}

	if got := findGroup(statGroups, "Liability").Net; !got.Equal(dec("0")) {
		t.Errorf("statutory Liability subtotal Net = %s, want 0", got)
	}
	if got := findGroup(statGroups, "Revenue").Net; !got.Equal(dec("-1000")) {
		t.Errorf("statutory Revenue subtotal Net = %s, want -1000", got)
	}
	if got := findGroup(gaapGroups, "Liability").Net; !got.Equal(dec("-800")) {
		t.Errorf("GAAP Liability subtotal Net = %s, want -800", got)
	}
	if got := findGroup(gaapGroups, "Revenue").Net; !got.Equal(dec("-200")) {
		t.Errorf("GAAP Revenue subtotal Net = %s, want -200", got)
	}

	// 3. Invalid ?basis= rejects with 400 Bad Request.
	badReq := httptest.NewRequest(http.MethodGet, "/runs/"+runID.String()+"/ledger?basis=ifrs17", nil)
	badRec := httptest.NewRecorder()
	r.ServeHTTP(badRec, badReq)
	if badRec.Code != http.StatusBadRequest {
		t.Errorf("GET ?basis=ifrs17 status = %d, want 400", badRec.Code)
	}
}

func TestApplyLedgerBasis_BasisOnlyExcludesOtherBasisReserveAccounts(t *testing.T) {
	dec := func(s string) decimal.Decimal {
		d, err := decimal.NewFromString(s)
		if err != nil {
			t.Fatal(err)
		}
		return d
	}

	rows := []ledgerAccountRow{
		{AccountCode: "00214000", AccountType: "Liability", CarryingType: "Liability", Net: dec("-1000"), InChart: true},
		{AccountCode: "00514050", AccountType: "Expense", CarryingType: "Expense", Net: dec("1000"), InChart: true},
		{AccountCode: "00214001", AccountType: "Liability", CarryingType: "Liability", Net: dec("-900"), InChart: true},
		{AccountCode: "00514051", AccountType: "Expense", CarryingType: "Expense", Net: dec("900"), InChart: true},
		{AccountCode: "00214002", AccountType: "Liability", CarryingType: "Liability", Net: dec("-850"), InChart: true},
		{AccountCode: "00514052", AccountType: "Expense", CarryingType: "Expense", Net: dec("850"), InChart: true},
	}

	pres := map[string]catalog.PresentationEntry{
		"00214000": {Account: "00214000", BasisOnly: true, Statutory: &catalog.StatementLine{Line: "Aggregate Reserve for Life Contracts", Class: "Liability"}},
		"00514050": {Account: "00514050", BasisOnly: true, Statutory: &catalog.StatementLine{Line: "Increase in Aggregate Reserves", Class: "Expense"}},
		"00214001": {Account: "00214001", BasisOnly: true, GAAP: &catalog.StatementLine{Line: "Future Policy Benefits (GAAP)", Class: "Liability"}},
		"00514051": {Account: "00514051", BasisOnly: true, GAAP: &catalog.StatementLine{Line: "Change in Future Policy Benefits (GAAP)", Class: "Expense"}},
		"00214002": {Account: "00214002", BasisOnly: true, Tax: &catalog.StatementLine{Line: "Tax Policy Reserves (IRC §807)", Class: "Liability"}},
		"00514052": {Account: "00514052", BasisOnly: true, Tax: &catalog.StatementLine{Line: "Change in Tax Policy Reserves", Class: "Expense"}},
	}

	statRows, _ := applyLedgerBasis(rows, ledgerBasisStatutory, pres)
	if len(statRows) != 2 || statRows[0].AccountCode != "00214000" || statRows[1].AccountCode != "00514050" {
		t.Errorf("statutory statement must include only statutory reserve accounts (00214000/00514050), got %+v", statRows)
	}

	gaapRows, _ := applyLedgerBasis(rows, ledgerBasisGAAP, pres)
	if len(gaapRows) != 2 || gaapRows[0].AccountCode != "00214001" || gaapRows[1].AccountCode != "00514051" {
		t.Errorf("GAAP statement must include only GAAP reserve accounts (00214001/00514051), got %+v", gaapRows)
	}

	taxRows, taxGroups := applyLedgerBasis(rows, ledgerBasisTax, pres)
	if len(taxRows) != 2 || taxRows[0].AccountCode != "00214002" || taxRows[1].AccountCode != "00514052" {
		t.Errorf("Tax statement must include only Tax reserve accounts (00214002/00514052), got %+v", taxRows)
	}
	if len(taxGroups) != 2 {
		t.Errorf("Tax statement must group Liability and Expense lines, got %d groups", len(taxGroups))
	}

	carryingRows, _ := applyLedgerBasis(rows, ledgerBasisCarrying, pres)
	if len(carryingRows) != 6 {
		t.Errorf("carrying trial balance must retain all 6 posted reserve accounts, got %d", len(carryingRows))
	}

	// Statutory-only run viewed on GAAP or Tax surfaces an explanatory BasisReserveNote
	// referencing the actual mapping keys (never non-existent config keys);
	// a run that actually booked GAAP/Tax reserves produces an empty note.
	statOnlyRows := rows[:2]
	gaapNote := basisReserveNote(statOnlyRows, ledgerBasisGAAP, pres)
	if gaapNote == "" {
		t.Error("expected BasisReserveNote when viewing GAAP on a statutory-only run")
	}
	if !strings.Contains(gaapNote, "gaap_reserve") || strings.Contains(gaapNote, "booked_reserve_bases") {
		t.Errorf("unexpected GAAP BasisReserveNote wording: %q", gaapNote)
	}
	taxNote := basisReserveNote(statOnlyRows, ledgerBasisTax, pres)
	if taxNote == "" {
		t.Error("expected BasisReserveNote when viewing Tax on a statutory-only run")
	}
	if !strings.Contains(taxNote, "tax_reserve") || strings.Contains(taxNote, "booked_reserve_bases") {
		t.Errorf("unexpected Tax BasisReserveNote wording: %q", taxNote)
	}
	if note := basisReserveNote(rows, ledgerBasisGAAP, pres); note != "" {
		t.Errorf("unexpected BasisReserveNote when GAAP reserves are booked: %s", note)
	}
	if note := basisReserveNote(rows, ledgerBasisTax, pres); note != "" {
		t.Errorf("unexpected BasisReserveNote when Tax reserves are booked: %s", note)
	}

	// ISWL products post statutory reserves to 20214000 / 00514050. Both must have
	// basis_only = true so GAAP/Tax statements never render a one-sided 20214000
	// liability without its offsetting expense leg.
	iswlRows := []ledgerAccountRow{
		{AccountCode: "20214000", AccountType: "Liability", CarryingType: "Liability", Net: dec("-500"), InChart: true},
		{AccountCode: "00514050", AccountType: "Expense", CarryingType: "Expense", Net: dec("500"), InChart: true},
	}
	iswlPres := map[string]catalog.PresentationEntry{
		"20214000": {Account: "20214000", BasisOnly: true, Statutory: &catalog.StatementLine{Line: "Aggregate Reserves for Life Policies", Class: "Liability"}},
		"00514050": pres["00514050"],
	}
	if got, _ := applyLedgerBasis(iswlRows, ledgerBasisCarrying, iswlPres); len(got) != 2 {
		t.Errorf("ISWL carrying view must retain both reserve legs, got %d", len(got))
	}
	if got, _ := applyLedgerBasis(iswlRows, ledgerBasisStatutory, iswlPres); len(got) != 2 {
		t.Errorf("ISWL statutory view must retain both reserve legs, got %d", len(got))
	}
	if got, _ := applyLedgerBasis(iswlRows, ledgerBasisGAAP, iswlPres); len(got) != 0 {
		t.Errorf("ISWL GAAP view must omit both statutory-only reserve legs (no one-sided 20214000), got %+v", got)
	}
	if got, _ := applyLedgerBasis(iswlRows, ledgerBasisTax, iswlPres); len(got) != 0 {
		t.Errorf("ISWL Tax view must omit both statutory-only reserve legs (no one-sided 20214000), got %+v", got)
	}
	if note := basisReserveNote(iswlRows, ledgerBasisGAAP, iswlPres); note == "" {
		t.Error("expected BasisReserveNote for ISWL statutory-only run viewed on GAAP")
	}
	if note := basisReserveNote(iswlRows, ledgerBasisTax, iswlPres); note == "" {
		t.Error("expected BasisReserveNote for ISWL statutory-only run viewed on Tax")
	}
}
