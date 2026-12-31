// Package auditworkbook builds a self-contained, offline Excel audit workbook
// that reconstructs a single vanilla GPT-corridor UL policy's monthly
// account-value mechanics cell-by-cell on live formulas, and ties each rendered
// quantity out against the engine's emitted values.
//
// This file is PR-1 of the build: the formula registry — the single source of
// formula truth — plus its dependency-ordering, validation, and coverage checks.
// The ClickHouse readers, the xlsx builder, and the LibreOffice tie-out gate
// arrive in later PRs (see spec/audit-workbook/tasks.md).
//
// Faithfulness model (spec/audit-workbook): each FormulaEntry's template is
// authored by a human reading the RIPS engine, pinned to a source location and a
// commit, and validated empirically by the per-quantity per-period tie-out gate.
// The registry is never auto-generated from engine output or source.
package auditworkbook

import (
	"fmt"
	"regexp"
	"sort"
	"strings"
)

// SourceCommit pins the RIPS commit whose engine source the MVP registry's
// SourceRef line numbers were verified against. Line numbers rot on any
// engine.rs edit; the durable anchors are the function name and CycleStep
// variant in each SourceRef. The tie-out gate (a later PR) is the enforcement
// mechanism — a drifted formula produces a tie-out FAIL regardless of whether
// the line number still resolves.
const SourceCommit = "05dd096"

// FormulaKind classifies how the builder renders a registry quantity.
type FormulaKind string

const (
	// KindPeriod is one formula cell per projection month, laid out as a
	// column on the Projection sheet in dependency order.
	KindPeriod FormulaKind = "period"

	// KindIndex is the irreducibly positional month-counter column (`mo`):
	// the builder writes the 1-based month integer per row rather than
	// substituting a template, since the month number IS the row position.
	// Downstream period formulas reference it like any other {qid}.
	KindIndex FormulaKind = "index"

	// KindScalar is a single workbook-level formula (no per-period row).
	// Reserved for later phases (e.g. a solved input); unused in the MVP.
	KindScalar FormulaKind = "scalar"
)

// tokenRe matches a template placeholder: {qid}, {prev}, or {prev:qid}.
// Named-range inputs (SpecifiedAmount, GuarRate, GPT_Table, CreditedRate, ...) are written
// BARE in templates — Excel resolves defined names natively regardless of cell
// position — and are therefore never tokenized.
var tokenRe = regexp.MustCompile(`\{((?:prev:)?[a-zA-Z_][a-zA-Z0-9_]*)\}`)

// prevToken is the reserved placeholder for the prior period's row of the
// CURRENT quantity. prevPrefix ("prev:qid") references the prior period's row
// of ANOTHER quantity (the cross-quantity row recurrence, e.g. beg_av <- prior
// eom_av). Neither is a dependency: Deps drive intra-period column order, and a
// row recurrence must not force the referenced quantity earlier in the column
// layout (beg_av <- prev eom_av would otherwise be a same-row cycle).
const (
	prevToken  = "prev"
	prevPrefix = "prev:"
)

// FormulaEntry is one registry record: a stable quantity, its Excel formula
// template(s), the dependencies that order it, and the engine source location it
// was authored from.
//
// Template placeholders (the ONLY two):
//   - {qid}  the same-row cell of another registry quantity (resolved to a
//     column letter after topological sort)
//   - {prev} the prior-period row of THIS quantity (row recurrence)
//
// Named ranges (scalars and tables) appear bare in templates and resolve via
// Excel defined names.
type FormulaEntry struct {
	// QID is the stable quantity id. For tie-out quantities (NoTieout=false)
	// it must equal the engine's emitted column name (reconciled in T-013).
	QID string

	// Deps lists the quantities and named-range inputs this entry depends on.
	// Registry-entry deps (qids) drive the topological column order; named-range
	// deps (e.g. "SpecifiedAmount") are documentation and ignored by ordering. {prev} is a
	// row recurrence and is NEVER listed here.
	Deps []string

	// Template is the Excel formula for period 1 (and for every period when
	// PrevTemplate is empty). Empty for KindIndex (builder writes the month int).
	Template string

	// PrevTemplate is the formula for periods t>1 when it differs from Template
	// (the row-recurrence case, e.g. beg_av). Empty means Template is used for
	// all periods.
	PrevTemplate string

	// SourceRef points at the RIPS engine routine the formula was authored from,
	// e.g. "actuarial-math/src/flexible/engine.rs::execute_step CycleStep::CalculateNAAR @1095".
	// Line numbers are as-of SourceCommit; the fn + CycleStep are the durable anchor.
	SourceRef string

	// Format is the Excel number format string for the column.
	Format string

	// Kind selects the rendering strategy. See FormulaKind.
	Kind FormulaKind

	// Tolerance overrides the global tie-out tolerance for this quantity (nil =
	// use the registry global). In the quantity's natural units (dollars).
	Tolerance *float64

	// NoTieout marks a pure formula intermediate with no engine output analogue
	// (e.g. av_after_pe). The coverage check and the tie-out gate skip it.
	NoTieout bool
}

