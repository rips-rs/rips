package auditworkbook

// reserve_test.go — workbook-reserve-validation PR-2 unit tests
// (T-220..T-223 structural pins): sheet order, guaranteed renames,
// commutation formula spot checks, valuation-premium block, reserve
// demonstration rows, defined names, README recipe, terminology. Engine-true
// values are exercised by the ClickHouse-gated integration tests.

import (
	"fmt"
	"math"
	"strings"
	"testing"

	"github.com/BurntSushi/toml"

	"github.com/xuri/excelize/v2"
)

// loadGoldenReserve builds a WorkbookConfig + ReserveInputs from the repo's
// golden reserve run config with fabricated engine values.
func loadGoldenReserve(t *testing.T) *WorkbookConfig {
	t.Helper()
	dataDir, _ := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, dataDir+"/sample_runs/golden_reserve_run.json")
	if err != nil {
		t.Fatalf("LoadWorkbookConfig(golden_reserve_run): %v", err)
	}
	ri, err := LoadReserveInputs(dataDir, cfg, "statutory_no_deficiency")
	if err != nil {
		t.Fatalf("LoadReserveInputs: %v", err)
	}
	ri.EngineAlpha = 1070.3622
	ri.EngineBeta = 292.6339
	ri.EngineExpAllowance = 1863.6190
	// statutory_no_deficiency (ul_crvm_no_deficiency) month-24 values: unity
	// r, Zero + CSV floors (run d4ca28b5).
	ri.EngineComponents = map[string]float64{
		"prospective_reserve": 3850.4959, "adequacy_ratio": 1,
		"crvm_reserve": 3850.4959, "floor_0": 0, "floor_1": 4263.6497,
		"nsl": 4263.6497,
	}
	cfg.Reserve = ri

	// VM-20 leg (PR-4; re-pinned in #300 / WS-7) — month-24 components
	// under projection_basis = "current" + NgeCrediting(0.0150) +
	// MultiTenorRollover + Vm20Treasury105 (per-policy NSL fixture; GPVAD
	// mode is exercised in TestVm20SheetBlockGpvadMode).
	vm20, err := LoadVm20Inputs(dataDir, cfg, "vm20_dr", "vm20_sr", "vm20_reported")
	if err != nil {
		t.Fatalf("LoadVm20Inputs: %v", err)
	}
	vm20.DrComponents = map[string]float64{
		"prospective_reserve": 5430.9997, "floor_0": 0,
		"floor_1": 4263.6497, "floor_2": 2130.6941, "nsl": 5430.9997,
		"expense_inflation_0": 1, "expense_inflation_1": 1, "expense_inflation_2": 1.0015583333,
	}
	vm20.SrComponents = map[string]float64{
		"nsl": 5399.2930, "cte_level": 0.7, "cte_worst_n_count": 5,
		"scenario_0_nsl": 4718.7127, "scenario_1_nsl": 4974.5231,
		"scenario_2_nsl": 4613.8202, "scenario_3_nsl": 5031.4460,
		"scenario_4_nsl": 5176.7109, "scenario_5_nsl": 5334.4703,
		"scenario_6_nsl": 5483.3323, "scenario_7_nsl": 5017.0694,
		"scenario_8_nsl": 5200.3748, "scenario_9_nsl": 4774.5606,
		"scenario_10_nsl": 5002.5852, "scenario_11_nsl": 5548.2379,
		"scenario_12_nsl": 5192.3969, "scenario_13_nsl": 4972.6712,
		"scenario_14_nsl": 5430.0499, "scenario_15_nsl": 4601.2930,
	}
	vm20.ReportedComponents = map[string]float64{
		"reported_npr": 2130.6941, "reported_dr": 4847.8325,
		"reported_sr": 5399.2930, "selected": 5399.2930,
	}
	ri.Vm20 = vm20

	// ul-model-reg-gmf leg (PR-3) — GOLDEN.md PR-2 month-24 pins (run
	// b79ac895). GMP at RAW f64; deficiency_addition deliberately absent —
	// DEC-305: the gate is CLOSED (GMP 381.80/mo ≥ Beta 292.63/mo).
	mr, err := LoadModelRegInputs(dataDir, cfg, "statutory_model_reg", "statutory_no_deficiency")
	if err != nil {
		t.Fatalf("LoadModelRegInputs: %v", err)
	}
	mr.GmpModal = 381.7995811724965
	// xxx-axxx (REQ-420): the alt-min chain rows are emitted on every
	// Gmp-gate basis since the re-pin (GOLDEN.md byte-identity section,
	// run 4994edc2) — the CLOSED golden carries them too (GMP_alt ≡ GMP
	// on table-COI products; the gate formula must still tie 0 because
	// GMP/12 ≥ Beta even though alt CRVM 4,672.58 > basic 3,644.12).
	mr.AltMinGmpModal = 381.7995811724965
	mr.Components = map[string]float64{
		"guaranteed_maturity_premium_modal":      381.7995811724965,
		"guaranteed_maturity_premium_annualized": 4581.594974069958,
		"guaranteed_maturity_fund":               4896.866280427121,
		"adequacy_ratio":                         0.9464015475542208,
		"prospective_reserve":                    3850.4959,
		"crvm_reserve":                           3644.115287191835,
		"alpha":                                  1070.3622,
		"beta":                                   292.6339,
		"expense_allowance":                      1863.6190,
		"alt_min_gmp_modal":                      381.7995811724965,
		"alt_min_gmp_annualized":                 4581.594974069958,
		"alt_min_guaranteed_maturity_fund":       4896.866280427121,
		"alt_min_adequacy_ratio":                 0.9464015475542208,
		"alt_min_prospective_reserve":            4937.205580496346,
		"alt_min_crvm_reserve":                   4672.579001975077,
		"floor_0":                                0,
		"floor_1":                                4263.6497,
		"floor_2":                                2.5989,
		"nsl":                                    4263.6497,
	}
	ri.ModelReg = mr
	return cfg
}

func buildTestReserveWorkbook(t *testing.T) (*WorkbookConfig, *excelize.File) {
	t.Helper()
	return buildTestReserveWorkbookWith(t, nil)
}

