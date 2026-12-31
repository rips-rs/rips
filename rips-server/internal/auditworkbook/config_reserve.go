package auditworkbook

// config_reserve.go — workbook-reserve-validation PR-2 (T-220/T-221) +
// PR-3 (T-230): the reserve sheets' inputs, read verbatim from the same
// repo sources the engine reads (no copies, no re-derivation).
//
// PR-3 adds the production `ul_crvm_basic` chain: the basis's METHOD is
// resolved from the product's [[valuation_bases]] entry and the recipe is
// read from data/valuation-methods/library.toml — the deficiency overlay's
// assumption_set (→ the alt-min bundle, 1980 CSO proxy = 2024 CSO × 1.50),
// the TabularCost floor factor, and the r-ratio denominator path. The
// alt-min mortality uplift is clamped to [0, 1] at lookup exactly like the
// engine (MortalityTable::base_rate, mortality/base_table.rs @181).
//
// Sources for the CRVM chain on the golden reserve policy:
//   - product TOML: guaranteed charge elements (guaranteed_amount /
//     guaranteed_schedule — the guaranteed basis uses them per
//     engine.rs::build_cycle_context_impl), maturity age, guaranteed rate
//     (already on WorkbookConfig).
//   - statutory bundle TOML (data/assumptions/use-cases/…statutory…):
//     [discount].rate (the commutation discount) and [mortality] — table
//     name + adjustments (overall factors multiply-first, then policy-year
//     flat-extra offsets — AdjustmentOrder::MultiplicativeFirst, the
//     engine default).
//   - mortality CSV (data/tables/mortality/<table>/<sex>_<class>.csv):
//     select-at-issue rates keyed (Issue_Age, Duration); filtered to the
//     policy's issue age and re-keyed by policy year with the adjustments
//     applied at load (the sheet presents the effective q_annual as input
//     data; the q→monthly conversion and everything downstream is live
//     formulas). Beyond table coverage q = 1.0 (the engine's omega clamp).
//
// At-issue construct constants (dispatch → project_at_issue_path):
//   - seed AV = the policy's gross annual premium (DispatcherInputs.
//     gross_annual_premium passed as `initial_premium`, which only seeds
//     the opening account value);
//   - recurring premium = product.target_premium / premium_mode, where
//     target_premium = face/100 (the affinity-group build convention,
//     src/bin/rips-engine/affinity.rs).

import (
	"fmt"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/BurntSushi/toml"
)

// DefaultValuationMonth is the DEC-205 demonstration month pinned in
// GOLDEN.md.
const DefaultValuationMonth = 24

// invariantTolerance is DEC-206: the at-issue zero-reserve invariant must
// hold to |residual| ≤ $0.01 through the independent recalc.
const invariantTolerance = 0.01

// InvariantTol returns the DEC-206 invariant tolerance.
func (r *ReserveInputs) InvariantTol() float64 { return invariantTolerance }

// ReserveInputs carries everything the CRVM reserve sheets need beyond the
// base WorkbookConfig. Nil = no reserve sheets.
type ReserveInputs struct {
	// BasisName is the breakdown basis the basic chain ties out against
	// ("statutory_no_deficiency" — the hybrid at-issue Alpha/Beta construct;
	// the flexible-UL r-ratio and alt-min overlay are the Model Reg chain's).
	BasisName string
	// MethodName is the recipe the basis binds (library.toml [[methods]]).
	MethodName string

	// DiscountRate is the statutory basis's commutation discount
	// (bundle [discount].rate).
	DiscountRate float64
	// IpcAdj is the immediate-claims adjustment factor in Cx.
	// MortalityTiming::EndOfMonth (the engine default) ⇒ 1.0;
	// ImmediatePayment ⇒ (1+i)^(1/24).
	IpcAdj float64
	// MortTable is the effective annual q by POLICY YEAR for this policy's
	// issue age (base table rate with the bundle's adjustments applied),
	// omega-filled with q = 1.0 beyond table coverage to the maturity
	// horizon.
	MortTable []AgeRate

	// At-issue construct inputs.
	SeedPremium   float64 // opening AV of the at-issue path (= gross annual premium)
	TargetPremium float64 // recurring annual premium of the at-issue path (= face/100)

	// Guaranteed charge elements (the guaranteed basis reads these instead
	// of the current amounts).
	GuarPremiumLoadPct   float64
	GuarUnitLoadSchedule []float64 // hold-last, like the current schedule

	// ValuationMonth is the demonstration month default (DEC-205).
	ValuationMonth int
	// TerminalNsl is the engine's reported reserve (nsl) at the LAST firing,
	// month (MaturityAge − IssueAge) × 12 − 1 — the reserve held one cycle
	// before the contract endows. Set only when the run reached it (the
	// maturity goldens); the Reserve sheet then ties it to the terminal
	// value V_T = the per-contract EOM AV at that month, gross of loan
	// (reserve_grading::terminal_value; the CSV floor delivers it).
	TerminalNsl *float64

	// GuarCOITable is the GUARANTEED-basis COI select-at-issue vector
	// (attained age → annual per-1000), resolved from the product's
	// [[rate_table_mappings]] basis="Guaranteed" entry — the xxx-axxx
	// ULSG product splits the bases (coi_ulsg_guar at 0.50×); products
	// without a split resolve to the shared manual, so this always
	// equals COI_Table for them. Every guaranteed-basis track
	// (Guar-Projection, the GMP tracks, GMF-Projection) prices COI from
	// this vector (engine.rs @371: guaranteed_coi_table.or(coi_table)).
	GuarCOITable []AgeRate
	// InnerHorizonMonths caps the REPROJECTED path (the GMF denominator):
	// the ALM wires every inner-loop basis with `with_max_months(360)`
	// (src/bin/rips-engine/alm_setup.rs @1299), so
	// `horizon_months = min(360, months to maturity)` — dispatch @487 /
	// engine.rs::project_reprojected_path @2211. The AT-ISSUE path is
	// deliberately uncapped (build_projection_map solves to maturity).
	InnerHorizonMonths int

	// Vm20 carries the VM-20 leg's inputs (PR-4, T-231..T-233); nil when
	// the run has no vm20 bases.
	Vm20 *Vm20Inputs

	// ModelReg carries the ul-model-reg-gmf leg's inputs
	// (spec/ul-model-reg-gmf PR-3); nil when the run has no
	// statutory_model_reg basis.
	ModelReg *ModelRegInputs

	// Engine-solved values (from the T-210 emitted components), seeded into
	// the workbook's blue reference/input cells.
	EngineAlpha        float64
	EngineBeta         float64
	EngineExpAllowance float64
	// EngineComponents are the demonstration-month breakdown components for
	// the tie-out rows (prospective_reserve, adequacy_ratio, crvm_reserve,
	// floor_i, nsl).
	EngineComponents map[string]float64
}

