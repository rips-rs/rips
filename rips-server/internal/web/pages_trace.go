package web

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/catalog"
	"github.com/rips-rs/rips/rips-server/internal/ledger"
)

// ── Calculation trace viewer (Stage 3) ──────────────────────────

// traceData is the common envelope passed to run_trace.html. The
// template branches on `View` to decide which sub-template to render;
// only the fields relevant to that view are populated.
type traceData struct {
	View           string // "index" | "policy" | "month" | "field" | "holding" | "holding_month"
	RunID          string
	PolicyID       string
	HoldingID      string
	BlockID        string
	Month          uint32
	Field          string
	TracedPolicies []string
	TracedBlocks   []string
	TracedHoldings []string

	// Policy / holding view
	Months         []uint32
	RecordCount    int
	MonthSummaries []traceMonthSummary
	Basis          string // "block" (default) or "contract" — Fund Movement Trace basis

	// Month view
	PhaseGroups []tracePhaseGroup

	// Cross-side ribbon — populated on the month view when the run
	// also captured a sibling block trace. `PolicyMonthRibbon` gives
	// the asset aggregates for the block; `HoldingMonthRibbon` gives
	// the liability aggregates.
	PolicyMonthRibbon  []ribbonRow
	HoldingMonthRibbon []ribbonRow

	// Fund strip — per-contract AV walkthrough for the month view.
	// Populated by buildFundStrip; nil when the required trace fields
	// are absent (old trace files without per-contract records).
	FundStrip *traceFundStrip

	// Field view
	Record    *catalog.CalculationRecord
	InputRows []traceInputRow

	// SolvedPremium is set when the trace bundle contains a "solved_premium"
	// record for any month of this policy. Non-nil means PremiumStrategy::
	// SolveToMaturity ran and bisected successfully; the value is the level
	// annual premium the engine solved for (CV >= DB at maturity).
	// Nil means the strategy was not SolveToMaturity, or the planned premium
	// was already set (solver skipped), or the engine has not yet been updated
	// to emit the solved_premium trace record.
	SolvedPremium *float64

	// LapsePreventionCapBindingCount is the number of months in which the
	// lapse-prevention top-up cap was binding (gap > top_up + epsilon).
	// Zero when the feature is off or no binding months occurred.
	LapsePreventionCapBindingCount int

	// LapsePreventionMaxShortfall is the largest single-month shortfall
	// (gap - top_up) across all binding months. Zero when count == 0.
	LapsePreventionMaxShortfall float64
}

// traceFundWalk is one set of fund-flow values — either per-contract
// (undecremented — the charge walk as applied to one surviving contract,
// closes arithmetically) or per-block (decremented — what the pool
// experienced, does NOT close cleanly because the engine uses a
// mid-month inforce for charge flows).
type traceFundWalk struct {
	BomAV            float64
	Premium          float64
	PremiumLoad      float64
	ExpenseCharge    float64
	CoiCharge        float64
	InterestCredited float64
	PreDecAV         float64 // computed: BOM + Premium − Expense − COI + Interest
	EomAV            float64
}

// traceFundStrip wraps both walks plus the reference EOM inforce.
// Month view renders both in stacked strips; landing view picks one
// basis per row based on a query param.
type traceFundStrip struct {
	PerContract traceFundWalk
	Block       traceFundWalk
	EomInforce  float64
}