// buildTestReserveWorkbookWith lets a test adjust the golden fixture (e.g.
// the engine components) before the workbook is built.
func buildTestReserveWorkbookWith(t *testing.T, mutate func(*WorkbookConfig)) (*WorkbookConfig, *excelize.File) {
	t.Helper()
	cfg := loadGoldenReserve(t)
	if mutate != nil {
		mutate(cfg)
	}
	periods := make([]PeriodRow, cfg.ProjectionMonths)
	traces := TraceFields{
		"net_amount_at_risk": make(map[uint32]float64, cfg.ProjectionMonths),
		"surrender_charge":   make(map[uint32]float64, cfg.ProjectionMonths),
	}
	for m := 1; m <= cfg.ProjectionMonths; m++ {
		periods[m-1] = PeriodRow{Month: uint32(m), BomInforce: 1, EomInforce: 1,
			Premium: 300, DeathBenefit: cfg.SpecifiedAmount}
		traces["net_amount_at_risk"][uint32(m)] = 100_000
		traces["surrender_charge"][uint32(m)] = 10
	}
	f, err := BuildWorkbook(MVPRegistry(), cfg, periods, traces, testProvenance())
	if err != nil {
		t.Fatalf("BuildWorkbook (reserve): %v", err)
	}
	return cfg, f
}

func testProvenance() Provenance {
	p := Provenance{PolicyID: "1", Commit: "reserve-unit"}
	return p
}

// LoadReserveInputs reads the repo sources faithfully: statutory discount,
// adjusted mortality, guaranteed elements, at-issue constants.
func TestLoadReserveInputsGoldenValues(t *testing.T) {
	cfg := loadGoldenReserve(t)
	ri := cfg.Reserve
	if ri.DiscountRate != 0.0425 {
		t.Errorf("DiscountRate = %v, want 0.0425 (bundle [discount].rate)", ri.DiscountRate)
	}
	if ri.IpcAdj != 1.0 {
		t.Errorf("IpcAdj = %v, want 1.0 (MortalityTiming::EndOfMonth)", ri.IpcAdj)
	}
	if ri.TargetPremium != cfg.SpecifiedAmount/100 {
		t.Errorf("TargetPremium = %v, want face/100 = %v", ri.TargetPremium, cfg.SpecifiedAmount/100)
	}
	if ri.SeedPremium != cfg.AnnualPremium || ri.SeedPremium != 3600 {
		t.Errorf("SeedPremium = %v, want the gross annual premium 3600", ri.SeedPremium)
	}
	if ri.GuarPremiumLoadPct != 0.06 {
		t.Errorf("GuarPremiumLoadPct = %v, want the guaranteed 0.06", ri.GuarPremiumLoadPct)
	}
	if len(ri.GuarUnitLoadSchedule) != 5 || ri.GuarUnitLoadSchedule[0] != 0.60 {
		t.Errorf("GuarUnitLoadSchedule = %v, want the guaranteed [0.60 … 0.40]", ri.GuarUnitLoadSchedule)
	}
	// Adjusted mortality: q(year 1) = base × 0.92 × 1.05 + 0.002; spans the
	// maturity horizon with the omega clamp beyond coverage.
	if len(ri.MortTable) != cfg.MaturityAge-cfg.IssueAge {
		t.Errorf("MortTable spans %d years, want %d", len(ri.MortTable), cfg.MaturityAge-cfg.IssueAge)
	}
	if y1 := ri.MortTable[0].Rate; y1 <= 0.002 || y1 >= 0.02 {
		t.Errorf("adjusted q(y1) = %v — implausible for issue age 45", y1)
	}
	if ri.MethodName != "ul_crvm_no_deficiency" {
		t.Errorf("MethodName = %q, want ul_crvm_no_deficiency", ri.MethodName)
	}
	// The alt-min overlay + tabular floor, resolved from the Model Reg
	// recipe (its deficiency binding and floor stack).
	mr := ri.ModelReg
	if mr.AltMinDiscountRate != 0.035 {
		t.Errorf("AltMinDiscountRate = %v, want the alt-min bundle's 0.035", mr.AltMinDiscountRate)
	}
	if mr.TabularFactor != 0.04167 {
		t.Errorf("TabularFactor = %v, want the recipe's 0.04167", mr.TabularFactor)
	}
	if len(mr.AltMinMortTable) != len(ri.MortTable) {
		t.Errorf("AltMinMortTable spans %d years, want %d", len(mr.AltMinMortTable), len(ri.MortTable))
	}
	// The ×1.50 uplift with the engine's lookup clamp (base_table.rs @181):
	// alt q(y1) = base × 1.50 > stat base × 0.966, and the clamp caps at 1.0
	// well before omega (base q > 2/3 at high attained ages).
	if a1, s1 := mr.AltMinMortTable[0].Rate, ri.MortTable[0].Rate; a1 <= s1-0.002 || a1 > 1.0 {
		t.Errorf("alt-min q(y1) = %v vs statutory %v — uplift missing or unclamped", a1, s1)
	}
	sawClampBeforeOmega := false
	for i, r := range mr.AltMinMortTable {
		if r.Rate == 1.0 && i < len(mr.AltMinMortTable)-1 && ri.MortTable[i].Rate < 1.0 {
			sawClampBeforeOmega = true
			break
		}
	}
	if !sawClampBeforeOmega {
		t.Error("alt-min table never hits the 1.0 clamp before the statutory table — the ×1.50 uplift should")
	}
}

func TestReserveSheetOrderAndNames(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	got := f.GetSheetList()
	want := []string{SheetReadme, SheetAssumptions, SheetProjection, SheetTieOut,
		SheetReserveDemo, SheetCommutation, SheetGuarProjection,
		SheetVm20Projection, SheetVm20, SheetNprCommutation,
		SheetGmpProjection, SheetGmpCommutation,
		SheetAltMinGmpProjection, SheetAltMinGmpCommutation}
	if len(got) != len(want) {
		t.Fatalf("sheets = %v, want %v", got, want)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("sheet %d = %q, want %q", i, got[i], want[i])
		}
	}
	names := map[string]bool{}
	for _, dn := range f.GetDefinedName() {
		names[dn.Name] = true
	}
	for _, want := range []string{
		"ValuationMonth", "StatDiscount", "IpcAdj", "TargetPremium", "GuarSeedPremium",
		"GuarPremiumLoadPct", "StatMort_Table", "GuarUnitLoad_Sched",
		"CrvmDm", "CrvmPvDbTotal", "CrvmAlpha", "CrvmPvDbY2", "CrvmAnn19",
		"CrvmExpAllow", "CrvmAnnuityY2", "CrvmBetaClosed", "CrvmBetaInput",
		"CrvmInvariantResidual", "BetaSolveResidual",
		"ReserveProspective", "ReserveCrvm", "ReserveNsl", "ReserveGate",
		// xxx-axxx (T-431): the live alt-min GMP chain + guaranteed COI.
		"AltMinGmpModal", "AltMinGmpAnnualized", "AltGmpTrackGmfAtV",
		"AltGmpSolveResidual", "AltGmpProspective", "AltGmpInvariantResidual",
		"ModelRegGmfAlt", "AltMinGmpCrvm", "GuarCOI_Table",
		// The Model Reg chain's alt-min overlay + tabular floor inputs.
		"AltMinDiscount", "TabularFactor", "AltMort_Table",
		"Vm20SeedAV",
		// PR-4 (T-231..T-233): VM-20 leg.
		"NprDiscount", "VM20Mort_Table", "VM20Lapse_Table",
		"NaerGrossYield", "NaerDefaultCharge", "NaerExpenseCharge", "CteLevel",
		"Vm20NgeSpread", "Vm20CreditedRate",
		"NprDm", "NprBetaClosed", "NprExpAllow", "NprInvariantResidual", "NprProspective",
		"DrProspective", "Naer", "Vm20Npr", "Vm20Dr", "Vm20DrNsl",
		"Vm20WorstN", "Vm20Sr", "Vm20Reported", "Vm20Gate",
	} {
		if !names[want] {
			t.Errorf("defined name %q missing", want)
		}
	}
}