// Vm20Inputs carries the VM-20 leg's inputs (workbook-reserve-validation
// PR-4): the prescribed NPR basis, the DR's NAER components, and the
// engine's emitted components/per-scenario NSLs at the demonstration month.
type Vm20Inputs struct {
	// DrBasisName / SrBasisName / ReportedBasisName are the product's
	// vm20 valuation-basis names (golden: vm20_dr / vm20_sr /
	// vm20_reported).
	DrBasisName       string
	SrBasisName       string
	ReportedBasisName string

	// Prescribed (NPR) basis inputs — the vm20_dr recipe's
	// NetPremiumReserve floor prescribed_basis, resolved through the
	// product's [[valuation_bases]] like the alt-min binding
	// (dispatch @836: the NPR at-issue path projects under these).
	PrescribedDiscountRate float64
	PrescribedMortTable    []AgeRate

	// LapseTable is the vm20 reprojection's lapse decrement by policy year
	// (annual effective; zero beyond table coverage — LapseTable lookup
	// unwrap_or(0.0)), with the bundle's [behavior.lapse.base] adjustments
	// applied in declaration order (the VM-20 §9 ×0.85 lapse margin —
	// PREBAKED engine-side since the PR-4 follow-up fix; the original
	// finding was that base_rate ignored the adjustments vec and the
	// margin was silently unapplied).
	LapseTable []AgeRate

	// NAER components (recipe valuation_premium.naer_config; Constant
	// strategy or unbound MultiTenorRollover ⇒ NAER = gross − default −
	// expense — dispatch @573 / @1190).
	NaerGrossYield    float64
	NaerDefaultCharge float64
	NaerExpenseCharge float64
	NaerStrategy      string // "constant" or "multi_tenor_rollover"

	// ProjectionBasis ("current" or "guaranteed") and optional NGE target
	// spread from recipe.nge_crediting (lag_months == 0) for the unbound
	// VM-20 DR reprojection (#300 / WS-7).
	ProjectionBasis string
	NgeTargetSpread *float64

	// CteLevel is the SR recipe's aggregation level (0.7 = CTE(70) —
	// worst ⌈(1−level)·N⌉ mean, aggregation.rs).
	CteLevel float64

	// Expense is the DR bundle's projected company expense, as the DR walk
	// books it on a reprojection (see vm20Expense).
	Expense Vm20Expense

	// KeepInForce is set when the policy carries the basic no-lapse
	// guarantee and the DR recipe states guaranteed_policy_premium =
	// "keep_in_force": the reprojection pays, each month, the Minimum
	// Monthly Premium while the month is within the guarantee period
	// (BasicNlgMonths), then the premium that keeps the cash value just
	// above zero (lapse_prevention::keep_in_force_premium). Otherwise the
	// reprojection pays the planned premium.
	KeepInForce           bool
	BasicNlgMonths        int
	MinimumMonthlyPremium float64

	// Engine-emitted breakdown components at the demonstration month,
	// per basis (filled by the caller from ReadReserveComponents).
	DrComponents       map[string]float64
	SrComponents       map[string]float64
	ReportedComponents map[string]float64
}

// ModelRegInputs carries the ul-model-reg-gmf leg's inputs
// (spec/ul-model-reg-gmf PR-3): the literal Model Reg 585 GMP/GMF chain,
// demonstrated on its own basis alongside the ul_crvm_basic chain. The
// GMP-Projection track and Gmp-Commutation stack reuse the STATUTORY
// bundle's mortality/discount/guaranteed elements (the golden binds both
// bases to the same bundle — LoadModelRegInputs fails loudly on drift).
type ModelRegInputs struct {
	// BasisName is the breakdown basis (golden: "statutory_model_reg").
	BasisName string
	// MethodName is the recipe (ul_crvm_model_reg).
	MethodName string
	// GmpModal is the engine-solved level MODAL guaranteed maturity
	// premium at RAW f64 — never rounded (the precision ruling /
	// gmp-full-precision-required). Seeds the blue GmpModal input that
	// funds the GMP-Projection track; the Layer-2 re-solve drives it.
	GmpModal float64
	// AltMinGmpModal is the alt-min recursion's own solved GMP (REQ-304:
	// re-solved under the alt basis; emitted as alt_min_gmp_modal since
	// xxx-axxx REQ-420), RAW f64. Seeds the blue AltMinGmpModal input
	// that funds the AltMinGMP-Projection track. On table-COI products
	// it equals GmpModal (guaranteed mechanics are basis-independent) —
	// the sheets carry it separately so a product that splits them
	// renders correctly.
	AltMinGmpModal float64
	// Alt-min deficiency overlay inputs: the recipe's deficiency
	// assumption_set resolved through the product's [[valuation_bases]] to
	// its bundle (the 1980 CSO proxy). AltMinMortTable is the effective
	// annual q by policy year (bundle uplift applied with the engine's
	// [0, 1] lookup clamp; omega-filled like the statutory table).
	AltMinDiscountRate float64
	AltMinMortTable    []AgeRate
	// TabularFactor is the recipe's TabularCost floor factor (0.04167 ≈
	// 1/24 — floors.rs::tabular_cost_floor).
	TabularFactor float64
	// ShadowFloorPath is the shadow_account_funded floor's projection
	// path name when the model-reg recipe carries one (xxx-axxx:
	// ag38_section_8d_model_reg → "shadow_fund"); empty for
	// ul_crvm_model_reg. The Reserve sheet's model-reg block then
	// renders its own Floor-3 row.
	ShadowFloorPath string
	// Components are the demonstration-month breakdown components for the
	// tie-out rows (guaranteed_maturity_premium_modal/_annualized,
	// guaranteed_maturity_fund = GMF(v), adequacy_ratio, prospective,
	// crvm, the alt_min_* chain (REQ-420 — present on every Gmp-gate
	// basis since the xxx-axxx re-pin), floors, nsl; deficiency_addition
	// absent = 0 (a CLOSED gate — DEC-305's demo state; the xxx-axxx
	// ULSG golden carries the FIRED state).
	Components map[string]float64
}

// GateFired reports whether the demonstration month's Model Reg gate is
// OPEN with a positive addition (the xxx-axxx ULSG golden) — the engine
// omits the deficiency_addition row when it is zero, so presence IS the
// signal. Drives the gate-phase legs that only apply to a fired gate.
func (m *ModelRegInputs) GateFired() bool {
	return m.Components["deficiency_addition"] > 0
}