// buildFundStrip extracts both the per-contract (undecremented) and
// per-block (decremented) walks from one month of the trace bundle.
// Returns nil when any required field is absent so the template can
// skip rendering the strip rather than show zeros.
func buildFundStrip(bundle *catalog.TraceBundle, month uint32) *traceFundStrip {
	if bundle == nil {
		return nil
	}
	resolve := func(field string) (float64, bool) {
		if r := bundle.Resolve(month, field); r != nil {
			return r.Value, true
		}
		return 0, false
	}
	// Mandatory: both per-contract (for the closing walk) and per-block
	// (for the pool walk). If any of these six are missing we can't
	// render a useful strip.
	bomAVBlock, ok1 := resolve("bom_account_value")
	eomAVBlock, ok2 := resolve("eom_account_value")
	premiumPC, ok3 := resolve("premium_per_contract")
	premiumBlk, ok4 := resolve("premium")
	expensePC, ok5 := resolve("expense_charge_per_contract")
	expenseBlk, ok6 := resolve("expense_charges")
	coiPC, ok7 := resolve("coi_charge_per_contract")
	coiBlk, ok8 := resolve("coi_charge")
	interestBlk, ok9 := resolve("interest_credited")
	if !(ok1 && ok2 && ok3 && ok4 && ok5 && ok6 && ok7 && ok8 && ok9) {
		return nil
	}
	loadPC, _ := resolve("premium_load_per_contract") // Phase B; absent in older traces
	loadBlk, _ := resolve("premium_load")
	bomInforce, _ := resolve("bom_inforce")
	eomInforce, _ := resolve("eom_inforce")

	// Per-contract BOM/EOM: bom_account_value and eom_account_value are
	// emitted as per_contract × inforce; divide back out so the closing
	// walk uses a single-contract basis.
	bomAVPC := bomAVBlock
	if bomInforce > 0 {
		bomAVPC = bomAVBlock / bomInforce
	}
	eomAVPC := eomAVBlock
	if eomInforce > 0 {
		eomAVPC = eomAVBlock / eomInforce
	}
	// Per-contract interest: approximate by dividing the block interest
	// by bom_inforce. The engine's exact inforce factor for interest is
	// mid-month (between bom and eom) but the approximation is tight for
	// typical monthly decrements (~1% error).
	interestPC := interestBlk
	if bomInforce > 0 {
		interestPC = interestBlk / bomInforce
	}

	return &traceFundStrip{
		PerContract: traceFundWalk{
			BomAV:            bomAVPC,
			Premium:          premiumPC,
			PremiumLoad:      loadPC,
			ExpenseCharge:    expensePC,
			CoiCharge:        coiPC,
			InterestCredited: interestPC,
			PreDecAV:         bomAVPC + premiumPC - expensePC - coiPC + interestPC,
			EomAV:            eomAVPC,
		},
		Block: traceFundWalk{
			BomAV:            bomAVBlock,
			Premium:          premiumBlk,
			PremiumLoad:      loadBlk,
			ExpenseCharge:    expenseBlk,
			CoiCharge:        coiBlk,
			InterestCredited: interestBlk,
			PreDecAV:         bomAVBlock + premiumBlk - expenseBlk - coiBlk + interestBlk,
			EomAV:            eomAVBlock,
		},
		EomInforce: eomInforce,
	}
}

// ribbonRow is a label/value/formula triple rendered on the cross-
// side context ribbon above the phase groups.
type ribbonRow struct {
	Label string
	Value float64
	Note  string // optional short hint (formula or unit)
}

// traceMonthSummary is a one-line summary per month on the Fund Movement
// Trace landing page. All dollar values are per-contract where available;
// the column order mirrors how an actuary thinks about the AV walk:
// BOM → Premium in → Load/Expense out → COI out → Interest in → EOM.
// Status flags (NLG, 7702) and surrender/death cluster at the right.
type traceMonthSummary struct {
	Month             uint32
	AttainedAgeMonths uint32  // from attained_age_months State leaf (0 when absent in older traces)
	BomAccountValue   float64 // bom_account_value (per contract)
	Premium           float64 // premium_per_contract where available, falls back to premium
	PremiumLoad       float64 // premium_load_per_contract (Phase B; 0 when older trace)
	ExpenseCharge     float64 // expense_charge_per_contract (totals all charges including load)
	CoiCharge         float64 // coi_charge_per_contract
	InterestCredited  float64
	EomAccountValue   float64 // eom_account_value (per surviving contract)
	EomInforce        float64
	SurrenderValue    float64 // surrender_value — already net of surrender charge and loan, i.e. CSV
	DeathBenefit      float64
	NlgActive         bool
	Tax7702Qualifies  bool
	// LapsePreventionTopUp is the additional gross premium applied this month
	// by the lapse-prevention feature. Zero when the feature is off, zero when
	// no top-up was needed, or the capped amount actually applied. Sourced from
	// the "lapse_prevention_top_up" trace record (field emitted by the engine
	// at CyclePhase::Assumption).
	LapsePreventionTopUp float64
}

// tracePhaseGroup bundles a phase name with its records (for month view).
type tracePhaseGroup struct {
	Phase   string
	Records []*catalog.CalculationRecord
}

// traceInputRow is a single row of the "Inputs" table on the field view.
// Link is non-empty only for Calc sources; DangleNote is set when a Calc
// source's target record doesn't exist (should be impossible in practice
// — the Stage 2 round-trip test covers it — but we surface it gracefully).
type traceInputRow struct {
	Ref           catalog.InputRef
	SourceDisplay string
	Link          string
	DangleNote    string
}

// extractSolvedPremium scans the bundle for a "solved_premium" trace record
// (emitted by the engine when PremiumStrategy::SolveToMaturity bisects) and
// returns a pointer to the first non-zero value found. Returns nil when:
//   - bundle is nil
//   - no "solved_premium" record exists (strategy not SolveToMaturity, or
//     the engine has not yet been updated to emit this trace field)
//
// The engine sets the same solved premium on every month of the projection
// (it is a single solve at the start), so reading the first record is correct.
func extractSolvedPremium(bundle *catalog.TraceBundle) *float64 {
	if bundle == nil {
		return nil
	}
	for _, r := range bundle.Records {
		if r.Field == "solved_premium" {
			v := r.Value
			return &v
		}
	}
	return nil
}