// The guaranteed at-issue set uses the remapped defined names — the
// registry's current-basis names must not leak onto the Guar-Projection
// sheet.
func TestGuarProjectionRenames(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	order, _ := MVPRegistry().TopoOrder()
	cols := map[string]string{}
	for i, qid := range order {
		letter, _ := excelize.ColumnNumberToName(i + 1)
		cols[qid] = letter
	}
	checks := map[string][2]string{
		"premium":      {"TargetPremium/PremiumMode", "AnnualPremium"},
		"beg_av":       {"GuarSeedPremium", "InitialAV"},
		"premium_load": {"GuarPremiumLoadPct", "PremiumLoadPct"},
		"unit_load":    {"GuarUnitLoad_Sched", "UnitLoad_Sched"},
		"interest":     {"GuarRate", "CreditedRate"},
	}
	for qid, want := range checks {
		formula, err := f.GetCellFormula(SheetGuarProjection, projCell(cols, qid, 1))
		if err != nil {
			t.Fatal(err)
		}
		if !strings.Contains(formula, want[0]) {
			t.Errorf("%s formula %q missing guaranteed name %q", qid, formula, want[0])
		}
		// Strip the guaranteed name first — several old names are substrings
		// of their Guar-prefixed replacements.
		if strings.Contains(strings.ReplaceAll(formula, want[0], ""), want[1]) {
			t.Errorf("%s formula %q leaks current-basis name %q", qid, formula, want[1])
		}
	}
}

// Commutation formula spot checks against design §2.2.
func TestCommutationFormulaSpotChecks(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	get := func(col string, tIdx int) string {
		formula, err := f.GetCellFormula(SheetCommutation, commCell(col, tIdx))
		if err != nil {
			t.Fatal(err)
		}
		return formula
	}
	if got := strings.TrimPrefix(get("l", 0), "="); got != "1" {
		t.Errorf("l[0] = %q, want the radix literal 1", got)
	}
	if got := get("l", 5); !strings.Contains(got, commCell("l", 4)) || !strings.Contains(got, commCell("q_m", 4)) {
		t.Errorf("l[5] = %q, want the survivorship recurrence on l[4], q_m[4]", got)
	}
	if got := get("cx", 12); !strings.Contains(got, "IpcAdj") {
		t.Errorf("Cx[12] = %q missing IpcAdj", got)
	}
	if got := get("q_m", 3); !strings.Contains(got, "^(1/12)") {
		t.Errorf("q_m[3] = %q, want the constant-force conversion", got)
	}
	// Reverse-cumulative: row t references row t+1 (a downward dependency —
	// legal, non-circular).
	if got := get("revcxdb", 10); !strings.Contains(got, commCell("revcxdb", 11)) {
		t.Errorf("revCxDB[10] = %q, want the downward recurrence", got)
	}
	// DB column links the Guar-Projection sheet.
	if got := get("db", 0); !strings.Contains(got, SheetGuarProjection) {
		t.Errorf("DB[0] = %q, want a Guar-Projection reference", got)
	}
}

// The basic chain's rows carry the engine's v<12 / v≥12 Beta branch, unity
// adequacy, the floor's own SC lookup (dispatch @758: year ⌊v/12⌋+1 on the
// EOM AV) and the NSL over CRVM and both floors.
func TestReserveDemoFormulas(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	pvBeta, err := f.GetCellFormula(SheetReserveDemo, "B5")
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"IF(ValuationMonth<12", "CrvmBetaInput"} {
		if !strings.Contains(pvBeta, want) {
			t.Errorf("pv_future_beta %q missing %q", pvBeta, want)
		}
	}
	if r, _ := f.GetCellFormula(SheetReserveDemo, "B8"); r != "=1" {
		t.Errorf("basic-chain r = %q, want =1 (ul_crvm_no_deficiency: unity adequacy)", r)
	}
	csv, _ := f.GetCellFormula(SheetReserveDemo, "B11")
	if !strings.Contains(csv, "INT(ValuationMonth/12)+1") || !strings.Contains(csv, "SC_Sched") {
		t.Errorf("CSV floor %q must use the floor's own year lookup (dispatch @758)", csv)
	}
	nsl, _ := f.GetCellFormula(SheetReserveDemo, "B12")
	if !strings.Contains(nsl, "MAX(B9,B10,B11") {
		t.Errorf("NSL %q must be the max over CRVM and both floors", nsl)
	}
}

// The VM-20 reprojection carries the actual policy month and the DR walk's
// BOM break (the engine's inforce floor, 1e-12).
func TestVm20ProjectionFormulas(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	// mo carries the ACTUAL policy month.
	mo, err := f.GetCellFormula(SheetVm20Projection, "A5")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(mo, "ValuationMonth+1") {
		t.Errorf("mo[1] = %q, want ValuationMonth+1", mo)
	}
	order, _ := MVPRegistry().TopoOrder()
	liveCol, _ := excelize.ColumnNumberToName(len(order) + 8)
	live, _ := f.GetCellFormula(SheetVm20Projection, liveCol+"6")
	for _, want := range []string{">=1E-12", "(MaturityAge-IssueAge)*12", liveCol + "5=0"} {
		if !strings.Contains(live, want) {
			t.Errorf("DR live flag %q missing %q (the engine's BOM break: inforce ≥ 1e-12)", live, want)
		}
	}
	// Seed = the outer EOM AV at the valuation month.
	seed, sheetOK := "", false
	for _, dn := range f.GetDefinedName() {
		if dn.Name == "Vm20SeedAV" {
			seed = dn.RefersTo
			sheetOK = strings.Contains(dn.RefersTo, SheetVm20Projection)
		}
	}
	if !sheetOK {
		t.Errorf("Vm20SeedAV refers to %q, want a VM20-Projection cell", seed)
	}
}