// ScenarioNsls extracts the ordered per-scenario NSLs (scenario_{i}_nsl
// rows, T-233 emission) from the SR components.
func (v *Vm20Inputs) ScenarioNsls() []float64 {
	return v.scenarioSeries("scenario_%d_nsl")
}

// ScenarioReserves extracts the ordered per-scenario SCENARIO RESERVES
// (scenario_{i}_reserve rows — recipe-path-gpvad PR-3: starting assets +
// the greatest present value of accumulated deficiency on the block's
// aggregate cash flow, VM-20 §5.B) from the SR components. Empty on a run
// that predates the block statistic, or whose run opted out
// (inner_loop.gpvad.enabled = false); the sheet then falls back to the
// per-scenario NSLs.
func (v *Vm20Inputs) ScenarioReserves() []float64 {
	return v.scenarioSeries("scenario_%d_reserve")
}

func (v *Vm20Inputs) scenarioSeries(pattern string) []float64 {
	return componentSeries(v.SrComponents, pattern)
}

// ExpenseInflation extracts the DR firing's cumulative expense-inflation
// factors (expense_inflation_{k} rows, keyed by the reprojection's calendar
// month: entry k is month k+1 after the valuation date). The engine emits
// them because the rate path behind them is not persisted; the walk holds
// the last factor beyond the series, as the engine's lookup clamps.
func (v *Vm20Inputs) ExpenseInflation() []float64 {
	return componentSeries(v.DrComponents, "expense_inflation_%d")
}

func componentSeries(components map[string]float64, pattern string) []float64 {
	var out []float64
	for i := 0; ; i++ {
		val, ok := components[fmt.Sprintf(pattern, i)]
		if !ok {
			return out
		}
		out = append(out, val)
	}
}

// Vm20Expense is a bundle's projected company expense reduced to what a
// valuation-date reprojection books each month (expense_category.rs
// monthly_amount), summed over categories with each category's margin
// applied: annual per-policy on the month's opening lives (a twelfth),
// per-death and per-surrender on the month's expected decrements of those
// lives, all three inflated, plus a rate on the premium paid.
type Vm20Expense struct {
	PerPolicy      float64
	PerDeath       float64
	PerSurrender   float64
	PctPaidPremium float64
}

// HasDollar reports whether any inflating dollar amount is booked, i.e.
// whether the walk needs the engine's inflation factors.
func (e Vm20Expense) HasDollar() bool {
	return e.PerPolicy != 0 || e.PerDeath != 0 || e.PerSurrender != 0
}

// expenseCategoryFile is one [[expenses.categories]] table.
type expenseCategoryFile struct {
	Name    string `toml:"name"`
	Columns map[string]struct {
		Inflate bool `toml:"inflate"`
	} `toml:"columns"`
	Durations   []map[string]any `toml:"durations"`
	Adjustments []struct {
		Name  string  `toml:"name"`
		Type  string  `toml:"type"`
		Value float64 `toml:"value"`
	} `toml:"adjustments"`
}

// vm20Expense reduces the bundle's expense categories to the DR walk's
// four inputs. Anything the walk does not transcribe is a hard error rather
// than a silently missing cost: row-model items, more than one duration row,
// a column other than the four (at_issue and pct_first_year_premium are
// skipped because they book only in policy month 1, before any valuation
// month), a dollar column that does not inflate, a margin other than an
// overall factor, and inflating dollars under a mode other than Scenario
// (the walk reads the engine's per-firing Scenario factors).
func vm20Expense(bundlePath string, b *reserveBundleFile) (Vm20Expense, error) {
	var e Vm20Expense
	if len(b.Expenses.Items) > 0 {
		return e, fmt.Errorf("vm20 inputs: bundle %s states [[expenses.items]] rows; the DR walk transcribes expense categories only", bundlePath)
	}
	for _, c := range b.Expenses.Categories {
		margin := 1.0
		for _, a := range c.Adjustments {
			if a.Type != "overall_factor" {
				return e, fmt.Errorf("vm20 inputs: bundle %s category %q adjustment %q is %q; the DR walk transcribes overall_factor margins only", bundlePath, c.Name, a.Name, a.Type)
			}
			margin *= a.Value
		}
		if len(c.Durations) != 1 {
			return e, fmt.Errorf("vm20 inputs: bundle %s category %q has %d duration rows; the DR walk transcribes one", bundlePath, c.Name, len(c.Durations))
		}
		for col, raw := range c.Durations[0] {
			if col == "from" {
				continue
			}
			amount, ok := toFloat(raw)
			if !ok {
				return e, fmt.Errorf("vm20 inputs: bundle %s category %q column %s is not a number", bundlePath, c.Name, col)
			}
			if amount == 0 || col == "at_issue" || col == "pct_first_year_premium" {
				continue
			}
			var dst *float64
			switch col {
			case "per_policy":
				dst = &e.PerPolicy
			case "per_death":
				dst = &e.PerDeath
			case "per_surrender":
				dst = &e.PerSurrender
			case "pct_paid_premium":
				e.PctPaidPremium += margin * amount
				continue
			default:
				return e, fmt.Errorf("vm20 inputs: bundle %s category %q books %s; the DR walk transcribes per_policy, per_death, per_surrender and pct_paid_premium", bundlePath, c.Name, col)
			}
			if !c.Columns[col].Inflate {
				return e, fmt.Errorf("vm20 inputs: bundle %s category %q column %s does not inflate; the DR walk transcribes inflating dollar columns", bundlePath, c.Name, col)
			}
			*dst += margin * amount
		}
	}
	if e.HasDollar() && b.Inflation.Mode != "Scenario" {
		return e, fmt.Errorf("vm20 inputs: bundle %s inflation mode is %q; the DR walk reads the engine's per-firing Scenario factors", bundlePath, b.Inflation.Mode)
	}
	return e, nil
}

