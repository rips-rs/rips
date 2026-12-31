package auditworkbook

// sheet_projection.go — T-021: one column per registry quantity in
// topo-sorted order, one live-formula row per projection month. Templates are
// resolved by substituting column letters and row numbers: {qid} → same-row
// cell of that quantity's column, {prev} → the same column one row up, and
// defined names (InitialAV, COI_Table, …) pass through untouched. No raw
// values appear in formula columns — the only literals are the month index.
//
// workbook-solve-for T-121 parameterizes the layout (sheet name, months,
// premium defined-name, column offset) so the same registry renders both the
// run-horizon Projection sheet and the maturity-horizon Solve-Projection
// sheet — the latter with a twin column set at SolvePremium+1000 and a
// bind-guard column for the in-sheet closed form (design §2.3).

import (
	"fmt"
	"strings"

	"github.com/xuri/excelize/v2"
)

const (
	projHeaderRow = 4 // header row; data starts on the row below
	projDataStart = 5 // month 1 row (freeze panes anchor D5 per T-021)

	// twinPremiumStep is P₁ − P₀ for the twin column set (design §2.3).
	twinPremiumStep = 1000
)

// projCell returns the cell address of qid's value for the given month.
func projCell(cols map[string]string, qid string, month int) string {
	return fmt.Sprintf("%s%d", cols[qid], projDataStart+month-1)
}

// projStyles caches per-(format, banded) locked cell styles for the
// projection column sets.
type projStyles struct {
	f     *excelize.File
	cache map[string]int
}

func newProjStyles(f *excelize.File) *projStyles {
	return &projStyles{f: f, cache: make(map[string]int)}
}

func (p *projStyles) styleFor(format string, banded bool) (int, error) {
	key := fmt.Sprintf("%s|%v", format, banded)
	if id, ok := p.cache[key]; ok {
		return id, nil
	}
	s := &excelize.Style{Protection: &excelize.Protection{Locked: true}}
	if format != "" {
		s.CustomNumFmt = &format
	}
	if banded {
		s.Fill = excelize.Fill{Type: "pattern", Pattern: 1, Color: []string{"EFF4F9"}}
	}
	id, err := p.f.NewStyle(s)
	if err != nil {
		return 0, err
	}
	p.cache[key] = id
	return id, nil
}

// writeColumnSet lays out one full registry column set on sheet, starting at
// 1-based column startCol, for the given number of months. renames remaps
// defined names in every resolved formula (e.g. AnnualPremium →
// SolvePremium for the solve twin, or the guaranteed-element names for the
// at-issue guaranteed set); headerSuffix distinguishes twin headers.
// Returns the QID → column-letter map for the set.
func writeColumnSet(f *excelize.File, ps *projStyles, st *styles, reg *Registry, sheet string,
	order []string, months, startCol int, renames map[string]string, headerSuffix string) (map[string]string, error) {
	cols := make(map[string]string, len(order))
	for i, qid := range order {
		letter, err := excelize.ColumnNumberToName(startCol + i)
		if err != nil {
			return nil, err
		}
		cols[qid] = letter
	}

	for _, qid := range order {
		e := reg.Entries[qid]
		col := cols[qid]
		header := fmt.Sprintf("%s%d", col, projHeaderRow)
		if err := f.SetCellStr(sheet, header, qid+headerSuffix); err != nil {
			return nil, err
		}
		if err := f.SetCellStyle(sheet, header, header, st.tableHeader); err != nil {
			return nil, err
		}
		if err := f.SetColWidth(sheet, col, col, 13); err != nil {
			return nil, err
		}

		for m := 1; m <= months; m++ {
			cell := projCell(cols, qid, m)
			if e.Kind == KindIndex {
				// The month index is the one literal column (row position).
				if err := f.SetCellInt(sheet, cell, int64(m)); err != nil {
					return nil, err
				}
			} else {
				template := e.Template
				if m > 1 && e.PrevTemplate != "" {
					template = e.PrevTemplate
				}
				formula, err := resolveTemplate(template, cols, qid, m)
				if err != nil {
					return nil, fmt.Errorf("%s month %d: %w", qid, m, err)
				}
				for from, to := range renames {
					formula = strings.ReplaceAll(formula, from, to)
				}
				if err := f.SetCellFormula(sheet, cell, formula); err != nil {
					return nil, err
				}
			}
			banded := (((m - 1) / 12) % 2) == 1 // alternate policy years
			style, err := ps.styleFor(e.Format, banded)
			if err != nil {
				return nil, err
			}
			if err := f.SetCellStyle(sheet, cell, cell, style); err != nil {
				return nil, err
			}
		}
	}
	return cols, nil
}