// VM-20 inputs read faithfully from the recipe library + prescribed bundle
// (PR-4, T-231/T-232).
func TestLoadVm20InputsGoldenValues(t *testing.T) {
	cfg := loadGoldenReserve(t)
	v := cfg.Reserve.Vm20
	if v.PrescribedDiscountRate != 0.0425 {
		t.Errorf("PrescribedDiscountRate = %v, want the vm20 bundle's 0.0425", v.PrescribedDiscountRate)
	}
	if naer := v.NaerGrossYield - v.NaerDefaultCharge - v.NaerExpenseCharge; naer < 0.04249 || naer > 0.04251 {
		t.Errorf("NAER components %v/%v/%v — want 0.045 − 0.0010 − 0.0015 = 0.0425",
			v.NaerGrossYield, v.NaerDefaultCharge, v.NaerExpenseCharge)
	}
	if v.ProjectionBasis != "current" || v.NaerStrategy != "multi_tenor_rollover" {
		t.Errorf("ProjectionBasis %q / NaerStrategy %q, want current / multi_tenor_rollover", v.ProjectionBasis, v.NaerStrategy)
	}
	if v.NgeTargetSpread == nil || math.Abs(*v.NgeTargetSpread-0.015) > 1e-9 {
		t.Errorf("NgeTargetSpread = %v, want 0.015", v.NgeTargetSpread)
	}
	if v.CteLevel != 0.7 {
		t.Errorf("CteLevel = %v, want the SR recipe's 0.7", v.CteLevel)
	}
	if got := len(v.ScenarioNsls()); got != 16 {
		t.Errorf("ScenarioNsls = %d entries, want 16", got)
	}
	// The vm20 mortality has NO policy-year offsets (unlike the statutory
	// bundle): q(y1) = base × 0.966 < the statutory y1 (base×0.966+0.002).
	if len(v.PrescribedMortTable) != cfg.MaturityAge-cfg.IssueAge {
		t.Errorf("PrescribedMortTable spans %d years, want %d", len(v.PrescribedMortTable), cfg.MaturityAge-cfg.IssueAge)
	}
	if v.PrescribedMortTable[0].Rate >= cfg.Reserve.MortTable[0].Rate {
		t.Errorf("vm20 q(y1) = %v ≥ statutory %v — the year-1 offset should separate them",
			v.PrescribedMortTable[0].Rate, cfg.Reserve.MortTable[0].Rate)
	}
	// Bundle-adjusted lapse (the §9 ×0.85 margin is PREBAKED engine-side
	// since the PR-4 follow-up fix): lapse_base(45, y1) = 132.5 per-1000
	// × 0.85 = 0.1126250.
	if l1 := v.LapseTable[0].Rate; l1 < 0.1126249 || l1 > 0.1126251 {
		t.Errorf("lapse(y1) = %v, want 0.1325 × 0.85 = 0.112625 (§9 margin prebaked)", l1)
	}
	// The vm20 bundle's maintenance category × the §9 1.05 margin; the
	// acquisition category's at_issue never books on a reprojection.
	want := Vm20Expense{PerPolicy: 94.5, PerDeath: 472.5, PerSurrender: 78.75, PctPaidPremium: 0.021}
	got := v.Expense
	for _, c := range []struct {
		name      string
		got, want float64
	}{
		{"PerPolicy", got.PerPolicy, want.PerPolicy},
		{"PerDeath", got.PerDeath, want.PerDeath},
		{"PerSurrender", got.PerSurrender, want.PerSurrender},
		{"PctPaidPremium", got.PctPaidPremium, want.PctPaidPremium},
	} {
		if math.Abs(c.got-c.want) > 1e-9 {
			t.Errorf("Expense.%s = %v, want %v", c.name, c.got, c.want)
		}
	}
}

// Reserves honour no-lapse guarantees: the golden policy carries the basic
// guarantee, and the vm20 DR recipe pays keep_in_force, so the reprojection
// pays the product table's Minimum Monthly Premium (0.78 per $1,000 at issue
// age 45, male NS) through month 60 and the cash-value solve after it.
func TestVm20KeepInForceInputsAndFormulas(t *testing.T) {
	cfg := loadGoldenReserve(t)
	v := cfg.Reserve.Vm20
	if !v.KeepInForce || v.BasicNlgMonths != 60 {
		t.Fatalf("KeepInForce %v / BasicNlgMonths %d, want true / 60", v.KeepInForce, v.BasicNlgMonths)
	}
	if want := 0.78 * cfg.SpecifiedAmount / 1000; math.Abs(v.MinimumMonthlyPremium-want) > 1e-9 {
		t.Errorf("MinimumMonthlyPremium = %v, want %v", v.MinimumMonthlyPremium, want)
	}
	_, f := buildTestReserveWorkbook(t)
	order, _ := MVPRegistry().TopoOrder()
	cols := map[string]string{}
	for i, q := range order {
		c, _ := excelize.ColumnNumberToName(i + 1)
		cols[q] = c
	}
	prem1, _ := f.GetCellFormula(SheetVm20Projection, projCell(cols, "premium", 1))
	for _, want := range []string{"<=BasicNlgMonths,MinimumMonthlyPremium", SheetProjection, "PremiumLoadPct", "Vm20CreditedRate", "+0.01"} {
		if !strings.Contains(prem1, want) {
			t.Errorf("premium[1] = %q missing %q", prem1, want)
		}
	}
	// Later months take the start-of-month DB from the prior row.
	prem2, _ := f.GetCellFormula(SheetVm20Projection, projCell(cols, "premium", 2))
	if !strings.Contains(prem2, projCell(cols, "death_benefit", 1)) {
		t.Errorf("premium[2] = %q, want the prior row's death benefit", prem2)
	}
	// A negative opening AV no longer breaks the path.
	liveCol, _ := excelize.ColumnNumberToName(len(order) + 8)
	if live, _ := f.GetCellFormula(SheetVm20Projection, liveCol+"6"); strings.Contains(live, ">=0),1,0)") {
		t.Errorf("DR live flag %q still breaks on a negative AV under keep-in-force", live)
	}
}