// basicNlgRate looks the policy's Minimum Monthly Premium rate (per $1,000,
// by issue age) up in a product's table set: the set.toml entry for the
// policy's Gender / Risk_Class, then the Issue_Age row.
func basicNlgRate(dataDir, table string, cfg *WorkbookConfig) (float64, error) {
	dir := filepath.Join(dataDir, "tables", table)
	var set struct {
		Table []struct {
			File      string `toml:"file"`
			Gender    string `toml:"Gender"`
			RiskClass string `toml:"Risk_Class"`
		} `toml:"table"`
	}
	if _, err := toml.DecodeFile(filepath.Join(dir, "set.toml"), &set); err != nil {
		return 0, fmt.Errorf("vm20 inputs: parse %s/set.toml: %w", dir, err)
	}
	for _, t := range set.Table {
		if !strings.EqualFold(t.Gender, cfg.Gender) || !strings.EqualFold(t.RiskClass, cfg.RiskClass) {
			continue
		}
		path := filepath.Join(dir, t.File)
		rows, header, err := readCSV(path)
		if err != nil {
			return 0, err
		}
		col := indexColumns(header)
		ia, okA := col["Issue_Age"]
		rc, okR := col["Rate"]
		if !okA || !okR {
			return 0, fmt.Errorf("vm20 inputs: %s needs Issue_Age and Rate columns", path)
		}
		for _, row := range rows {
			if age, err := strconv.Atoi(row[ia]); err == nil && age == cfg.IssueAge {
				rate, err := strconv.ParseFloat(row[rc], 64)
				if err != nil {
					return 0, fmt.Errorf("vm20 inputs: %s Rate %q: %w", path, row[rc], err)
				}
				return rate, nil
			}
		}
		return 0, fmt.Errorf("vm20 inputs: %s has no issue age %d", path, cfg.IssueAge)
	}
	return 0, fmt.Errorf("vm20 inputs: %s/set.toml has no table for %s / %s", dir, cfg.Gender, cfg.RiskClass)
}

func toFloat(v any) (float64, bool) {
	switch x := v.(type) {
	case float64:
		return x, true
	case int64:
		return float64(x), true
	}
	return 0, false
}

// reserveBundleFile is the subset of an assumption-bundle TOML the reserve
// sheets need.
type reserveBundleFile struct {
	Discount struct {
		Rate float64 `toml:"rate"`
	} `toml:"discount"`
	Mortality struct {
		Table       string `toml:"table"`
		Adjustments []struct {
			Name    string      `toml:"name"`
			Type    string      `toml:"type"`
			Value   float64     `toml:"value"`
			Offsets [][]float64 `toml:"offsets"`
		} `toml:"adjustments"`
	} `toml:"mortality"`
	Inflation struct {
		Mode string `toml:"mode"`
	} `toml:"inflation"`
	Expenses struct {
		Items      []map[string]any      `toml:"items"`
		Categories []expenseCategoryFile `toml:"categories"`
	} `toml:"expenses"`
	Behavior struct {
		Lapse struct {
			Base struct {
				Table       string `toml:"table"`
				Adjustments []struct {
					Name  string  `toml:"name"`
					Type  string  `toml:"type"`
					Value float64 `toml:"value"`
				} `toml:"adjustments"`
			} `toml:"base"`
		} `toml:"lapse"`
	} `toml:"behavior"`
}

// productGuaranteedFile is the guaranteed-element subset of the product TOML,
// plus the valuation-bases table used to resolve the reserve basis's
// assumption bundle and method.
type productGuaranteedFile struct {
	Charges []struct {
		Name               string    `toml:"name"`
		Amount             float64   `toml:"amount"`
		GuaranteedAmount   *float64  `toml:"guaranteed_amount"`
		Schedule           []float64 `toml:"schedule"`
		GuaranteedSchedule []float64 `toml:"guaranteed_schedule"`
	} `toml:"charges"`
	ValuationBases []struct {
		Name          string `toml:"name"`
		Method        string `toml:"method"`
		AssumptionSet string `toml:"assumption_set"`
	} `toml:"valuation_bases"`
	RateTableMappings []struct {
		Role  string `toml:"role"`
		Table string `toml:"table"`
		Basis string `toml:"basis"`
	} `toml:"rate_table_mappings"`
	BasicNoLapseGuarantee *struct {
		PeriodMonths               int    `toml:"period_months"`
		MinimumMonthlyPremiumTable string `toml:"minimum_monthly_premium_table"`
	} `toml:"basic_no_lapse_guarantee"`
	EnhancedNoLapseGuarantee *struct {
		Enabled bool `toml:"enabled"`
	} `toml:"enhanced_no_lapse_guarantee"`
}

// methodsLibraryFile is the recipe subset of
// data/valuation-methods/library.toml the reserve sheets need: the
// adequacy and deficiency slots, the alt-min binding and the floor stack.
type methodsLibraryFile struct {
	Methods []struct {
		Name   string `toml:"name"`
		Recipe struct {
			ProjectionBasis string `toml:"projection_basis"`
			NgeCrediting    *struct {
				TargetSpread float64 `toml:"target_spread"`
				LagMonths    int     `toml:"lag_months"`
			} `toml:"nge_crediting"`
			GuaranteedPolicyPremium string `toml:"guaranteed_policy_premium"`
			Projections             struct {
				Kind  string `toml:"kind"`
				Paths []struct {
					Name        string `toml:"name"`
					ScenarioID  string `toml:"scenario_id"`
					ScenarioSet string `toml:"scenario_set"`
					Funding     struct {
						Kind string `toml:"kind"`
					} `toml:"funding"`
				} `toml:"paths"`
			} `toml:"projections"`
			AdequacyRatio struct {
				Kind    string `toml:"kind"`
				GmfPath string `toml:"gmf_path"`
			} `toml:"adequacy_ratio"`
			ValuationPremium struct {
				Kind           string `toml:"kind"`
				DiscountAtNaer bool   `toml:"discount_at_naer"`
				NaerConfig     struct {
					GrossYield           float64 `toml:"gross_yield"`
					DefaultCharge        float64 `toml:"default_charge"`
					ExpenseCharge        float64 `toml:"expense_charge"`
					ReinvestmentStrategy struct {
						Kind string `toml:"kind"`
					} `toml:"reinvestment_strategy"`
				} `toml:"naer_config"`
			} `toml:"valuation_premium"`
			Deficiency struct {
				Kind          string `toml:"kind"`
				AssumptionSet string `toml:"assumption_set"`
				GatePremium   string `toml:"gate_premium"`
			} `toml:"deficiency"`
			Floors struct {
				Stack []struct {
					Kind       string  `toml:"kind"`
					Factor     float64 `toml:"factor"`
					ShadowPath string  `toml:"shadow_path"`
					Config     struct {
						PrescribedBasis string `toml:"prescribed_basis"`
					} `toml:"config"`
				} `toml:"stack"`
			} `toml:"floors"`
			Aggregation struct {
				Kind  string  `toml:"kind"`
				Level float64 `toml:"level"`
			} `toml:"aggregation"`
		} `toml:"recipe"`
	} `toml:"methods"`
}