// extractCapBindingStats counts the months in which the lapse-prevention cap
// was binding (lapse_prevention_gap > lapse_prevention_top_up + epsilon) and
// computes the maximum shortfall across those months.
//
// The function reads "lapse_prevention_top_up" and "lapse_prevention_gap"
// trace records. The top_up record is always emitted by the engine when the
// feature is enabled. The gap record is emitted when the engine has been
// updated to include it (PR #27+); older trace files have no gap records, in
// which case count == 0 and maxShortfall == 0 are returned gracefully.
//
// Returns (bindingCount, maxShortfall).
func extractCapBindingStats(bundle *catalog.TraceBundle) (int, float64) {
	if bundle == nil {
		return 0, 0
	}
	// Collect per-month top_up and gap values indexed by (month, basis).
	type monthBasis struct {
		month uint32
		basis string
	}
	topUps := make(map[monthBasis]float64)
	gaps := make(map[monthBasis]float64)
	for _, r := range bundle.Records {
		key := monthBasis{month: r.Month, basis: r.Basis}
		switch r.Field {
		case "lapse_prevention_top_up":
			topUps[key] = r.Value
		case "lapse_prevention_gap":
			gaps[key] = r.Value
		}
	}

	// Compare: cap is binding when gap > top_up + epsilon.
	const epsilon = 1e-9
	var count int
	var maxShortfall float64
	for key, gap := range gaps {
		topUp := topUps[key] // zero if absent
		if gap > topUp+epsilon {
			count++
			if shortfall := gap - topUp; shortfall > maxShortfall {
				maxShortfall = shortfall
			}
		}
	}
	return count, maxShortfall
}

// loadPolicyTraceBundle resolves a policy trace from ClickHouse when connected
// and present, falling back to on-disk `{outputDir}/runs/{runID}_trace/policy_{pid}.jsonl`
// produced by `rips-engine replay-trace` (#314). Returns (nil, errNilConn) when
// ClickHouse is nil and no replayed trace exists on disk so unconfigured servers
// still render HTTP 503.
func (p *pageHandlers) loadPolicyTraceBundle(
	ctx context.Context,
	runUUID uuid.UUID,
	runID, pid string,
	months []uint32,
) (*catalog.TraceBundle, error) {
	if p.chClient != nil {
		engineVersion, _ := catalog.LookupEngineVersion(ctx, p.chClient.Conn(), runUUID)
		var (
			bundle *catalog.TraceBundle
			err    error
		)
		if len(months) == 0 {
			bundle, err = resolveTracePolicy(ctx, p.chClient.Conn(), p.dataDir, runID, pid, engineVersion)
		} else {
			bundle, err = resolveTracePolicyMonths(ctx, p.chClient.Conn(), p.dataDir, runID, pid, engineVersion, months)
		}
		if err != nil {
			return nil, err
		}
		if bundle != nil {
			return bundle, nil
		}
	}
	diskBundle, diskErr := catalog.LoadPolicyTraceFromDisk(p.outputDir, runID, pid)
	if diskErr != nil {
		return nil, diskErr
	}
	if diskBundle != nil {
		return diskBundle, nil
	}
	if p.chClient == nil {
		return nil, errNilConn
	}
	return nil, nil
}