// TestVm20ExpenseRefusesWhatTheWalkDoesNotTranscribe: an expense the DR walk
// cannot book is an error, never a silently missing cost.
func TestVm20ExpenseRefusesWhatTheWalkDoesNotTranscribe(t *testing.T) {
	for name, body := range map[string]string{
		"dollar column that does not inflate": `
[inflation]
mode = "Scenario"
[[expenses.categories]]
name = "maintenance"
[[expenses.categories.durations]]
from = 1
per_policy = 90.0`,
		"column the walk does not book": `
[inflation]
mode = "Scenario"
[[expenses.categories]]
name = "maintenance"
[[expenses.categories.durations]]
from = 1
per_maturity = 10.0`,
		"inflating dollars without Scenario factors": `
[inflation]
mode = "Flat"
[[expenses.categories]]
name = "maintenance"
[expenses.categories.columns.per_policy]
inflate = true
[[expenses.categories.durations]]
from = 1
per_policy = 90.0`,
		"more than one duration row": `
[inflation]
mode = "Scenario"
[[expenses.categories]]
name = "maintenance"
[[expenses.categories.durations]]
from = 1
pct_paid_premium = 0.02
[[expenses.categories.durations]]
from = 2
pct_paid_premium = 0.01`,
	} {
		var b reserveBundleFile
		if _, err := toml.Decode(body, &b); err != nil {
			t.Fatalf("%s: decode: %v", name, err)
		}
		if _, err := vm20Expense("test.toml", &b); err == nil {
			t.Errorf("%s: vm20Expense accepted it", name)
		}
	}
}

// The VM20 sheet carries the CFM walk anchor, the CTE calculator, and the
// reported max (PR-4, T-231/T-233).
func TestVm20SheetFormulas(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	naer, err := f.GetCellFormula(SheetVm20, "B5")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(naer, "NaerGrossYield-NaerDefaultCharge-NaerExpenseCharge") {
		t.Errorf("NAER %q must be the recipe's gross − default − expense", naer)
	}
	cte, _ := f.GetCellFormula(SheetVm20, "B15")
	if !strings.Contains(cte, "AVERAGEIF") || !strings.Contains(cte, "Vm20WorstN") {
		t.Errorf("CTE %q must average the worst-N via the rank helper", cte)
	}
	reported, _ := f.GetCellFormula(SheetVm20, "B20")
	if !strings.Contains(reported, "MAX(B17,B18,B19)") {
		t.Errorf("reported %q must be max(NPR, DR, SR)", reported)
	}
	// The DR walk's flows live on the VM20-Projection sheet: surrender
	// benefits use the BOM AV + the registry's own (BOM-based) surrender
	// charge; premium and death claims scale by inforce AFTER lapse.
	order, _ := MVPRegistry().TopoOrder()
	sbCol, _ := excelize.ColumnNumberToName(len(order) + 9)
	dcCol, _ := excelize.ColumnNumberToName(len(order) + 11)
	sb, _ := f.GetCellFormula(SheetVm20Projection, sbCol+"5")
	if !strings.Contains(sb, "MAX(") {
		t.Errorf("surrender benefit %q must floor the BOM SV at zero (ApplyLapse @1194)", sb)
	}
	dc, _ := f.GetCellFormula(SheetVm20Projection, dcCol+"5")
	if !strings.Contains(dc, "(1-") {
		t.Errorf("death claims %q must scale by inforce AFTER lapse (cycle order)", dc)
	}
	// NPR twin: E = 0.
	e, _ := f.GetCellFormula(SheetNprCommutation, "Q10")
	if e != "0" && e != "=0" {
		t.Errorf("NPR expense allowance = %q, want 0 (npr.rs @90)", e)
	}
}

// recipe-path-gpvad PR-3: when the engine emitted scenario reserves the VM20
// sheet feeds its live CTE from them and ties the SR and reported rows to
// the block components; without them it keeps the per-policy NSL mode.
func TestVm20SheetBlockGpvadMode(t *testing.T) {
	_, f := buildTestReserveWorkbookWith(t, func(cfg *WorkbookConfig) {
		v := cfg.Reserve.Vm20
		for i := 0; i < 16; i++ {
			v.SrComponents[fmt.Sprintf("scenario_%d_reserve", i)] = 100.0 + float64(i)
		}
		v.SrComponents["block_starting_assets"] = 5000
		v.SrComponents["block_sr"] = 113.5
		v.ReportedComponents["block_npr"] = 2130.6941
		v.ReportedComponents["block_dr"] = 4263.6497
		v.ReportedComponents["block_sr"] = 113.5
		v.ReportedComponents["block_reported"] = 4263.6497
	})
	if got, _ := f.GetCellValue(SheetVm20, "H3", excelize.Options{RawCellValue: true}); got != "scenario reserve (engine, blue)" {
		t.Errorf("H3 = %q, want the scenario-reserve header", got)
	}
	if got, _ := f.GetCellValue(SheetVm20, "H4", excelize.Options{RawCellValue: true}); got != "100" {
		t.Errorf("H4 = %q, want scenario 1's reserve", got)
	}
	if got, _ := f.GetCellValue(SheetVm20, "C15", excelize.Options{RawCellValue: true}); got != "113.5" {
		t.Errorf("C15 (SR tie) = %q, want block_sr", got)
	}
	if got, _ := f.GetCellValue(SheetVm20, "C19", excelize.Options{RawCellValue: true}); got != "113.5" {
		t.Errorf("C19 (reported SR tie) = %q, want block_sr", got)
	}
	if got, _ := f.GetCellValue(SheetVm20, "C20", excelize.Options{RawCellValue: true}); got != "4263.6497" {
		t.Errorf("C20 (reported tie) = %q, want block_reported", got)
	}
	if got, _ := f.GetCellValue(SheetVm20, "H2", excelize.Options{RawCellValue: true}); got != "5000" {
		t.Errorf("H2 = %q, want the block starting assets", got)
	}
	live, _ := f.GetCellFormula(SheetVm20, "B12")
	if live != "=H4" {
		t.Errorf("B12 = %q, want the scenario-1 engine input", live)
	}
	cte, _ := f.GetCellFormula(SheetVm20, "B15")
	if !strings.Contains(cte, "AVERAGEIF") {
		t.Errorf("CTE %q must stay the live worst-N mean", cte)
	}
	// Per-policy mode is unchanged.
	_, g := buildTestReserveWorkbook(t)
	if got, _ := g.GetCellValue(SheetVm20, "C15", excelize.Options{RawCellValue: true}); got != "5399.293" {
		t.Errorf("NSL-mode C15 = %q, want the per-policy nsl", got)
	}
	if got, _ := g.GetCellValue(SheetVm20, "H3", excelize.Options{RawCellValue: true}); got != "NSL (engine, blue)" {
		t.Errorf("NSL-mode H3 = %q", got)
	}
}