// LoadReserveInputs assembles the CRVM reserve-sheet inputs for the golden
// reserve policy. basisName is the reserve basis to demonstrate (its
// assumption bundle is resolved through the product TOML's
// [[valuation_bases]] table, exactly the engine's own binding); the engine
// values (EngineAlpha/Beta/E, EngineComponents) are filled by the caller
// from the T-210 emitted breakdown components.
func LoadReserveInputs(dataDir string, cfg *WorkbookConfig, basisName string) (*ReserveInputs, error) {
	// Resolve the basis → assumption bundle through the product TOML.
	var pgEarly productGuaranteedFile
	productPath := filepath.Join(dataDir, "products", cfg.ProductKey+".toml")
	if _, err := toml.DecodeFile(productPath, &pgEarly); err != nil {
		return nil, fmt.Errorf("reserve inputs: parse product %s: %w", productPath, err)
	}
	bundleID, methodName := "", ""
	for _, vb := range pgEarly.ValuationBases {
		if vb.Name == basisName {
			bundleID = vb.AssumptionSet
			methodName = vb.Method
			break
		}
	}
	if bundleID == "" {
		return nil, fmt.Errorf("reserve inputs: product %s has no valuation basis %q", productPath, basisName)
	}
	if methodName == "" {
		return nil, fmt.Errorf("reserve inputs: product basis %q declares no method — the reserve sheets need the recipe", basisName)
	}
	b, mort, err := loadReserveBundle(dataDir, bundleID, cfg)
	if err != nil {
		return nil, err
	}

	// The recipe (library.toml). The basic chain demonstrates the hybrid
	// at-issue Alpha/Beta construct (ul_crvm_no_deficiency): unity adequacy,
	// no deficiency, Zero + CSV floors. The r-ratio, the alt-min overlay and
	// the tabular floor are the Model Reg chain's (LoadModelRegInputs). A
	// recipe drift must fail loudly, not render a stale demonstration.
	libPath := filepath.Join(dataDir, "valuation-methods", "library.toml")
	var lib methodsLibraryFile
	if _, err := toml.DecodeFile(libPath, &lib); err != nil {
		return nil, fmt.Errorf("reserve inputs: parse %s: %w", libPath, err)
	}
	found := false
	for _, m := range lib.Methods {
		if m.Name != methodName {
			continue
		}
		found = true
		r := m.Recipe
		if r.AdequacyRatio.Kind != "unity" || (r.Deficiency.Kind != "" && r.Deficiency.Kind != "disabled") {
			return nil, fmt.Errorf("reserve inputs: method %s adequacy %q / deficiency %q — the basic chain transcribes unity adequacy with no deficiency (ul_crvm_no_deficiency)",
				methodName, r.AdequacyRatio.Kind, r.Deficiency.Kind)
		}
		var kinds []string
		for _, fl := range r.Floors.Stack {
			kinds = append(kinds, fl.Kind)
		}
		if strings.Join(kinds, ",") != "zero,cash_surrender_value" {
			return nil, fmt.Errorf("reserve inputs: method %s floors [%s] — the basic chain transcribes [zero, cash_surrender_value]",
				methodName, strings.Join(kinds, ", "))
		}
	}
	if !found {
		return nil, fmt.Errorf("reserve inputs: %s has no method %q", libPath, methodName)
	}

	// Guaranteed charge elements come from the same product parse.
	pg := pgEarly
	ri := &ReserveInputs{
		BasisName:          basisName,
		MethodName:         methodName,
		DiscountRate:       b.Discount.Rate,
		IpcAdj:             1.0, // MortalityTiming::EndOfMonth, the engine default
		MortTable:          mort,
		SeedPremium:        cfg.AnnualPremium,
		TargetPremium:      cfg.SpecifiedAmount / 100.0, // affinity.rs PolicyInputs convention
		ValuationMonth:     DefaultValuationMonth,
		InnerHorizonMonths: 360, // alm_setup.rs @1299 (with_max_months)
	}
	for _, c := range pg.Charges {
		switch c.Name {
		case "premium_load":
			ri.GuarPremiumLoadPct = c.Amount
			if c.GuaranteedAmount != nil {
				ri.GuarPremiumLoadPct = *c.GuaranteedAmount
			}
		case "unit_load":
			switch {
			case len(c.GuaranteedSchedule) > 0:
				ri.GuarUnitLoadSchedule = c.GuaranteedSchedule
			case len(c.Schedule) > 0:
				ri.GuarUnitLoadSchedule = c.Schedule
			default:
				ri.GuarUnitLoadSchedule = []float64{c.Amount}
			}
		}
	}
	if ri.GuarPremiumLoadPct == 0 || len(ri.GuarUnitLoadSchedule) == 0 {
		return nil, fmt.Errorf("reserve inputs: product %s missing guaranteed charge elements", productPath)
	}

	// The guaranteed-basis COI manual (xxx-axxx T-430): a
	// basis = "Guaranteed" mapping wins, else the shared/Both mapping,
	// else the default "coi" set — the same fallback the engine's
	// resolved_table chain walks (alm_setup.rs @1244).
	guarCoiSet := "coi"
	for _, m := range pg.RateTableMappings {
		if m.Role != "coi" {
			continue
		}
		switch m.Basis {
		case "Guaranteed":
			guarCoiSet = m.Table
		case "", "Both":
			if guarCoiSet == "coi" {
				guarCoiSet = m.Table
			}
		}
	}
	guarCoiPath := filepath.Join(dataDir, "tables", guarCoiSet,
		strings.ToLower(cfg.Gender)+"_"+strings.ToLower(cfg.RiskClass)+".csv")
	ri.GuarCOITable, err = loadCOITable(guarCoiPath, cfg.IssueAge)
	if err != nil {
		return nil, fmt.Errorf("reserve inputs (guaranteed COI %s): %w", guarCoiSet, err)
	}
	return ri, nil
}