func validReplayPolicyID(pid string) bool {
	if pid == "" || len(pid) > 64 || strings.HasPrefix(pid, "-") {
		return false
	}
	for i := 0; i < len(pid); i++ {
		c := pid[i]
		if !((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' || c == '-' || c == '.') {
			return false
		}
	}
	return true
}

// runReplayTrace handles POST /runs/{id}/replay-trace (#314), materializing
// and re-running a single policy via `rips-engine replay-trace` and redirecting
// to `/runs/{id}/policy/{pid}/trace`.
func (p *pageHandlers) runReplayTrace(w http.ResponseWriter, r *http.Request) {
	_, runID, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	if err := r.ParseForm(); err != nil {
		http.Error(w, "Invalid form submission", http.StatusBadRequest)
		return
	}
	pid := strings.TrimSpace(r.FormValue("policy_id"))
	if !validReplayPolicyID(pid) {
		http.Error(w, "Invalid policy_id", http.StatusBadRequest)
		return
	}
	if p.engineBinary == "" {
		http.Error(w, "Engine binary not configured for on-demand trace replay", http.StatusServiceUnavailable)
		return
	}

	ctx, cancel := context.WithTimeout(r.Context(), 120*time.Second)
	defer cancel()
	cmd := exec.CommandContext(
		ctx,
		p.engineBinary,
		"replay-trace",
		"--run-id", runID,
		"--policy-id", pid,
		"--output-dir", p.outputDir,
	)
	out, err := cmd.CombinedOutput()
	if err != nil {
		msg := strings.TrimSpace(string(out))
		slog.Warn("replay-trace failed", "run_id", runID, "policy_id", pid, "error", err, "output", msg)
		status := http.StatusUnprocessableEntity
		lower := strings.ToLower(msg)
		if strings.Contains(lower, "not found") || strings.Contains(lower, "missing replay bundle") {
			status = http.StatusNotFound
		}
		http.Error(w, fmt.Sprintf("trace replay failed: %s", msg), status)
		return
	}

	http.Redirect(w, r, fmt.Sprintf("/runs/%s/policy/%s/trace", runID, url.PathEscape(pid)), http.StatusSeeOther)
}

// runTraceIndex renders GET /runs/{id}/trace — lists policies,
// blocks, and holdings with trace output for the run.
func (p *pageHandlers) runTraceIndex(w http.ResponseWriter, r *http.Request) {
	runUUID, runID, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}

	diskPolicies, _ := catalog.ListReplayedTracedPolicies(p.outputDir, runID)
	if p.chClient == nil && len(diskPolicies) == 0 {
		http.Error(w, "Trace viewer via ClickHouse not available (ClickHouse not connected)",
			http.StatusServiceUnavailable)
		return
	}

	seen := make(map[string]struct{})
	var policyIDs []string
	if p.chClient != nil {
		chPolicies, err := resolveTracedPolicies(r.Context(), p.chClient.Conn(), runUUID)
		if err != nil {
			slog.Error("list traced policies", "run_id", runID, "error", err)
			http.Error(w, "trace query failed", http.StatusInternalServerError)
			return
		}
		for _, pid := range chPolicies {
			if _, dup := seen[pid]; !dup {
				seen[pid] = struct{}{}
				policyIDs = append(policyIDs, pid)
			}
		}
	}
	for _, pid := range diskPolicies {
		if _, dup := seen[pid]; !dup {
			seen[pid] = struct{}{}
			policyIDs = append(policyIDs, pid)
		}
	}
	sort.Strings(policyIDs)

	blockIDs, _ := catalog.ListTracedBlocks(p.outputDir, runID)
	holdingIDs, _ := catalog.ListTracedHoldings(p.outputDir, runID)

	data := traceData{
		View:           "index",
		RunID:          runID,
		TracedPolicies: policyIDs,
		TracedBlocks:   blockIDs,
		TracedHoldings: holdingIDs,
	}
	renderTrace(w, p.errWriter, r, data)
}