// buildProjectionSheet writes the run-horizon Projection sheet and returns the
// QID → column-letter map the Tie-Out sheet links against.
func buildProjectionSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig, prov Provenance) (map[string]string, error) {
	sheet := SheetProjection
	order, err := reg.TopoOrder()
	if err != nil {
		return nil, err
	}

	title := fmt.Sprintf("Projection — %s, policy %s, run %s (all cells below the header are locked live formulas)",
		cfg.ProductKey, prov.PolicyID, prov.RunID)
	if err := f.SetCellStr(sheet, "A1", title); err != nil {
		return nil, err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return nil, err
	}

	ps := newProjStyles(f)
	cols, err := writeColumnSet(f, ps, st, reg, sheet, order, cfg.ProjectionMonths, 1, nil, "")
	if err != nil {
		return nil, err
	}

	if err := f.SetPanes(sheet, &excelize.Panes{
		Freeze:      true,
		XSplit:      3, // freeze columns A:C (mo / pol_yr / att_age)
		YSplit:      projHeaderRow,
		TopLeftCell: fmt.Sprintf("D%d", projDataStart),
		ActivePane:  "bottomRight",
	}); err != nil {
		return nil, err
	}
	if err := protectSignalOnly(f, sheet); err != nil {
		return nil, err
	}
	return cols, nil
}

// solveProjCols carries the Solve-Projection sheet's column maps: the primary
// set at SolvePremium, the twin set at SolvePremium+1000, and the bind-guard
// column letter.
type solveProjCols struct {
	p0    map[string]string
	p1    map[string]string
	guard string
}