// LoadModelRegInputs assembles the ul-model-reg-gmf leg's inputs (PR-3,
// T-330..T-332): resolves the basis → method, verifies the recipe is the
// Model Reg shape the sheets transcribe (single gmp_solve-funded path
// serving the solve, the GMF-track adequacy slot on that path, the GMP
// deficiency gate), and verifies the basis shares the STATUTORY bundle —
// the GMP-Projection / Gmp-Commutation sheets reuse StatMort_Table /
// StatDiscount / the guaranteed charge elements, so a bundle drift must
// fail loudly, not render a stale demonstration. GmpModal and Components
// are filled by the caller from the emitted breakdown components.
func LoadModelRegInputs(dataDir string, cfg *WorkbookConfig, basisName, statutoryBasis string) (*ModelRegInputs, error) {
	var pg productGuaranteedFile
	productPath := filepath.Join(dataDir, "products", cfg.ProductKey+".toml")
	if _, err := toml.DecodeFile(productPath, &pg); err != nil {
		return nil, fmt.Errorf("model-reg inputs: parse product %s: %w", productPath, err)
	}
	bundleID, methodName, statBundleID := "", "", ""
	for _, vb := range pg.ValuationBases {
		switch vb.Name {
		case basisName:
			bundleID = vb.AssumptionSet
			methodName = vb.Method
		case statutoryBasis:
			statBundleID = vb.AssumptionSet
		}
	}
	if bundleID == "" || methodName == "" {
		return nil, fmt.Errorf("model-reg inputs: product %s has no method-bearing valuation basis %q", productPath, basisName)
	}
	if bundleID != statBundleID {
		return nil, fmt.Errorf(
			"model-reg inputs: basis %q binds bundle %q but the statutory basis binds %q — the GMP sheets reuse the statutory tables; author separate tables before building",
			basisName, bundleID, statBundleID)
	}

	libPath := filepath.Join(dataDir, "valuation-methods", "library.toml")
	var lib methodsLibraryFile
	if _, err := toml.DecodeFile(libPath, &lib); err != nil {
		return nil, fmt.Errorf("model-reg inputs: parse %s: %w", libPath, err)
	}
	for _, m := range lib.Methods {
		if m.Name != methodName {
			continue
		}
		r := m.Recipe
		// xxx-axxx (T-430): the recipe may carry additional paths (the
		// ag38_section_8d_model_reg shape adds the §8D shadow_fund path)
		// — the constraint is a UNIQUE gmp_solve-funded track.
		track := ""
		for _, p := range r.Projections.Paths {
			if p.Funding.Kind == "gmp_solve" {
				if track != "" {
					return nil, fmt.Errorf(
						"model-reg inputs: method %s declares more than one gmp_solve-funded path — the sheets transcribe exactly one GMP track", methodName)
				}
				track = p.Name
			}
		}
		if track == "" {
			return nil, fmt.Errorf(
				"model-reg inputs: method %s has no gmp_solve-funded path — the sheets transcribe the Model Reg GMP track", methodName)
		}
		if r.AdequacyRatio.Kind != "r_ratio_gmf_track" || r.AdequacyRatio.GmfPath != track {
			return nil, fmt.Errorf(
				"model-reg inputs: method %s adequacy_ratio = %s/%s — the sheets transcribe r_ratio_gmf_track on the GMP track %q",
				methodName, r.AdequacyRatio.Kind, r.AdequacyRatio.GmfPath, track)
		}
		if r.Deficiency.Kind != "alt_min_basis" || r.Deficiency.GatePremium != "gmp" {
			return nil, fmt.Errorf(
				"model-reg inputs: method %s deficiency = %s/gate_premium=%q — the sheets transcribe the DEC-303 GMP gate",
				methodName, r.Deficiency.Kind, r.Deficiency.GatePremium)
		}
		shadowPath, tabularFactor := "", 0.0
		for _, fl := range r.Floors.Stack {
			switch fl.Kind {
			case "shadow_account_funded":
				shadowPath = fl.ShadowPath
			case "tabular_cost":
				tabularFactor = fl.Factor
			}
		}
		if tabularFactor <= 0 {
			return nil, fmt.Errorf("model-reg inputs: method %s floor stack has no tabular_cost factor", methodName)
		}
		// The alt-min bundle: the recipe's assumption_set is a valuation-basis
		// NAME resolved through the product's [[valuation_bases]] (the
		// engine's own binding path — aux_resolver.rs).
		altBundleID := ""
		for _, vb := range pg.ValuationBases {
			if vb.Name == r.Deficiency.AssumptionSet {
				altBundleID = vb.AssumptionSet
			}
		}
		if altBundleID == "" {
			return nil, fmt.Errorf("model-reg inputs: product %s has no valuation basis %q (the recipe's alt-min binding)",
				productPath, r.Deficiency.AssumptionSet)
		}
		altB, altMort, err := loadReserveBundle(dataDir, altBundleID, cfg)
		if err != nil {
			return nil, fmt.Errorf("model-reg inputs (alt-min): %w", err)
		}
		return &ModelRegInputs{
			BasisName:          basisName,
			MethodName:         methodName,
			ShadowFloorPath:    shadowPath,
			AltMinDiscountRate: altB.Discount.Rate,
			AltMinMortTable:    altMort,
			TabularFactor:      tabularFactor,
		}, nil
	}
	return nil, fmt.Errorf("model-reg inputs: %s has no method %q", libPath, methodName)
}