// runTracePolicy renders GET /runs/{id}/policy/{pid}/trace — month list.
// Accepts ?basis=block (default) or ?basis=contract to toggle between
// the inforce-weighted block walk and the per-contract undecremented walk.
func (p *pageHandlers) runTracePolicy(w http.ResponseWriter, r *http.Request) {
	runUUID, runID, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	pid := chi.URLParam(r, "pid")

	// Basis toggle: block = inforce-weighted totals (what the pool
	// experienced). contract = per-contract values (undecremented walk
	// that closes arithmetically). Unknown values coerce to block.
	basis := r.URL.Query().Get("basis")
	if basis != "contract" {
		basis = "block"
	}

	bundle, err := p.loadPolicyTraceBundle(r.Context(), runUUID, runID, pid, nil)
	if err == errNilConn {
		http.Error(w, "Trace viewer via ClickHouse not available (ClickHouse not connected)",
			http.StatusServiceUnavailable)
		return
	}
	if err != nil {
		slog.Error("load policy trace", "run_id", runID, "policy_id", pid, "error", err)
		http.Error(w, "trace load failed", http.StatusInternalServerError)
		return
	}
	if bundle == nil {
		http.Error(w, "no trace captured for this policy", http.StatusNotFound)
		return
	}

	months := bundle.Months()
	summaries := make([]traceMonthSummary, 0, len(months))
	resolve := func(m uint32, field string) float64 {
		if r := bundle.Resolve(m, field); r != nil {
			return r.Value
		}
		return 0
	}
	for _, m := range months {
		s := traceMonthSummary{Month: m}
		if r := bundle.Resolve(m, "attained_age_months"); r != nil {
			s.AttainedAgeMonths = uint32(r.Value)
		}
		s.EomInforce = resolve(m, "eom_inforce")
		// surrender_value and death_benefit are per-contract reference
		// values (what one surviving contract could claim / is covered
		// for). They stay per-contract regardless of basis.
		s.SurrenderValue = resolve(m, "surrender_value")
		s.DeathBenefit = resolve(m, "death_benefit")
		if r := bundle.Resolve(m, "nlg_active"); r != nil {
			s.NlgActive = r.Value >= 0.5
		}
		if r := bundle.Resolve(m, "tax_7702_qualifies"); r != nil {
			s.Tax7702Qualifies = r.Value >= 0.5
		}
		// lapse_prevention_top_up is emitted by the engine as a trace leaf
		// at CyclePhase::Assumption when the lapse-prevention feature is
		// enabled. Zero when the feature is off or no top-up was needed.
		s.LapsePreventionTopUp = resolve(m, "lapse_prevention_top_up")

		if basis == "contract" {
			// Per-contract (undecremented) walk. Divide block BOM/EOM AV
			// back out by their respective inforce values (exact — the
			// engine emits them as per_contract × inforce).
			bomBlock := resolve(m, "bom_account_value")
			eomBlock := resolve(m, "eom_account_value")
			bomInf := resolve(m, "bom_inforce")
			if bomInf > 0 {
				s.BomAccountValue = bomBlock / bomInf
			} else {
				s.BomAccountValue = bomBlock
			}
			if s.EomInforce > 0 {
				s.EomAccountValue = eomBlock / s.EomInforce
			} else {
				s.EomAccountValue = eomBlock
			}
			s.Premium = resolve(m, "premium_per_contract")
			s.PremiumLoad = resolve(m, "premium_load_per_contract")
			s.ExpenseCharge = resolve(m, "expense_charge_per_contract")
			s.CoiCharge = resolve(m, "coi_charge_per_contract")
			// Interest has no _per_contract companion; approximate by
			// dividing the block interest by bom_inforce (engine uses a
			// mid-month factor but bom is close for typical decrements).
			interestBlk := resolve(m, "interest_credited")
			if bomInf > 0 {
				s.InterestCredited = interestBlk / bomInf
			} else {
				s.InterestCredited = interestBlk
			}
		} else {
			// Per-block (decremented) walk — inforce-weighted totals.
			s.BomAccountValue = resolve(m, "bom_account_value")
			s.EomAccountValue = resolve(m, "eom_account_value")
			s.Premium = resolve(m, "premium")
			s.PremiumLoad = resolve(m, "premium_load")
			s.ExpenseCharge = resolve(m, "expense_charges")
			s.CoiCharge = resolve(m, "coi_charge")
			s.InterestCredited = resolve(m, "interest_credited")
		}
		summaries = append(summaries, s)
	}

	solvedPremium := extractSolvedPremium(bundle)
	capCount, capShortfall := extractCapBindingStats(bundle)
	data := traceData{
		View:                           "policy",
		RunID:                          runID,
		PolicyID:                       pid,
		Months:                         months,
		RecordCount:                    len(bundle.Records),
		MonthSummaries:                 summaries,
		Basis:                          basis,
		SolvedPremium:                  solvedPremium,
		LapsePreventionCapBindingCount: capCount,
		LapsePreventionMaxShortfall:    capShortfall,
	}
	renderTrace(w, p.errWriter, r, data)
}