// README recipe present on reserve workbooks; terminology holds everywhere.
func TestReserveReadmeAndTerminology(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	var sb strings.Builder
	for _, sheet := range f.GetSheetList() {
		rows, err := f.GetRows(sheet)
		if err != nil {
			t.Fatal(err)
		}
		for _, r := range rows {
			for _, c := range r {
				sb.WriteString(c)
				sb.WriteString("\n")
			}
		}
	}
	all := sb.String()
	for _, want := range []string{"Goal Seek", "BetaSolveResidual", "CrvmBetaInput", "ValuationMonth"} {
		if !strings.Contains(all, want) {
			t.Errorf("reserve workbook missing %q (README recipe)", want)
		}
	}
	if strings.Contains(strings.ToLower(all), "target premium") {
		// "TargetPremium" (the defined name) is fine; the two-word phrase is not.
		t.Error(`reserve workbook contains the phrase "target premium" (REQ-253)`)
	}
}

// ── ul-model-reg-gmf (PR-3, T-330..T-332 structural pins) ──────────────

// LoadModelRegInputs verifies the recipe shape and the shared-bundle
// invariant; the fixture pins the GOLDEN.md PR-2 values.
func TestLoadModelRegInputsGoldenValues(t *testing.T) {
	cfg := loadGoldenReserve(t)
	mr := cfg.Reserve.ModelReg
	if mr.MethodName != "ul_crvm_model_reg" {
		t.Errorf("MethodName = %q, want ul_crvm_model_reg", mr.MethodName)
	}
	if mr.BasisName != "statutory_model_reg" {
		t.Errorf("BasisName = %q, want statutory_model_reg", mr.BasisName)
	}
	// The GMP travels at RAW f64 (the precision ruling): the fixture pin
	// must round-trip bit-exactly through the inputs.
	if mr.GmpModal != 381.7995811724965 {
		t.Errorf("GmpModal = %v — full-precision pin drifted", mr.GmpModal)
	}
}

// The GMP-Projection track: opens at zero (GmpZeroSeed), pays the modal
// GMP (AnnualPremium → GmpAnnualized rename), and carries the GMF(v) /
// residual scalars (T-330).
func TestGmpProjectionSheetFormulas(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	order, _ := MVPRegistry().TopoOrder()
	cols := map[string]string{}
	for i, qid := range order {
		letter, _ := excelize.ColumnNumberToName(i + 1)
		cols[qid] = letter
	}
	prem, err := f.GetCellFormula(SheetGmpProjection, projCell(cols, "premium", 1))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(prem, "GmpAnnualized") {
		t.Errorf("GMP track premium[1] = %q, want the GmpAnnualized rename (modal GMP funding)", prem)
	}
	bom, _ := f.GetCellFormula(SheetGmpProjection, projCell(cols, "beg_av", 1))
	if !strings.Contains(bom, "GmpZeroSeed") {
		t.Errorf("GMP track beg_av[1] = %q, want GmpZeroSeed (LevelModal opens at zero)", bom)
	}
	// The scalars: GMF(v) INDEX read + the effective residual.
	names := map[string]string{}
	for _, dn := range f.GetDefinedName() {
		names[dn.Name] = dn.RefersTo
	}
	for _, n := range []string{"GmpTrackGmfAtV", "GmpCsvAtMaturity", "GmpMinEomAv", "GmpSolveResidual",
		"GmpModal", "GmpAnnualized", "GmpZeroSeed", "ModelRegGate"} {
		if names[n] == "" {
			t.Errorf("defined name %s missing", n)
		}
	}
	sheet, cell, err := definedNameCell(f, "GmpTrackGmfAtV")
	if err != nil {
		t.Fatal(err)
	}
	gmf, _ := f.GetCellFormula(sheet, cell)
	if !strings.Contains(gmf, "ValuationMonth") || !strings.Contains(gmf, "INDEX") {
		t.Errorf("GMF(v) = %q, want an INDEX read AT the ValuationMonth (design §3.5 — not the terminal read)", gmf)
	}
	sheet, cell, _ = definedNameCell(f, "GmpSolveResidual")
	res, _ := f.GetCellFormula(sheet, cell)
	for _, want := range []string{"GmpMinEomAv<0", "-SpecifiedAmount", "GmpCsvAtMaturity-SpecifiedAmount"} {
		if !strings.Contains(res, want) {
			t.Errorf("GMP residual %q missing %q (the effective-residual rule)", res, want)
		}
	}
}

// The GMP-Commutation stack reads its DB from the GMP-FUNDED track
// (DEC-304), on the statutory mortality/discount.
func TestGmpCommutationDbSource(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	db, err := f.GetCellFormula(SheetGmpCommutation, commCell("db", 0))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(db, SheetGmpProjection) {
		t.Errorf("GMP-Commutation DB[0] = %q, want the GMP-Projection track (DEC-304)", db)
	}
	q, _ := f.GetCellFormula(SheetGmpCommutation, commCell("q_annual", 0))
	if !strings.Contains(q, "StatMort_Table") {
		t.Errorf("GMP-Commutation q[0] = %q, want the STATUTORY mortality (shared bundle)", q)
	}
}