// LoadVm20Inputs assembles the VM-20 leg's inputs (PR-4): the DR recipe's
// NAER config, the NPR floor's prescribed basis (resolved through the
// product's [[valuation_bases]], the engine's own binding), and the
// prescribed bundle's discount + mortality. Engine components are filled by
// the caller from ReadReserveComponents per basis.
func LoadVm20Inputs(dataDir string, cfg *WorkbookConfig, drBasis, srBasis, reportedBasis string) (*Vm20Inputs, error) {
	var pg productGuaranteedFile
	productPath := filepath.Join(dataDir, "products", cfg.ProductKey+".toml")
	if _, err := toml.DecodeFile(productPath, &pg); err != nil {
		return nil, fmt.Errorf("vm20 inputs: parse product %s: %w", productPath, err)
	}
	methodFor := func(basis string) (string, error) {
		for _, vb := range pg.ValuationBases {
			if vb.Name == basis {
				if vb.Method == "" {
					return "", fmt.Errorf("vm20 inputs: basis %q declares no method", basis)
				}
				return vb.Method, nil
			}
		}
		return "", fmt.Errorf("vm20 inputs: product %s has no valuation basis %q", productPath, basis)
	}
	drMethod, err := methodFor(drBasis)
	if err != nil {
		return nil, err
	}
	srMethod, err := methodFor(srBasis)
	if err != nil {
		return nil, err
	}

	libPath := filepath.Join(dataDir, "valuation-methods", "library.toml")
	var lib methodsLibraryFile
	if _, err := toml.DecodeFile(libPath, &lib); err != nil {
		return nil, fmt.Errorf("vm20 inputs: parse %s: %w", libPath, err)
	}
	v := &Vm20Inputs{
		DrBasisName:       drBasis,
		SrBasisName:       srBasis,
		ReportedBasisName: reportedBasis,
	}
	prescribedName, drPremium := "", ""
	found := false
	for _, m := range lib.Methods {
		if m.Name != drMethod {
			continue
		}
		found = true
		drPremium = m.Recipe.GuaranteedPolicyPremium
		basis := m.Recipe.ProjectionBasis
		if basis == "" {
			basis = "guaranteed"
		}
		if basis != "guaranteed" && basis != "current" {
			return nil, fmt.Errorf("vm20 inputs: method %s projection_basis %q — the sheet transcribes \"guaranteed\" or \"current\"",
				drMethod, basis)
		}
		v.ProjectionBasis = basis
		if nge := m.Recipe.NgeCrediting; nge != nil {
			if nge.LagMonths != 0 {
				return nil, fmt.Errorf("vm20 inputs: method %s nge_crediting.lag_months = %d — the sheet transcribes lag_months = 0",
					drMethod, nge.LagMonths)
			}
			ts := nge.TargetSpread
			v.NgeTargetSpread = &ts
		}
		unbound := true
		for _, p := range m.Recipe.Projections.Paths {
			if p.ScenarioID != "" || p.ScenarioSet != "" {
				unbound = false
				break
			}
		}
		vp := m.Recipe.ValuationPremium
		strat := vp.NaerConfig.ReinvestmentStrategy.Kind
		stratOK := strat == "constant" || (strat == "multi_tenor_rollover" && unbound)
		if vp.Kind != "cash_flow_method" || !vp.DiscountAtNaer || !stratOK {
			return nil, fmt.Errorf("vm20 inputs: method %s valuation_premium is not an unbound flat-NAER cash-flow method the sheet transcribes (kind %q, naer %v, strategy %q, unbound %v)",
				drMethod, vp.Kind, vp.DiscountAtNaer, strat, unbound)
		}
		v.NaerStrategy = strat
		v.NaerGrossYield = vp.NaerConfig.GrossYield
		v.NaerDefaultCharge = vp.NaerConfig.DefaultCharge
		v.NaerExpenseCharge = vp.NaerConfig.ExpenseCharge
		for _, fl := range m.Recipe.Floors.Stack {
			if fl.Kind == "net_premium_reserve" {
				prescribedName = fl.Config.PrescribedBasis
			}
		}
		if prescribedName == "" {
			return nil, fmt.Errorf("vm20 inputs: method %s floor stack has no net_premium_reserve floor", drMethod)
		}
	}
	if !found {
		return nil, fmt.Errorf("vm20 inputs: %s has no method %q", libPath, drMethod)
	}
	srFound := false
	for _, m := range lib.Methods {
		if m.Name != srMethod {
			continue
		}
		srFound = true
		if m.Recipe.Aggregation.Kind != "cte" || m.Recipe.Aggregation.Level <= 0 {
			return nil, fmt.Errorf("vm20 inputs: SR method %s aggregation is %q/%v — the sheet transcribes CTE",
				srMethod, m.Recipe.Aggregation.Kind, m.Recipe.Aggregation.Level)
		}
		v.CteLevel = m.Recipe.Aggregation.Level
	}
	if !srFound {
		return nil, fmt.Errorf("vm20 inputs: %s has no method %q", libPath, srMethod)
	}

	prescribedBundle := ""
	for _, vb := range pg.ValuationBases {
		if vb.Name == prescribedName {
			prescribedBundle = vb.AssumptionSet
			break
		}
	}
	if prescribedBundle == "" {
		return nil, fmt.Errorf("vm20 inputs: product %s has no valuation basis %q (the NPR prescribed binding)", productPath, prescribedName)
	}
	pb, pMort, err := loadReserveBundle(dataDir, prescribedBundle, cfg)
	if err != nil {
		return nil, fmt.Errorf("vm20 inputs (prescribed): %w", err)
	}
	v.PrescribedDiscountRate = pb.Discount.Rate
	v.PrescribedMortTable = pMort

	// The vm20 reprojection's lapse decrement (the DR/SR bases share the
	// prescribed bundle on the golden), bundle adjustments applied — see
	// the LapseTable field note.
	if pb.Behavior.Lapse.Base.Table == "" {
		return nil, fmt.Errorf("vm20 inputs: bundle %s has no [behavior.lapse.base].table — the DR reprojection transcribes its lapse decrement", prescribedBundle)
	}
	v.LapseTable, err = loadReserveLapse(dataDir, pb, cfg)
	if err != nil {
		return nil, err
	}

	// The DR basis's own bundle carries the expense the walk books.
	drBundle := ""
	for _, vb := range pg.ValuationBases {
		if vb.Name == drBasis {
			drBundle = vb.AssumptionSet
		}
	}
	drPath := filepath.Join(dataDir, "assumptions", "use-cases", drBundle+".toml")
	var db reserveBundleFile
	if _, err := toml.DecodeFile(drPath, &db); err != nil {
		return nil, fmt.Errorf("vm20 inputs: parse DR bundle %s: %w", drPath, err)
	}
	if v.Expense, err = vm20Expense(drPath, &db); err != nil {
		return nil, err
	}

	// Reserves honour no-lapse guarantees: a guaranteed policy's
	// reprojection pays the recipe's guaranteed_policy_premium.
	if g := pg.EnhancedNoLapseGuarantee; g != nil && g.Enabled {
		return nil, fmt.Errorf("vm20 inputs: product %s carries the enhanced no-lapse guarantee; the DR walk transcribes the basic guarantee's keep-in-force premium only", productPath)
	}
	if g := pg.BasicNoLapseGuarantee; g != nil {
		mmp := cfg.MinimumMonthlyPremium
		if mmp <= 0 && g.MinimumMonthlyPremiumTable != "" {
			rate, err := basicNlgRate(dataDir, g.MinimumMonthlyPremiumTable, cfg)
			if err != nil {
				return nil, err
			}
			mmp = rate * cfg.SpecifiedAmount / 1000.0
		}
		// No MMP from the policy or the product table: the engine attaches
		// no guarantee (BasicNlgState::for_policy), so the planned premium.
		if mmp > 0 {
			switch drPremium {
			case "keep_in_force":
				v.KeepInForce = true
				v.BasicNlgMonths = g.PeriodMonths
				v.MinimumMonthlyPremium = mmp
			case "gmp":
				return nil, fmt.Errorf("vm20 inputs: method %s pays the GMP on a guaranteed policy; the DR walk transcribes keep_in_force only", drMethod)
			default:
				return nil, fmt.Errorf("vm20 inputs: method %s states guaranteed_policy_premium %q", drMethod, drPremium)
			}
		}
	}
	return v, nil
}