// runTraceMonth renders GET /runs/{id}/policy/{pid}/trace/{month}.
func (p *pageHandlers) runTraceMonth(w http.ResponseWriter, r *http.Request) {
	runUUID, runID, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	pid := chi.URLParam(r, "pid")
	monthStr := chi.URLParam(r, "month")
	month, ok := catalog.ParseMonth(monthStr)
	if !ok {
		http.Error(w, "bad month", http.StatusBadRequest)
		return
	}

	bundle, err := p.loadPolicyTraceBundle(r.Context(), runUUID, runID, pid, []uint32{month})
	if err == errNilConn {
		http.Error(w, "Trace viewer via ClickHouse not available (ClickHouse not connected)",
			http.StatusServiceUnavailable)
		return
	}
	if err != nil {
		slog.Error("load policy trace", "run_id", runID, "policy_id", pid, "error", err)
		http.Error(w, "trace load failed", http.StatusInternalServerError)
		return
	}
	if bundle == nil {
		http.Error(w, "no trace captured for this policy", http.StatusNotFound)
		return
	}

	grouped := bundle.RecordsByMonth(month)
	// Phases are ordered roughly in the order their values come into
	// existence during the month, so a reader can scan top-to-bottom
	// and follow the build-up:
	//   1. `State`  — beginning-of-month values carried from prior EOM
	//                 (e.g. `bom_account_value`, `bom_inforce`).
	//   2. Leaf sources (`Inforce`, `Assumption`, `Scenario`) read at
	//      `build_cycle_context` time, before any cycle step runs.
	//   3. The cycle steps in the order the engine executes them.
	//   4. `RecordEom` — end-of-month tally, the natural close of the
	//      monthly story.
	// Unknown phases fall through at the end (sorted alphabetically by
	// the map iteration that follows).
	phaseOrder := []string{
		"State",
		"Inforce",
		"Assumption",
		"Scenario",
		"EnforceTaxLimits",
		"ApplyPremium",
		"EvaluateNlg",
		"DeductExpenses",
		"CalcDeathBenefit",
		"CalcNaar",
		"DeductCoi",
		"CreditInterest",
		"ApplyMortality",
		"MaintainLoan",
		"ProcessWithdrawal",
		"CalcSurrenderValue",
		"Evaluate7702",
		"ApplyLapse",
		"RecordEom",
		"ReserveCompute",
	}
	seen := make(map[string]bool, len(grouped))
	var phaseGroups []tracePhaseGroup
	for _, phase := range phaseOrder {
		if records, ok := grouped[phase]; ok {
			phaseGroups = append(phaseGroups, tracePhaseGroup{Phase: phase, Records: records})
			seen[phase] = true
		}
	}
	// Any phase not in the canonical list gets appended.
	for phase, records := range grouped {
		if !seen[phase] {
			phaseGroups = append(phaseGroups, tracePhaseGroup{Phase: phase, Records: records})
		}
	}

	// Cross-side ribbon: asset-side block aggregates for this
	// month. Driven by `block_map.json` (policy→block) that the
	// engine writes at the end of the run. When the map is missing
	// (no asset-side trace captured) the ribbon is empty and the
	// template section doesn't render.
	blockID, _ := loadPolicyBlockID(p.outputDir, runID, pid)
	var ribbon []ribbonRow
	if blockID != "" {
		ribbon = loadAssetRibbon(p.outputDir, runID, blockID, month)
	}

	data := traceData{
		View:              "month",
		RunID:             runID,
		PolicyID:          pid,
		BlockID:           blockID,
		Month:             month,
		PhaseGroups:       phaseGroups,
		PolicyMonthRibbon: ribbon,
		FundStrip:         buildFundStrip(bundle, month),
	}
	renderTrace(w, p.errWriter, r, data)
}

// loadPolicyBlockID resolves the block containing an audit policy via
// the `block_map.json` written by the engine. Empty string + nil when
// the file is missing (older runs without asset-side trace).
func loadPolicyBlockID(outputDir, runID, policyID string) (string, error) {
	path := filepath.Join(outputDir, "runs", runID+"_trace", "block_map.json")
	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return "", nil
		}
		return "", err
	}
	var m map[string]string
	if err := json.Unmarshal(data, &m); err != nil {
		return "", err
	}
	return m[policyID], nil
}

// loadAssetRibbon pulls the nine Phase-1 asset aggregates for
// `(block, month)` from the block trace JSONL and formats them as a
// ribbon for the policy trace page. Returns nil when the block
// trace doesn't exist or the month isn't present.
func loadAssetRibbon(outputDir, runID, blockID string, month uint32) []ribbonRow {
	records, err := catalog.LoadBlockTrace(outputDir, runID, blockID)
	if err != nil || len(records) == 0 {
		return nil
	}
	// Order matters — same order as emit_block_trace in the engine.
	// All flow figures here are monthly (what actually moved through
	// the portfolio this month). The engine's stored annualized
	// earned_rate is surfaced as a note on the earned_rate record
	// for readers who want the strategy-input number.
	wanted := []struct {
		field string
		label string
	}{
		{"earned_rate", "Earned rate (monthly)"},
		{"earning_base", "Earning base"},
		{"coupon_income_bonds", "Bond coupon income (monthly)"},
		{"coupon_income_mbs", "MBS coupon income (monthly)"},
		{"swap_net_income", "Swap net income (monthly)"},
		{"portfolio_cash", "Portfolio cash"},
		{"portfolio_book_value", "Portfolio book value"},
		{"portfolio_market_value", "Portfolio market value"},
		{"mtm_delta", "MTM delta (vs prior month)"},
	}
	byField := make(map[string]catalog.CalculationRecord)
	for _, r := range records {
		if r.Month == month {
			byField[r.Field] = r
		}
	}
	if len(byField) == 0 {
		return nil
	}
	var out []ribbonRow
	for _, w := range wanted {
		if r, ok := byField[w.field]; ok {
			out = append(out, ribbonRow{Label: w.label, Value: r.Value})
		}
	}
	return out
}

