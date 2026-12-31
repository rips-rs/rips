package auditworkbook

// config.go — T-010: the workbook's Assumptions-sheet inputs, read verbatim
// from the same repo sources the engine reads (no copies, no re-derivation).
//
// Sources for a vanilla UL golden policy:
//   - run config JSON (data/sample_runs/*.json): product key, contract file,
//     premium_factor, credited_rate_override, projection_months
//   - contract CSV (data/contracts/*.csv): Gender, Risk_Class, Issue_Age,
//     Face_Amount
//   - product TOML (data/products/<product>.toml): default_premium_mode,
//     guaranteed_interest_rate, charges (policy_fee, premium_load, unit_load
//     schedule). The unit-load charge uses its INLINE schedule — verified on
//     golden run 8dded0be that the engine charges 0.35/0.30/0.25 per thousand
//     (hold-last), not the unit_load.csv rate-table values.
//   - COI CSV (data/tables/coi/<gender>_<class>.csv): select-at-issue rates
//     keyed (Issue_Age, Policy_Year); filtered to the policy's issue age and
//     re-keyed by attained age (= issue_age + policy_year - 1) to match the
//     registry's COI_Table VLOOKUP.
//   - corridor CSV (data/tables/corridor/corridor_factors.csv): GPT
//     applicable percentages keyed by attained age.

import (
	"encoding/csv"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/BurntSushi/toml"
)

// AgeRate is one (attained_age, rate) row of a workbook lookup table.
type AgeRate struct {
	Age  int
	Rate float64
}

// WorkbookConfig carries every Assumptions-sheet scalar and table the MVP
// registry's templates reference by defined name.
type WorkbookConfig struct {
	// Policy (contract CSV).
	Gender          string
	RiskClass       string
	IssueAge        int
	SpecifiedAmount float64
	// MinimumMonthlyPremium is the policy's own basic-guarantee Minimum
	// Monthly Premium (contract column minimum_monthly_premium); 0 when the
	// contract states none and the product table applies.
	MinimumMonthlyPremium float64
	// DbOption is the product's UL death benefit type, for display
	// ("A (level)"; the workbook errors on any other option).
	DbOption string

	// Premium. AnnualPremium = SpecifiedAmount × premium_factor when the contract has no
	// premium column (mirrors alm_setup.rs). InitialAV = 0 for new business:
	// the engine opens plain-UL NB at zero AV and month 1's ApplyPremium
	// collects the issue-date premium (fix/premium-issue-collection).
	AnnualPremium float64
	PremiumMode   int
	InitialAV     float64

	// Charges (product TOML, current basis).
	PremiumLoadPct   float64   // premium_load: PercentOfPremium, per premium
	PolicyFee        float64   // policy_fee: flat, annual (month 1 of each policy year)
	UnitLoadSchedule []float64 // unit_load: per-thousand monthly, per policy year, hold-last

	// Rates (annual effective). CreditedRate comes from the run config's
	// credited_rate_override (percent, e.g. 4.5); GuaranteedRate from the
	// product's guaranteed_interest_rate (decimal, e.g. 0.04).
	CreditedRate   float64
	GuaranteedRate float64

	// Lookup tables, keyed by attained age.
	COITable []AgeRate // annual per-1000 COI rates for this policy's sex/class/issue age
	GPTTable []AgeRate // GPT corridor factors

	// Surrender mechanics (workbook-solve-for T-120).
	SurrenderSchedule []float64 // pct-of-BOM-AV by policy year; ZERO beyond the schedule (not hold-last)
	LoanBalance       float64   // policy loan balance (0 for the golden new-business policy)
	MaturityAge       int       // product maturity age (engine default 121 when the TOML omits it)
	ResidualTol       float64   // solve residual tolerance (DEC-105 default $5, overridable on the sheet)

	// Solve extension (workbook-solve-for). Nil = no Solve / Solve-Projection
	// sheets (a run without the SolveToMaturity strategy). Set by the caller
	// from the run's solved_endowment_premium trace record.
	Solve *SolveInputs

	// Reserve extension (workbook-reserve-validation). Nil = no reserve
	// sheets (a run without inner-loop reserve bases). Built by
	// LoadReserveInputs + the caller-supplied engine components.
	Reserve *ReserveInputs

	// Provenance.
	ProductKey       string
	ProjectionMonths int
}

// SolveInputs carries the engine's solved endowment premium into the Solve
// sheets. The value seeds the SolvePremium what-if input and is pinned as the
// SolvedPremium reference cell.
type SolveInputs struct {
	SolvedPremium float64
}

// SolveMonths returns the solve horizon T = maturity month count from issue —
// the engine's trial-projection horizon (maturity_age×12 − issue_age×12),
// independent of the run's reporting horizon.
func (c *WorkbookConfig) SolveMonths() int {
	return (c.MaturityAge - c.IssueAge) * 12
}