// The Reserve sheet's Model Reg section (xxx-axxx T-431): GMF(v) rebind,
// the r-ratio with NO GMF ≤ 0 → 1 arm, the LIVE two-sided deficiency
// formula (the DEC-305 #N/A trap is retired), the live alt-min chain, and
// the ISERROR-propagating section gate.
func TestModelRegReserveRows(t *testing.T) {
	_, f := buildTestReserveWorkbook(t)
	formulaAt := func(name string) string {
		t.Helper()
		sheet, cell, err := definedNameCell(f, name)
		if err != nil {
			t.Fatalf("defined name %s: %v", name, err)
		}
		formula, err := f.GetCellFormula(sheet, cell)
		if err != nil {
			t.Fatal(err)
		}
		return formula
	}
	if gmf := formulaAt("ModelRegGmf"); gmf != "=GmpTrackGmfAtV" {
		t.Errorf("Model Reg GMF row = %q, want =GmpTrackGmfAtV (the at-valuation-month read)", gmf)
	}
	// r sits one row below GMF(v) — resolve relative to the ModelRegGmf row.
	sheet, gmfCell, err := definedNameCell(f, "ModelRegGmf")
	if err != nil {
		t.Fatal(err)
	}
	var gmfRow int
	if _, err := fmt.Sscanf(gmfCell, "B%d", &gmfRow); err != nil {
		t.Fatalf("ModelRegGmf cell %q: %v", gmfCell, err)
	}
	r, _ := f.GetCellFormula(sheet, fmt.Sprintf("B%d", gmfRow+1))
	if !strings.Contains(r, "MIN(1,") || !strings.Contains(r, gmfCell) || strings.Contains(r, fmt.Sprintf("IF(%s<=0,1", gmfCell)) {
		t.Errorf("Model Reg r = %q — want min(1, fund/GMF(v)) with NO GMF ≤ 0 → 1 arm (REQ-312: that's a hard engine error)", r)
	}
	// The LIVE deficiency formula (xxx-axxx): two-sided, no NA() trap.
	// Locate it as the row above the subtotal (which references it) — walk
	// from AltMinGmpCrvm: def row = AltMinGmpCrvm row + 1.
	_, altCrvmCell, err := definedNameCell(f, "AltMinGmpCrvm")
	if err != nil {
		t.Fatalf("AltMinGmpCrvm (the live alt chain must be on the sheet): %v", err)
	}
	var altCrvmRow int
	if _, err := fmt.Sscanf(altCrvmCell, "B%d", &altCrvmRow); err != nil {
		t.Fatal(err)
	}
	gate, _ := f.GetCellFormula(sheet, fmt.Sprintf("B%d", altCrvmRow+1))
	for _, want := range []string{"GmpAnnualized/12>=GmpBetaClosed", "MAX(0,AltMinGmpCrvm-ModelRegCrvm)"} {
		if !strings.Contains(gate, want) {
			t.Errorf("deficiency gate row = %q missing %q (the LIVE two-sided DEC-303 gate)", gate, want)
		}
	}
	if strings.Contains(gate, "NA()") {
		t.Errorf("deficiency gate row = %q still carries the retired DEC-305 NA() trap", gate)
	}
	// The alt chain ties the REQ-420 emission.
	if alt := formulaAt("ModelRegGmfAlt"); alt != "=AltGmpTrackGmfAtV" {
		t.Errorf("GMF_alt(v) row = %q, want =AltGmpTrackGmfAtV", alt)
	}
	// The section gate keeps ISERROR propagation (general fail-loud).
	gateSheet, gateCell, err := definedNameCell(f, "ModelRegGate")
	if err != nil {
		t.Fatal(err)
	}
	sheetGate, _ := f.GetCellFormula(gateSheet, gateCell)
	if !strings.Contains(sheetGate, "ISERROR") || !strings.Contains(sheetGate, "COUNTIF") {
		t.Errorf("ModelRegGate = %q, want ISERROR propagation + COUNTIF over the section rows", sheetGate)
	}
}

// ── xxx-axxx (T-431): the ULSG firing-gate leg ──────────────────────────

// loadUlsgReserve builds the FIRED-gate fixture from the repo's ULSG
// golden run config (GOLDEN.md "ULSG firing-gate golden", pinned run
// 3be088f9): the ag38_section_8d_* recipes, the split guaranteed COI
// manual, the shadow floors, and the fired deficiency at month 24.
func loadUlsgReserve(t *testing.T) *WorkbookConfig {
	t.Helper()
	dataDir, _ := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, dataDir+"/sample_runs/golden_ulsg_run.json")
	if err != nil {
		t.Fatalf("LoadWorkbookConfig(golden_ulsg_run): %v", err)
	}
	ri, err := LoadReserveInputs(dataDir, cfg, "statutory_no_deficiency")
	if err != nil {
		t.Fatalf("LoadReserveInputs (ulsg): %v", err)
	}
	ri.EngineAlpha = 1070.362219800446
	ri.EngineBeta = 292.6339288391439
	ri.EngineExpAllowance = 1863.6189817410934
	ri.EngineComponents = map[string]float64{
		"prospective_reserve": 3850.495909066609, "adequacy_ratio": 1,
		"crvm_reserve": 3850.495909066609, "floor_0": 0,
		"floor_1": 7826.187469471286, "nsl": 7826.187469471286,
	}
	cfg.Reserve = ri

	mr, err := LoadModelRegInputs(dataDir, cfg, "statutory_model_reg", "statutory_no_deficiency")
	if err != nil {
		t.Fatalf("LoadModelRegInputs (ulsg): %v", err)
	}
	mr.GmpModal = 264.01511137123634
	mr.AltMinGmpModal = 264.01511137123634
	mr.Components = map[string]float64{
		"guaranteed_maturity_premium_modal":      264.01511137123634,
		"guaranteed_maturity_premium_annualized": 3168.181336454836,
		"guaranteed_maturity_fund":               4232.805402339651,
		"adequacy_ratio":                         1.0,
		"prospective_reserve":                    3850.495909066609,
		"crvm_reserve":                           3850.495909066609,
		"alpha":                                  1070.362219800446,
		"beta":                                   292.6339288391439,
		"expense_allowance":                      1863.6189817410934,
		"alt_min_gmp_modal":                      264.01511137123634,
		"alt_min_gmp_annualized":                 3168.181336454836,
		"alt_min_guaranteed_maturity_fund":       4232.805402339651,
		"alt_min_adequacy_ratio":                 1.0,
		"alt_min_prospective_reserve":            4937.205580496346,
		"alt_min_crvm_reserve":                   4937.205580496346,
		"deficiency_addition":                    1086.7096714297368,
		"floor_0":                                0,
		"floor_1":                                7826.187469471286,
		"floor_2":                                2.5989493419376073,
		"floor_3":                                4851.198191879755,
		"nsl":                                    7826.187469471286,
	}
	ri.ModelReg = mr
	return cfg
}