// loadLiabilityRibbon mirrors `loadAssetRibbon` for the block-level
// liability aggregates that decorate the holding trace page.
func loadLiabilityRibbon(outputDir, runID, blockID string, month uint32) []ribbonRow {
	records, err := catalog.LoadBlockTrace(outputDir, runID, blockID)
	if err != nil || len(records) == 0 {
		return nil
	}
	wanted := []struct {
		field string
		label string
	}{
		{"total_premium", "Total premium"},
		{"total_death_claims", "Total death claims"},
		{"total_surrender_benefits", "Total surrender"},
		{"total_maturity_benefits", "Total maturity"},
		{"total_expenses", "Total expenses"},
		{"net_cash_flow", "Net cash flow"},
		{"total_account_value", "Total account value"},
		{"inforce_count", "Policies in-force"},
	}
	byField := make(map[string]catalog.CalculationRecord)
	for _, r := range records {
		if r.Month == month {
			byField[r.Field] = r
		}
	}
	var out []ribbonRow
	for _, w := range wanted {
		if r, ok := byField[w.field]; ok {
			out = append(out, ribbonRow{Label: w.label, Value: r.Value})
		}
	}
	return out
}

// runTraceField renders GET /runs/{id}/policy/{pid}/trace/{month}/field/{field}.
func (p *pageHandlers) runTraceField(w http.ResponseWriter, r *http.Request) {
	runUUID, runID, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	pid := chi.URLParam(r, "pid")
	monthStr := chi.URLParam(r, "month")
	field := chi.URLParam(r, "field")

	month, ok := catalog.ParseMonth(monthStr)
	if !ok {
		http.Error(w, "bad month", http.StatusBadRequest)
		return
	}

	fieldMonths := []uint32{month}
	if month > 1 {
		fieldMonths = []uint32{month - 1, month}
	}
	bundle, err := p.loadPolicyTraceBundle(r.Context(), runUUID, runID, pid, fieldMonths)
	if err == errNilConn {
		http.Error(w, "Trace viewer via ClickHouse not available (ClickHouse not connected)",
			http.StatusServiceUnavailable)
		return
	}
	if err != nil {
		slog.Error("load policy trace", "run_id", runID, "policy_id", pid, "error", err)
		http.Error(w, "trace load failed", http.StatusInternalServerError)
		return
	}
	if bundle == nil {
		http.Error(w, "no trace captured for this policy", http.StatusNotFound)
		return
	}

	record := bundle.Resolve(month, field)
	if record == nil {
		http.Error(w, "no record at that natural key", http.StatusNotFound)
		return
	}

	inputRows := make([]traceInputRow, 0, len(record.Inputs))
	for _, input := range record.Inputs {
		row := traceInputRow{Ref: input}
		switch input.Source.Kind {
		case "calc":
			row.SourceDisplay = fmt.Sprintf("calc → policy %s @ month %d", input.Source.PolicyID, input.Source.Month)
			// Guard against dangling refs defensively. In practice the
			// Stage 2 round-trip test makes this unreachable, but a
			// future refactor could reintroduce the hazard.
			target := bundle.Resolve(input.Source.Month, input.Source.Field)
			if target != nil {
				row.Link = fmt.Sprintf(
					"/runs/%s/policy/%s/trace/%d/field/%s",
					runID, pid, input.Source.Month, input.Source.Field,
				)
			} else {
				row.DangleNote = fmt.Sprintf(
					"target (%d, %s) not in trace file", input.Source.Month, input.Source.Field,
				)
			}
		case "assumption":
			row.SourceDisplay = fmt.Sprintf("assumption: %s / %s", input.Source.Group, input.Source.Key)
		case "inforce":
			row.SourceDisplay = fmt.Sprintf("inforce: %s", input.Source.Field)
		case "scenario":
			row.SourceDisplay = fmt.Sprintf("scenario %s: %s", input.Source.ScenarioID, input.Source.Field)
		case "state":
			row.SourceDisplay = fmt.Sprintf("state: %s (prior month)", input.Source.Field)
		case "literal":
			row.SourceDisplay = "literal"
		default:
			row.SourceDisplay = input.Source.Kind
		}
		inputRows = append(inputRows, row)
	}

	data := traceData{
		View:      "field",
		RunID:     runID,
		PolicyID:  pid,
		Month:     month,
		Field:     field,
		Record:    record,
		InputRows: inputRows,
	}
	renderTrace(w, p.errWriter, r, data)
}

func renderTrace(w http.ResponseWriter, errWriter *ledger.ErrorWriter, r *http.Request, data traceData) {
	renderTemplate(w, errWriter, r, runTraceTmpl, "layout", "run_trace.html", data)
}