// runConfigFile is the subset of the engine run-config JSON T-010 needs.
// Pointer types mirror Rust serde defaults (`projection_months = 120`,
// `premium_factor = 0.01`) so partial run-config JSON files resolve
// identically to rips-engine (#630 CFG-01).
type runConfigFile struct {
	Products             []string `json:"products"`
	ContractFile         string   `json:"contract_file"`
	ProjectionMonths     *int     `json:"projection_months"`
	PremiumFactor        *float64 `json:"premium_factor"`
	CreditedRateOverride *float64 `json:"credited_rate_override"`
}

// productFile is the subset of the product TOML T-010 needs.
type productFile struct {
	// MaturityAge is a ROOT-level key in the engine's product schema
	// (flexible-engine product_config.rs `ProductConfigFile.maturity_age`;
	// docs/products/product_toml_reference.md "Root-level keys"). It was
	// read from [product] here until the maturity golden showed the
	// workbook silently falling back to 121 for ul_maturity_demo (maturity
	// 95) — a 672-month horizon on every maturity-horizon sheet. Root wins;
	// the [product] placement is kept only as a fallback.
	MaturityAge int `toml:"maturity_age"`
	Product     struct {
		GuaranteedInterestRate float64 `toml:"guaranteed_interest_rate"`
		MaturityAge            int     `toml:"maturity_age"`
	} `toml:"product"`
	Constraints struct {
		DefaultPremiumMode int    `toml:"default_premium_mode"`
		DefaultDbOption    string `toml:"default_db_option"`
	} `toml:"constraints"`
	Charges []struct {
		Name     string    `toml:"name"`
		Amount   float64   `toml:"amount"`
		Schedule []float64 `toml:"schedule"`
	} `toml:"charges"`
	SurrenderSchedule struct {
		IsPercentage bool      `toml:"is_percentage"`
		Charges      []float64 `toml:"charges"`
	} `toml:"surrender_schedule"`
}

// LoadWorkbookConfig reads the golden policy's Assumptions-sheet inputs.
// dataDir is the engine data directory (the repo's data/); runConfigPath is
// the run-config JSON (absolute, or relative to the caller's cwd).
func LoadWorkbookConfig(dataDir, runConfigPath string) (*WorkbookConfig, error) {
	rc, err := loadRunConfig(runConfigPath)
	if err != nil {
		return nil, err
	}
	if len(rc.Products) != 1 {
		return nil, fmt.Errorf("workbook config: run config must name exactly one product, got %d", len(rc.Products))
	}
	projMonths := 120
	if rc.ProjectionMonths != nil {
		projMonths = *rc.ProjectionMonths
	}
	if projMonths <= 0 {
		return nil, fmt.Errorf("workbook config: projection_months must be > 0, got %d", projMonths)
	}
	cfg := &WorkbookConfig{
		ProductKey:       rc.Products[0],
		ProjectionMonths: projMonths,
	}
	if rc.CreditedRateOverride == nil {
		return nil, fmt.Errorf("workbook config: run config has no credited_rate_override; the MVP workbook requires a deterministic credited rate")
	}
	cfg.CreditedRate = *rc.CreditedRateOverride / 100.0

	explicitPremium, err := loadContract(filepath.Join(dataDir, rc.ContractFile), cfg)
	if err != nil {
		return nil, err
	}
	// Mirrors projection.rs: an explicit contract premium wins over
	// face × premium_factor (default 0.01 when omitted).
	premFactor := 0.01
	if rc.PremiumFactor != nil {
		premFactor = *rc.PremiumFactor
	}
	cfg.AnnualPremium = cfg.SpecifiedAmount * premFactor
	if explicitPremium > 0 {
		cfg.AnnualPremium = explicitPremium
	}

	if err := loadProduct(filepath.Join(dataDir, "products", cfg.ProductKey+".toml"), cfg); err != nil {
		return nil, err
	}
	cfg.InitialAV = 0.0 // new business opens at zero AV; issue premium arrives via month 1

	coiPath := filepath.Join(dataDir, "tables", "coi",
		strings.ToLower(cfg.Gender)+"_"+strings.ToLower(cfg.RiskClass)+".csv")
	cfg.COITable, err = loadCOITable(coiPath, cfg.IssueAge)
	if err != nil {
		return nil, err
	}

	cfg.GPTTable, err = loadAgeRateCSV(filepath.Join(dataDir, "tables", "corridor", "corridor_factors.csv"))
	if err != nil {
		return nil, err
	}
	return cfg, nil
}

func loadRunConfig(path string) (*runConfigFile, error) {
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("workbook config: read run config: %w", err)
	}
	var rc runConfigFile
	if err := json.Unmarshal(b, &rc); err != nil {
		return nil, fmt.Errorf("workbook config: parse run config %s: %w", path, err)
	}
	return &rc, nil
}