// The ULSG loaders exercise the xxx-axxx relaxations: the two-path
// ag38_section_8d_model_reg recipe (unique gmp track among N), its shadow
// floor, the split guaranteed COI manual, and the fired gate signal.
func TestUlsgLoaderRelaxations(t *testing.T) {
	cfg := loadUlsgReserve(t)
	ri := cfg.Reserve
	mr := ri.ModelReg
	if mr.MethodName != "ag38_section_8d_model_reg" {
		t.Errorf("MethodName = %q, want ag38_section_8d_model_reg", mr.MethodName)
	}
	if mr.ShadowFloorPath != "shadow_fund" {
		t.Errorf("ShadowFloorPath = %q, want shadow_fund", mr.ShadowFloorPath)
	}
	if !mr.GateFired() {
		t.Error("GateFired() = false on the fired fixture (deficiency_addition 1,086.71)")
	}
	if len(ri.GuarCOITable) == 0 {
		t.Fatal("GuarCOITable empty")
	}
	// The split manual: guaranteed = 0.50 × current at the first attained age.
	dataDir, _ := repoData(t)
	cfg2, _ := LoadWorkbookConfig(dataDir, dataDir+"/sample_runs/golden_ulsg_run.json")
	if got, want := ri.GuarCOITable[0].Rate, cfg2.COITable[0].Rate*0.50; got != want {
		t.Errorf("GuarCOITable[0] = %v, want 0.50 × current (%v)", got, want)
	}
	// The closed-golden fixture reports an unfired gate.
	if loadGoldenReserve(t).Reserve.ModelReg.GateFired() {
		t.Error("GateFired() = true on the CLOSED golden fixture")
	}
}

// A method with no gmp_solve path is not a Model Reg basis — the relaxed
// loader still rejects it loudly.
func TestLoadModelRegInputsRejectsNoGmpPath(t *testing.T) {
	dataDir, _ := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, dataDir+"/sample_runs/golden_ulsg_run.json")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := LoadModelRegInputs(dataDir, cfg, "statutory_no_deficiency", "statutory_model_reg"); err == nil ||
		!strings.Contains(err.Error(), "no gmp_solve-funded path") {
		t.Errorf("LoadModelRegInputs(statutory_no_deficiency) err = %v, want the no-gmp-path rejection", err)
	}
}

// The FIRED workbook builds and ties: the Model Reg chain's shadow-floor
// row, the live deficiency formula, NSL MAX over four floors, and the alt
// sheets present.
func TestUlsgFiredGateWorkbook(t *testing.T) {
	cfg := loadUlsgReserve(t)
	periods := make([]PeriodRow, cfg.ProjectionMonths)
	traces := TraceFields{
		"net_amount_at_risk": make(map[uint32]float64, cfg.ProjectionMonths),
		"surrender_charge":   make(map[uint32]float64, cfg.ProjectionMonths),
	}
	for m := 1; m <= cfg.ProjectionMonths; m++ {
		periods[m-1] = PeriodRow{Month: uint32(m), BomInforce: 1, EomInforce: 1,
			Premium: 400, DeathBenefit: cfg.SpecifiedAmount}
		traces["net_amount_at_risk"][uint32(m)] = 100_000
		traces["surrender_charge"][uint32(m)] = 10
	}
	f, err := BuildWorkbook(MVPRegistry(), cfg, periods, traces, testProvenance())
	if err != nil {
		t.Fatalf("BuildWorkbook (ulsg fired): %v", err)
	}
	sheets := map[string]bool{}
	for _, sh := range f.GetSheetList() {
		sheets[sh] = true
	}
	for _, want := range []string{SheetGmpProjection, SheetGmpCommutation,
		SheetAltMinGmpProjection, SheetAltMinGmpCommutation} {
		if !sheets[want] {
			t.Errorf("sheet %q missing from the fired workbook", want)
		}
	}
	// No VM-20 sheets on the ULSG run (no vm20 bases).
	if sheets[SheetVm20] {
		t.Error("VM20 sheet present on a run without vm20 bases")
	}
	// The basic chain's NSL row MAXes over CRVM + its two floors.
	sheet, nslCell, err := definedNameCell(f, "ReserveNsl")
	if err != nil {
		t.Fatal(err)
	}
	nsl, _ := f.GetCellFormula(sheet, nslCell)
	if got := strings.Count(nsl, ",") + 1; got != 3 {
		t.Errorf("basic NSL = %q — want MAX over CRVM + 2 floors (3 args), got %d", nsl, got)
	}
	// The model-reg NSL MAXes over four floors + the subtotal.
	_, mrNslCell, err := definedNameCell(f, "ModelRegNsl")
	if err != nil {
		t.Fatal(err)
	}
	mrNsl, _ := f.GetCellFormula(sheet, mrNslCell)
	if got := strings.Count(mrNsl, ",") + 1; got != 5 {
		t.Errorf("model-reg NSL = %q — want MAX over subtotal + 4 floors (5 args), got %d", mrNsl, got)
	}
	// Its shadow floor row: per-contract EOM AV at ValuationMonth (floored at 0).
	var mrNslRow int
	if _, err := fmt.Sscanf(mrNslCell, "B%d", &mrNslRow); err != nil {
		t.Fatal(err)
	}
	shadow, _ := f.GetCellFormula(sheet, fmt.Sprintf("B%d", mrNslRow-1))
	if !strings.Contains(shadow, SheetGuarProjection) || !strings.Contains(shadow, "ValuationMonth") {
		t.Errorf("shadow floor row = %q — want Guar-Projection per-contract EOM AV indexed by ValuationMonth", shadow)
	}
	// The fired deficiency row carries the LIVE two-sided formula and the
	// engine's positive addition on the C side.
	_, altCrvmCell, err := definedNameCell(f, "AltMinGmpCrvm")
	if err != nil {
		t.Fatal(err)
	}
	var altCrvmRow int
	fmt.Sscanf(altCrvmCell, "B%d", &altCrvmRow)
	defFormula, _ := f.GetCellFormula(sheet, fmt.Sprintf("B%d", altCrvmRow+1))
	if !strings.Contains(defFormula, "MAX(0,AltMinGmpCrvm-ModelRegCrvm)") || strings.Contains(defFormula, "NA()") {
		t.Errorf("fired deficiency row = %q — want the live two-sided formula, no NA() trap", defFormula)
	}
	defEngine, _ := f.GetCellValue(sheet, fmt.Sprintf("C%d", altCrvmRow+1), excelize.Options{RawCellValue: true})
	if !strings.HasPrefix(defEngine, "1086.70967") {
		t.Errorf("fired deficiency engine cell = %q, want the pinned 1,086.7097", defEngine)
	}
}