// runHoldingTrace renders GET /runs/{id}/holding/{hid}/trace — the
// per-holding landing page, listing the months captured with a
// compact summary row per month (current balance or par, monthly
// coupon income). Mirrors the policy-trace landing page but for
// asset holdings.
func (p *pageHandlers) runHoldingTrace(w http.ResponseWriter, r *http.Request) {
	_, runID, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	hid := chi.URLParam(r, "hid")

	records, err := catalog.LoadHoldingTrace(p.outputDir, runID, hid)
	if err != nil {
		slog.Error("load holding trace", "run_id", runID, "holding_id", hid, "error", err)
		http.Error(w, "trace load failed", http.StatusInternalServerError)
		return
	}
	if len(records) == 0 {
		http.Error(w, "no trace captured for this holding", http.StatusNotFound)
		return
	}

	// Single O(R) pass to group summary metrics by month instead of O(M × R).
	byMonth := make(map[uint32]traceMonthSummary)
	for _, rec := range records {
		s, ok := byMonth[rec.Month]
		if !ok {
			s = traceMonthSummary{Month: rec.Month}
		}
		switch rec.Field {
		case "par_value", "current_balance", "notional":
			s.EomAccountValue = rec.Value
		case "coupon_rate", "fixed_rate":
			// Reuse CoiCharge slot for "primary rate" on the summary.
			s.CoiCharge = rec.Value
		case "monthly_coupon_income", "monthly_net_settlement":
			s.InterestCredited = rec.Value
		}
		byMonth[rec.Month] = s
	}
	months := make([]uint32, 0, len(byMonth))
	for m := range byMonth {
		months = append(months, m)
	}
	sort.Slice(months, func(i, j int) bool { return months[i] < months[j] })

	summaries := make([]traceMonthSummary, 0, len(months))
	for _, m := range months {
		summaries = append(summaries, byMonth[m])
	}

	// Block id for the cross-side ribbon — take it from any record
	// (they all carry it for holding-scoped records).
	var blockID string
	for _, rec := range records {
		if rec.BlockID != nil {
			blockID = *rec.BlockID
			break
		}
	}

	data := traceData{
		View:           "holding",
		RunID:          runID,
		HoldingID:      hid,
		BlockID:        blockID,
		Months:         months,
		RecordCount:    len(records),
		MonthSummaries: summaries,
	}
	renderTrace(w, p.errWriter, r, data)
}

// runHoldingTraceMonth renders GET /runs/{id}/holding/{hid}/trace/{month}.
func (p *pageHandlers) runHoldingTraceMonth(w http.ResponseWriter, r *http.Request) {
	_, runID, ok := parseRunID(chi.URLParam(r, "id"))
	if !ok {
		http.Error(w, "Invalid run id", http.StatusBadRequest)
		return
	}
	hid := chi.URLParam(r, "hid")
	monthStr := chi.URLParam(r, "month")
	month, ok := catalog.ParseMonth(monthStr)
	if !ok {
		http.Error(w, "bad month", http.StatusBadRequest)
		return
	}

	records, err := catalog.LoadHoldingTrace(p.outputDir, runID, hid)
	if err != nil {
		slog.Error("load holding trace", "run_id", runID, "holding_id", hid, "error", err)
		http.Error(w, "trace load failed", http.StatusInternalServerError)
		return
	}
	if len(records) == 0 {
		http.Error(w, "no trace captured for this holding", http.StatusNotFound)
		return
	}

	// Collect records for this month, in emission order, as a single
	// "Holding" phase group. Holdings emit only leaves today so a
	// per-phase split isn't meaningful.
	var rowsForMonth []*catalog.CalculationRecord
	var blockID string
	for i := range records {
		if records[i].Month != month {
			continue
		}
		rowsForMonth = append(rowsForMonth, &records[i])
		if blockID == "" && records[i].BlockID != nil {
			blockID = *records[i].BlockID
		}
	}
	if len(rowsForMonth) == 0 {
		http.Error(w, "no records for that month", http.StatusNotFound)
		return
	}

	phaseGroups := []tracePhaseGroup{{Phase: "Holding", Records: rowsForMonth}}

	var ribbon []ribbonRow
	if blockID != "" {
		ribbon = loadLiabilityRibbon(p.outputDir, runID, blockID, month)
	}

	data := traceData{
		View:               "holding_month",
		RunID:              runID,
		HoldingID:          hid,
		BlockID:            blockID,
		Month:              month,
		PhaseGroups:        phaseGroups,
		HoldingMonthRibbon: ribbon,
	}
	renderTrace(w, p.errWriter, r, data)
}