// buildSolveProjectionSheet writes the maturity-horizon projection driven by
// the SolvePremium input (workbook-solve-for T-121): the same registry
// instantiated to T = SolveMonths(), a twin column set at
// SolvePremium+1000, and a per-month bind-guard column flagging any
// MAX-branch flip between the twins (corridor DB, NAR floor, CSV floor —
// design §2.3). Guard = 0 across all months ⇒ the closed-form P* is exact.
func buildSolveProjectionSheet(f *excelize.File, st *styles, reg *Registry, cfg *WorkbookConfig) (*solveProjCols, error) {
	sheet := SheetSolveProjection
	order, err := reg.TopoOrder()
	if err != nil {
		return nil, err
	}
	months := cfg.SolveMonths()
	if months <= 0 {
		return nil, fmt.Errorf("solve projection: non-positive solve horizon %d (maturity %d, issue %d)",
			months, cfg.MaturityAge, cfg.IssueAge)
	}

	title := fmt.Sprintf("Solve-Projection — %s to maturity month %d (driven by SolvePremium; twin set at SolvePremium+%d for the closed form)",
		cfg.ProductKey, months, twinPremiumStep)
	if err := f.SetCellStr(sheet, "A1", title); err != nil {
		return nil, err
	}
	if err := f.SetCellStyle(sheet, "A1", "A1", st.title); err != nil {
		return nil, err
	}

	ps := newProjStyles(f)
	p0, err := writeColumnSet(f, ps, st, reg, sheet, order, months, 1, map[string]string{"AnnualPremium": "SolvePremium"}, "")
	if err != nil {
		return nil, fmt.Errorf("solve projection (P0 set): %w", err)
	}
	twinPremium := fmt.Sprintf("(SolvePremium+%d)", twinPremiumStep)
	p1, err := writeColumnSet(f, ps, st, reg, sheet, order, months, len(order)+1,
		map[string]string{"AnnualPremium": twinPremium}, "@P1")
	if err != nil {
		return nil, fmt.Errorf("solve projection (P1 twin set): %w", err)
	}

	// Unmissable banners over the two column sets: the twin marches at
	// SolvePremium + $1,000 as closed-form/bind-guard APPARATUS — its
	// terminal AV is NOT the solve result (an examiner reading the last
	// eom_av@P1 as "the AV at maturity" overstates the outcome ~4×).
	primaryBanner := fmt.Sprintf("%s%d", p0["mo"], projHeaderRow-1)
	if err := f.SetCellStr(sheet, primaryBanner,
		"◀ PRIMARY column set — marches at SolvePremium (the solve result)"); err != nil {
		return nil, err
	}
	if err := f.SetCellStyle(sheet, primaryBanner, primaryBanner, st.tableHeader); err != nil {
		return nil, err
	}
	twinBanner := fmt.Sprintf("%s%d", p1["mo"], projHeaderRow-1)
	if err := f.SetCellStr(sheet, twinBanner,
		fmt.Sprintf("◀ TWIN set @ SolvePremium+$%d — closed-form/bind-guard apparatus only, NOT the solve result", twinPremiumStep)); err != nil {
		return nil, err
	}
	if err := f.SetCellStyle(sheet, twinBanner, twinBanner, st.tableHeader); err != nil {
		return nil, err
	}

	// Bind-guard column: 0 when every modeled MAX branch resolves the same
	// way at P0 and P1 for the month, 1 otherwise. The three branches the
	// sheet models (design §2.3): corridor DB (MAX(SpecifiedAmount, gpt_pct×AV)), the
	// NAR floor (MAX(discDB − AV, 0)), and the CSV floor
	// (MAX(EOM − SC − loan, 0)).
	guardLetter, err := excelize.ColumnNumberToName(2*len(order) + 1)
	if err != nil {
		return nil, err
	}
	guardHeader := fmt.Sprintf("%s%d", guardLetter, projHeaderRow)
	if err := f.SetCellStr(sheet, guardHeader, "bind_guard"); err != nil {
		return nil, err
	}
	if err := f.SetCellStyle(sheet, guardHeader, guardHeader, st.tableHeader); err != nil {
		return nil, err
	}
	guardStyle, err := ps.styleFor("0", false)
	if err != nil {
		return nil, err
	}
	for m := 1; m <= months; m++ {
		cell := fmt.Sprintf("%s%d", guardLetter, projDataStart+m-1)
		formula := fmt.Sprintf(
			"=IF(AND((SpecifiedAmount>=%s*%s)=(SpecifiedAmount>=%s*%s),(%s>=%s)=(%s>=%s),(%s-%s-LoanBalance>=0)=(%s-%s-LoanBalance>=0)),0,1)",
			projCell(p0, "gpt_pct", m), projCell(p0, "av_after_pe", m),
			projCell(p1, "gpt_pct", m), projCell(p1, "av_after_pe", m),
			projCell(p0, "disc_db", m), projCell(p0, "av_after_pe", m),
			projCell(p1, "disc_db", m), projCell(p1, "av_after_pe", m),
			projCell(p0, "eom_av", m), projCell(p0, "surrender_charge", m),
			projCell(p1, "eom_av", m), projCell(p1, "surrender_charge", m),
		)
		if err := f.SetCellFormula(sheet, cell, formula); err != nil {
			return nil, err
		}
		if err := f.SetCellStyle(sheet, cell, cell, guardStyle); err != nil {
			return nil, err
		}
	}

	if err := f.SetPanes(sheet, &excelize.Panes{
		Freeze:      true,
		XSplit:      3,
		YSplit:      projHeaderRow,
		TopLeftCell: fmt.Sprintf("D%d", projDataStart),
		ActivePane:  "bottomRight",
	}); err != nil {
		return nil, err
	}
	if err := protectSignalOnly(f, sheet); err != nil {
		return nil, err
	}
	return &solveProjCols{p0: p0, p1: p1, guard: guardLetter}, nil
}

// resolveTemplate substitutes {token} placeholders for the given row. Tokens
// naming a registry quantity resolve to that quantity's same-row cell; {prev}
// resolves to the current quantity's prior-period cell; {prev:qid} to another
// quantity's prior-period cell (cross-quantity row recurrence). Anything else
// is a template error here (Validate enforces tokens ⊆ Deps, and named inputs
// appear WITHOUT braces in templates).
func resolveTemplate(template string, cols map[string]string, qid string, month int) (string, error) {
	var tokenErr error
	prevRow := func(target string) string {
		if month == 1 {
			tokenErr = fmt.Errorf("prior-row token used in period-1 template %q", template)
			return template
		}
		return projCell(cols, target, month-1)
	}
	out := tokenRe.ReplaceAllStringFunc(template, func(tok string) string {
		name := tok[1 : len(tok)-1]
		if name == prevToken {
			return prevRow(qid)
		}
		if target, ok := strings.CutPrefix(name, prevPrefix); ok {
			if _, known := cols[target]; !known {
				tokenErr = fmt.Errorf("template token {%s}: %q is not a registry quantity", name, target)
				return tok
			}
			return prevRow(target)
		}
		if _, ok := cols[name]; ok {
			return projCell(cols, name, month)
		}
		tokenErr = fmt.Errorf("template token {%s} is not a registry quantity", name)
		return tok
	})
	return out, tokenErr
}