// loadContract reads the single golden contract row. More than one data row is
// an error: the MVP workbook demonstrates exactly one policy. Both engine
// contract formats are supported: the legacy new-business format
// (Gender,Risk_Class,Issue_Age,Face_Amount) and the inforce format
// (policy_id,…,issue_age,gender,risk_class,face_amount,annual_premium,…).
// An explicit annual_premium column, when present and positive, is returned
// so LoadWorkbookConfig can prefer it over face × premium_factor (mirrors
// projection.rs: cref.annual_premium > 0 wins).
func loadContract(path string, cfg *WorkbookConfig) (explicitPremium float64, err error) {
	rows, header, err := readCSV(path)
	if err != nil {
		return 0, err
	}
	if len(rows) != 1 {
		return 0, fmt.Errorf("workbook config: contract file %s must hold exactly one policy, got %d rows", path, len(rows))
	}
	col := indexColumns(header)
	row := rows[0]
	get := func(names ...string) (string, error) {
		for _, name := range names {
			if i, ok := col[name]; ok && i < len(row) {
				return row[i], nil
			}
		}
		return "", fmt.Errorf("workbook config: contract file %s missing column %q", path, names[0])
	}
	if cfg.Gender, err = get("Gender", "gender"); err != nil {
		return 0, err
	}
	if cfg.RiskClass, err = get("Risk_Class", "risk_class"); err != nil {
		return 0, err
	}
	ageStr, err := get("Issue_Age", "issue_age")
	if err != nil {
		return 0, err
	}
	if cfg.IssueAge, err = strconv.Atoi(ageStr); err != nil {
		return 0, fmt.Errorf("workbook config: contract Issue_Age %q: %w", ageStr, err)
	}
	faceStr, err := get("Face_Amount", "face_amount")
	if err != nil {
		return 0, err
	}
	if cfg.SpecifiedAmount, err = strconv.ParseFloat(faceStr, 64); err != nil {
		return 0, fmt.Errorf("workbook config: contract Face_Amount %q: %w", faceStr, err)
	}
	if premStr, err := get("annual_premium"); err == nil {
		if p, err := strconv.ParseFloat(premStr, 64); err == nil {
			explicitPremium = p
		}
	}
	if mmpStr, err := get("minimum_monthly_premium"); err == nil && strings.TrimSpace(mmpStr) != "" {
		if cfg.MinimumMonthlyPremium, err = strconv.ParseFloat(mmpStr, 64); err != nil {
			return 0, fmt.Errorf("workbook config: contract minimum_monthly_premium %q: %w", mmpStr, err)
		}
	}
	return explicitPremium, nil
}

func loadProduct(path string, cfg *WorkbookConfig) error {
	var p productFile
	if _, err := toml.DecodeFile(path, &p); err != nil {
		return fmt.Errorf("workbook config: parse product %s: %w", path, err)
	}
	if p.Constraints.DefaultPremiumMode < 1 {
		return fmt.Errorf("workbook config: product %s has no default_premium_mode", path)
	}
	cfg.PremiumMode = p.Constraints.DefaultPremiumMode
	cfg.GuaranteedRate = p.Product.GuaranteedInterestRate

	// UL death benefit type (actuary terminology request): displayed on the
	// Assumptions sheet as product information. The registry's
	// death_benefit template is authored for Option A (level: DB =
	// max(specified amount, corridor×AV) — DbOption::LevelA, the engine
	// default), so any other option is a hard error rather than a silently
	// mis-shaped workbook.
	switch p.Constraints.DefaultDbOption {
	case "", "LevelA":
		cfg.DbOption = "A (level)"
	default:
		return fmt.Errorf("workbook config: product %s default_db_option = %q — the workbook's death_benefit formula models Option A (LevelA) only",
			path, p.Constraints.DefaultDbOption)
	}

	// Surrender mechanics (workbook-solve-for T-120). The registry's
	// surrender_charge template only supports the percentage form (the
	// only form ul_standard uses); a dollar schedule is a hard error rather
	// than a silently wrong workbook.
	if len(p.SurrenderSchedule.Charges) > 0 && !p.SurrenderSchedule.IsPercentage {
		return fmt.Errorf("workbook config: product %s surrender_schedule is not percentage-based; the workbook's surrender_charge formula supports only is_percentage = true", path)
	}
	cfg.SurrenderSchedule = p.SurrenderSchedule.Charges
	cfg.MaturityAge = p.MaturityAge
	if cfg.MaturityAge == 0 {
		cfg.MaturityAge = p.Product.MaturityAge // legacy placement; the engine ignores it
	}
	if cfg.MaturityAge == 0 {
		cfg.MaturityAge = 121 // engine default (flexible-engine product.rs @182, 2001 CSO limiting age)
	}
	cfg.ResidualTol = 5.0 // DEC-105 default; overridable on the Assumptions sheet
	for _, c := range p.Charges {
		switch c.Name {
		case "policy_fee":
			cfg.PolicyFee = c.Amount
		case "premium_load":
			cfg.PremiumLoadPct = c.Amount
		case "unit_load":
			if len(c.Schedule) > 0 {
				cfg.UnitLoadSchedule = c.Schedule
			} else {
				cfg.UnitLoadSchedule = []float64{c.Amount}
			}
		}
	}
	var missing []string
	if cfg.PolicyFee == 0 {
		missing = append(missing, "policy_fee")
	}
	if cfg.PremiumLoadPct == 0 {
		missing = append(missing, "premium_load")
	}
	if len(cfg.UnitLoadSchedule) == 0 {
		missing = append(missing, "unit_load")
	}
	if len(missing) > 0 {
		return fmt.Errorf("workbook config: product %s missing charges: %s", path, strings.Join(missing, ", "))
	}
	return nil
}