// loadReserveLapse reads a bundle's lapse rate table (per-1000 annual
// rates, keyed (Issue_Age, Policy_Year) — decrement/lapse.rs @192: /1000
// clamped to [0, 1]) for the policy's issue age, applies the bundle's
// [behavior.lapse.base] adjustments in declaration order (the engine
// PREBAKES them — lapse_adjustments_from_configs supports overall_factor
// and additive_constant), and zero-fills beyond coverage (base_rate
// unwrap_or(0.0)) to the maturity horizon.
func loadReserveLapse(dataDir string, pb *reserveBundleFile, cfg *WorkbookConfig) ([]AgeRate, error) {
	table := pb.Behavior.Lapse.Base.Table
	csvPath := filepath.Join(dataDir, "tables", "lapse", table+".csv")
	rows, header, err := readCSV(csvPath)
	if err != nil {
		return nil, err
	}
	col := indexColumns(header)
	for _, name := range []string{"Issue_Age", "Policy_Year", "Rate"} {
		if _, ok := col[name]; !ok {
			return nil, fmt.Errorf("vm20 inputs: lapse table %s missing column %q", csvPath, name)
		}
	}
	byYear := map[int]float64{}
	for _, row := range rows {
		age, err := strconv.Atoi(row[col["Issue_Age"]])
		if err != nil || age != cfg.IssueAge {
			continue
		}
		year, err := strconv.Atoi(row[col["Policy_Year"]])
		if err != nil {
			return nil, fmt.Errorf("vm20 inputs: lapse %s Policy_Year %q: %w", csvPath, row[col["Policy_Year"]], err)
		}
		rate, err := strconv.ParseFloat(row[col["Rate"]], 64)
		if err != nil {
			return nil, fmt.Errorf("vm20 inputs: lapse %s Rate %q: %w", csvPath, row[col["Rate"]], err)
		}
		byYear[year] = min(max(rate/1000.0, 0.0), 1.0)
	}
	if len(byYear) == 0 {
		return nil, fmt.Errorf("vm20 inputs: lapse %s has no rows for issue age %d", csvPath, cfg.IssueAge)
	}
	for _, adj := range pb.Behavior.Lapse.Base.Adjustments {
		switch adj.Type {
		case "overall_factor":
			for y, r := range byYear {
				byYear[y] = r * adj.Value
			}
		case "additive_constant":
			for y, r := range byYear {
				byYear[y] = r + adj.Value
			}
		default:
			return nil, fmt.Errorf("vm20 inputs: unsupported lapse adjustment type %q — author it before building the sheet (engine: lapse_adjustments_from_configs)", adj.Type)
		}
	}
	horizonYears := cfg.MaturityAge - cfg.IssueAge
	out := make([]AgeRate, 0, horizonYears)
	for y := 1; y <= horizonYears; y++ {
		out = append(out, AgeRate{Age: y, Rate: byYear[y]}) // zero beyond coverage
	}
	return out, nil
}

// loadReserveBundle parses one assumption bundle and its adjusted mortality
// table (shared by the statutory and alt-min bases).
func loadReserveBundle(dataDir, bundleID string, cfg *WorkbookConfig) (*reserveBundleFile, []AgeRate, error) {
	bundlePath := filepath.Join(dataDir, "assumptions", "use-cases", bundleID+".toml")
	var b reserveBundleFile
	if _, err := toml.DecodeFile(bundlePath, &b); err != nil {
		return nil, nil, fmt.Errorf("reserve inputs: parse bundle %s: %w", bundlePath, err)
	}
	if b.Discount.Rate <= 0 {
		return nil, nil, fmt.Errorf("reserve inputs: bundle %s has no [discount].rate", bundlePath)
	}
	if b.Mortality.Table == "" {
		return nil, nil, fmt.Errorf("reserve inputs: bundle %s has no [mortality].table", bundlePath)
	}
	mort, err := loadReserveMortality(dataDir, &b, cfg)
	if err != nil {
		return nil, nil, err
	}
	return &b, mort, nil
}

// loadReserveMortality reads the bundle's mortality CSV for the policy's
// issue age, applies the bundle adjustments (overall factors multiply-first,
// then policy-year offsets — the engine's MultiplicativeFirst default), and
// omega-fills q = 1.0 beyond coverage to the maturity horizon. The final
// [0, 1] clamp mirrors the engine's lookup clamp
// (MortalityTable::base_rate, mortality/base_table.rs @181) — load-bearing
// for the alt-min uplift (×1.50 exceeds 1.0 at high attained ages).
func loadReserveMortality(dataDir string, b *reserveBundleFile, cfg *WorkbookConfig) ([]AgeRate, error) {
	csvPath := filepath.Join(dataDir, "tables", "mortality", b.Mortality.Table,
		strings.ToLower(cfg.Gender)+"_"+strings.ToLower(cfg.RiskClass)+".csv")
	rows, header, err := readCSV(csvPath)
	if err != nil {
		return nil, err
	}
	col := indexColumns(header)
	for _, name := range []string{"Issue_Age", "Duration", "Rate"} {
		if _, ok := col[name]; !ok {
			return nil, fmt.Errorf("reserve inputs: mortality table %s missing column %q", csvPath, name)
		}
	}

	factor := 1.0
	type offset struct {
		year int
		add  float64
	}
	var offsets []offset
	for _, adj := range b.Mortality.Adjustments {
		switch adj.Type {
		case "overall_factor":
			factor *= adj.Value
		case "policy_year_offsets":
			for _, pair := range adj.Offsets {
				if len(pair) == 2 {
					offsets = append(offsets, offset{year: int(pair[0]), add: pair[1]})
				}
			}
		default:
			return nil, fmt.Errorf("reserve inputs: unsupported mortality adjustment type %q — author it before building the sheet", adj.Type)
		}
	}

	byYear := map[int]float64{}
	maxYear := 0
	for _, row := range rows {
		age, err := strconv.Atoi(row[col["Issue_Age"]])
		if err != nil || age != cfg.IssueAge {
			continue
		}
		dur, err := strconv.Atoi(row[col["Duration"]])
		if err != nil {
			return nil, fmt.Errorf("reserve inputs: mortality %s Duration %q: %w", csvPath, row[col["Duration"]], err)
		}
		rate, err := strconv.ParseFloat(row[col["Rate"]], 64)
		if err != nil {
			return nil, fmt.Errorf("reserve inputs: mortality %s Rate %q: %w", csvPath, row[col["Rate"]], err)
		}
		byYear[dur] = rate
		if dur > maxYear {
			maxYear = dur
		}
	}
	if len(byYear) == 0 {
		return nil, fmt.Errorf("reserve inputs: mortality %s has no rows for issue age %d", csvPath, cfg.IssueAge)
	}

	horizonYears := cfg.MaturityAge - cfg.IssueAge
	out := make([]AgeRate, 0, horizonYears)
	for y := 1; y <= horizonYears; y++ {
		base, ok := byYear[y]
		if !ok {
			// Omega clamp: past coverage the engine forces q = 1.0.
			out = append(out, AgeRate{Age: y, Rate: 1.0})
			continue
		}
		q := base * factor
		for _, o := range offsets {
			if o.year == y {
				q += o.add
			}
		}
		if q > 1.0 {
			q = 1.0
		}
		out = append(out, AgeRate{Age: y, Rate: q})
	}
	return out, nil
}