// Registry is the curated catalog of formula entries for one formulation,
// keyed by QID.
type Registry struct {
	// GlobalTolerance is the default per-quantity tie-out tolerance (dollars).
	GlobalTolerance float64

	// Entries is the catalog, keyed by QID.
	Entries map[string]FormulaEntry
}

// templateTokens returns the distinct {qid}/{prev} placeholders referenced by an
// entry's Template and PrevTemplate.
func (e FormulaEntry) templateTokens() []string {
	seen := map[string]bool{}
	var out []string
	for _, src := range []string{e.Template, e.PrevTemplate} {
		for _, m := range tokenRe.FindAllStringSubmatch(src, -1) {
			tok := m[1]
			if !seen[tok] {
				seen[tok] = true
				out = append(out, tok)
			}
		}
	}
	return out
}

// Validate checks structural consistency that the topo-sort and coverage checks
// do not: that every {qid} token a template references is (a) declared in Deps
// and (b) a real registry entry. This catches a template that references
// {av_after_pe} while Deps omits it — a drift that would otherwise surface only
// as a #REF! at LibreOffice recalc, far downstream.
//
// {prev} is exempt (it is a row recurrence, not a dependency). Bare named-range
// inputs are not tokenized and so are not checked here.
func (r *Registry) Validate() error {
	for _, qid := range r.sortedQIDs() {
		e := r.Entries[qid]
		if e.QID != qid {
			return fmt.Errorf("registry entry keyed %q has mismatched QID %q", qid, e.QID)
		}
		deps := map[string]bool{}
		for _, d := range e.Deps {
			deps[d] = true
		}
		for _, tok := range e.templateTokens() {
			if tok == prevToken {
				continue
			}
			if target, ok := strings.CutPrefix(tok, prevPrefix); ok {
				// Prior-row reference to another quantity: must exist, but is
				// deliberately NOT a dep (no same-row DAG edge).
				if _, ok := r.Entries[target]; !ok {
					return fmt.Errorf("entry %q template references {%s}, but %q is not a registry quantity", qid, tok, target)
				}
				continue
			}
			if _, ok := r.Entries[tok]; !ok {
				return fmt.Errorf("entry %q template references {%s}, which is not a registry quantity", qid, tok)
			}
			if !deps[tok] {
				return fmt.Errorf("entry %q template references {%s} but does not list it in Deps", qid, tok)
			}
		}
	}
	return nil
}

// sortedQIDs returns the registry's QIDs in a deterministic (lexical) order.
// Go randomizes map iteration; seeding every traversal from a sorted key list is
// what makes TopoOrder — and therefore the workbook's column layout — reproducible
// run-to-run (NFR-004).
func (r *Registry) sortedQIDs() []string {
	qids := make([]string, 0, len(r.Entries))
	for qid := range r.Entries {
		qids = append(qids, qid)
	}
	sort.Strings(qids)
	return qids
}

// TopoOrder returns the QIDs in dependency order (every dependency precedes its
// dependents), which the builder uses to assign column positions so that every
// formula reference resolves to an already-laid-out cell.
//
// Only registry-entry deps (qids) order the graph; named-range deps are ignored.
// {prev} row recurrences are not deps and so never create a cycle. A genuine
// cycle is a hard error naming a member.
func (r *Registry) TopoOrder() ([]string, error) {
	const (
		white = 0 // unvisited
		gray  = 1 // on the current DFS stack
		black = 2 // finished
	)
	color := make(map[string]int, len(r.Entries))
	order := make([]string, 0, len(r.Entries))

	var visit func(qid string) error
	visit = func(qid string) error {
		switch color[qid] {
		case gray:
			return fmt.Errorf("dependency cycle through quantity %q", qid)
		case black:
			return nil
		}
		color[qid] = gray
		// Deterministic: walk this entry's deps in sorted order.
		deps := append([]string(nil), r.Entries[qid].Deps...)
		sort.Strings(deps)
		for _, dep := range deps {
			if _, ok := r.Entries[dep]; !ok {
				continue // named-range input, not a quantity — does not order
			}
			if err := visit(dep); err != nil {
				return err
			}
		}
		color[qid] = black
		order = append(order, qid)
		return nil
	}

	for _, qid := range r.sortedQIDs() {
		if err := visit(qid); err != nil {
			return nil, err
		}
	}
	return order, nil
}

// MissingCoverage returns the tie-out quantities (KindPeriod, NoTieout=false)
// that have no corresponding column in the engine output. A non-empty result is
// a hard build failure: the registry declares a quantity it intends to tie out,
// but the engine emits nothing to tie it out against.
//
// emittedQIDs is the set of column names the engine produced for the policy
// (from policy_monthly_period and policy_calculation_trace). The result is
// sorted for deterministic reporting.
func (r *Registry) MissingCoverage(emittedQIDs map[string]bool) []string {
	var missing []string
	for _, qid := range r.sortedQIDs() {
		e := r.Entries[qid]
		if e.Kind != KindPeriod || e.NoTieout {
			continue
		}
		if !emittedQIDs[qid] {
			missing = append(missing, qid)
		}
	}
	return missing
}