// loadCOITable filters the select-at-issue COI CSV (Issue_Age, Policy_Year,
// Rate) to one issue age and re-keys by attained age so the registry's
// VLOOKUP({att_age}, COI_Table, 2) resolves. Requires a contiguous policy-year
// run starting at 1 — a gap would silently shift every later rate.
func loadCOITable(path string, issueAge int) ([]AgeRate, error) {
	rows, header, err := readCSV(path)
	if err != nil {
		return nil, err
	}
	col := indexColumns(header)
	for _, name := range []string{"Issue_Age", "Policy_Year", "Rate"} {
		if _, ok := col[name]; !ok {
			return nil, fmt.Errorf("workbook config: COI table %s missing column %q", path, name)
		}
	}
	var out []AgeRate
	for _, row := range rows {
		age, err := strconv.Atoi(row[col["Issue_Age"]])
		if err != nil || age != issueAge {
			continue
		}
		py, err := strconv.Atoi(row[col["Policy_Year"]])
		if err != nil {
			return nil, fmt.Errorf("workbook config: COI table %s Policy_Year %q: %w", path, row[col["Policy_Year"]], err)
		}
		rate, err := strconv.ParseFloat(row[col["Rate"]], 64)
		if err != nil {
			return nil, fmt.Errorf("workbook config: COI table %s Rate %q: %w", path, row[col["Rate"]], err)
		}
		out = append(out, AgeRate{Age: issueAge + py - 1, Rate: rate})
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("workbook config: COI table %s has no rows for issue age %d", path, issueAge)
	}
	for i, r := range out {
		if want := issueAge + i; r.Age != want {
			return nil, fmt.Errorf("workbook config: COI table %s policy years not contiguous at attained age %d (want %d)", path, r.Age, want)
		}
	}
	return out, nil
}

// loadAgeRateCSV reads a two-column (Attained_Age, Rate) CSV.
func loadAgeRateCSV(path string) ([]AgeRate, error) {
	rows, header, err := readCSV(path)
	if err != nil {
		return nil, err
	}
	col := indexColumns(header)
	for _, name := range []string{"Attained_Age", "Rate"} {
		if _, ok := col[name]; !ok {
			return nil, fmt.Errorf("workbook config: table %s missing column %q", path, name)
		}
	}
	out := make([]AgeRate, 0, len(rows))
	for _, row := range rows {
		age, err := strconv.Atoi(row[col["Attained_Age"]])
		if err != nil {
			return nil, fmt.Errorf("workbook config: table %s Attained_Age %q: %w", path, row[col["Attained_Age"]], err)
		}
		rate, err := strconv.ParseFloat(row[col["Rate"]], 64)
		if err != nil {
			return nil, fmt.Errorf("workbook config: table %s Rate %q: %w", path, row[col["Rate"]], err)
		}
		out = append(out, AgeRate{Age: age, Rate: rate})
	}
	return out, nil
}

func readCSV(path string) (rows [][]string, header []string, err error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, nil, fmt.Errorf("workbook config: open %s: %w", path, err)
	}
	defer f.Close()
	r := csv.NewReader(f)
	header, err = r.Read()
	if err != nil {
		return nil, nil, fmt.Errorf("workbook config: read header of %s: %w", path, err)
	}
	for {
		row, err := r.Read()
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, nil, fmt.Errorf("workbook config: read %s: %w", path, err)
		}
		rows = append(rows, row)
	}
	return rows, header, nil
}

func indexColumns(header []string) map[string]int {
	m := make(map[string]int, len(header))
	for i, h := range header {
		m[strings.TrimSpace(h)] = i
	}
	return m
}
