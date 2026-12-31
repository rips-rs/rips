package auditworkbook

import (
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The config loader reads the repo's live data files — the same sources the
// engine reads — so these tests double as the T-010 spot checks against the
// golden run's verified values (GOLDEN.md).

func repoData(t *testing.T) (dataDir, runConfig string) {
	t.Helper()
	dataDir = t.TempDir()
	for _, sub := range []string{
		"sample_runs",
		"contracts",
		"products",
		"valuation-methods",
		filepath.Join("assumptions", "use-cases"),
		filepath.Join("tables", "coi"),
		filepath.Join("tables", "coi_ulsg_guar"),
		filepath.Join("tables", "corridor"),
		filepath.Join("tables", "ul_standard_mmp"),
		filepath.Join("tables", "lapse"),
		filepath.Join("tables", "mortality", "2024_cso"),
	} {
		if err := os.MkdirAll(filepath.Join(dataDir, sub), 0o755); err != nil {
			t.Fatalf("mkdir %s: %v", sub, err)
		}
	}
	write := func(rel, body string) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(dataDir, rel), []byte(body), 0o600); err != nil {
			t.Fatalf("write %s: %v", rel, err)
		}
	}
	copyEngineKeep := func(rel string) {
		t.Helper()
		src, err := filepath.Abs(filepath.Join("..", "..", "..", "data", rel))
		if err != nil {
			t.Fatal(err)
		}
		b, err := os.ReadFile(src)
		if err != nil {
			t.Fatalf("read engine-keep %s: %v", rel, err)
		}
		write(rel, string(b))
	}

	copyEngineKeep(filepath.Join("tables", "corridor", "corridor_factors.csv"))
	copyEngineKeep(filepath.Join("valuation-methods", "library.toml"))

	runConfig = filepath.Join(dataDir, "sample_runs", "golden_audit_run.json")
	write(filepath.Join("sample_runs", "golden_audit_run.json"), `{
  "products": ["ul_standard"],
  "contract_file": "contracts/golden_audit_nb.csv",
  "projection_months": 240,
  "credited_rate_override": 4.5,
  "premium_factor": 0.0144
}`)
	write(filepath.Join("contracts", "golden_audit_nb.csv"),
		"policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n1,ul_standard,45,M,NS,250000,0,12,2025-01-01\n")

	write(filepath.Join("sample_runs", "golden_reserve_run.json"), `{
  "products": ["ul_reserve_demo"],
  "contract_file": "contracts/golden_reserve_nb.csv",
  "projection_months": 240,
  "credited_rate_override": 4.5,
  "premium_factor": 0.0
}`)
	write(filepath.Join("contracts", "golden_reserve_nb.csv"),
		"policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n1,ul_reserve_demo,45,M,NS,250000,3600,12,2025-01-01\n")

	write(filepath.Join("sample_runs", "golden_ulsg_run.json"), `{
  "products": ["ulsg_reserve_demo"],
  "contract_file": "contracts/ulsg_reserve_nb.csv",
  "projection_months": 240,
  "credited_rate_override": 4.5,
  "premium_factor": 0.0
}`)
	write(filepath.Join("contracts", "ulsg_reserve_nb.csv"),
		"policy_id,product_id,issue_age,gender,risk_class,face_amount,annual_premium,premium_mode,issue_date\n1,ulsg_reserve_demo,45,M,NS,250000,4800,12,2025-01-01\n")

	write(filepath.Join("products", "ul_standard.toml"), `
corridor_factors_table = "corridor_factors"
[product]
product_id = "UL_Synthetic_Audit"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04
[constraints]
issue_age = [20, 80]
face_amount = [25_000.0, 5_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12
[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"
[[charges]]
name = "premium_load"
amount = 0.05
frequency = "PerPremium"
basis = "PercentOfPremium"
[[charges]]
name = "unit_load"
amount = 0.25
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.35, 0.30, 0.25]
[[rate_table_mappings]]
role = "coi"
table = "coi"
`)

	write(filepath.Join("products", "ul_reserve_demo.toml"), `
corridor_factors_table = "corridor_factors"
[product]
product_id = "UL_Synthetic_ReserveDemo"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04
[constraints]
issue_age = [18, 80]
face_amount = [25_000.0, 10_000_000.0]
db_options = ["LevelA", "IncreasingB"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12
[[charges]]
name = "policy_fee"
amount = 120.0
frequency = "Annual"
basis = "Flat"
[[charges]]
name = "premium_load"
amount = 0.05
guaranteed_amount = 0.06
frequency = "PerPremium"
basis = "PercentOfPremium"
[[charges]]
name = "unit_load"
amount = 0.25
guaranteed_amount = 0.40
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.35, 0.30, 0.25]
guaranteed_schedule = [0.60, 0.55, 0.50, 0.45, 0.40]
[basic_no_lapse_guarantee]
period_months = 60
minimum_monthly_premium_table = "ul_standard_mmp"
[surrender_schedule]
is_percentage = true
charges = [0.10, 0.09, 0.08, 0.07, 0.06, 0.05, 0.04, 0.03, 0.02, 0.01]
[[rate_table_mappings]]
role = "coi"
table = "coi"
[[valuation_bases]]
name = "statutory_no_deficiency"
method = "ul_crvm_no_deficiency"
assumption_set = "ul_standard_statutory_2025Q1"
[[valuation_bases]]
name = "statutory_model_reg"
method = "ul_crvm_model_reg"
assumption_set = "ul_standard_statutory_2025Q1"
[[valuation_bases]]
name = "alt_min_1980_cso"
assumption_set = "ul_standard_altmin_2025Q1"
[[valuation_bases]]
name = "vm20_dr"
method = "vm20_deterministic_reserve"
assumption_set = "vm20_statutory_2025Q1"
[[valuation_bases]]
name = "vm20_sr"
method = "vm20_stochastic_reserve"
assumption_set = "vm20_statutory_2025Q1"
[[valuation_bases]]
name = "vm20_reported"
method = "vm20_reported_max_npr_dr_sr"
assumption_set = "vm20_statutory_2025Q1"
[[valuation_bases]]
name = "vm20_npr_2017_cso"
assumption_set = "vm20_statutory_2025Q1"
`)

	write(filepath.Join("products", "ulsg_reserve_demo.toml"), `
corridor_factors_table = "corridor_factors"
[product]
product_id = "ULSG_Synthetic_ReserveDemo"
product_code = "UL_BASIC"
coi_rate_convention = "Compound"
guaranteed_interest_rate = 0.04
[constraints]
issue_age = [25, 80]
face_amount = [50_000.0, 5_000_000.0]
db_options = ["LevelA"]
default_db_option = "LevelA"
premium_modes = [1, 12]
default_premium_mode = 12
[[charges]]
name = "policy_fee"
amount = 84.0
frequency = "Annual"
basis = "Flat"
[[charges]]
name = "premium_load"
amount = 0.03
guaranteed_amount = 0.04
frequency = "PerPremium"
basis = "PercentOfPremium"
[[charges]]
name = "unit_load"
amount = 0.15
guaranteed_amount = 0.25
frequency = "Monthly"
basis = "PerThousand"
schedule = [0.20, 0.18, 0.15]
guaranteed_schedule = [0.30, 0.28, 0.25]
[surrender_schedule]
is_percentage = true
charges = [0.08, 0.06, 0.04, 0.02, 0.01]
[[rate_table_mappings]]
role = "coi"
table = "coi"
basis = "Current"
[[rate_table_mappings]]
role = "coi"
table = "coi_ulsg_guar"
basis = "Guaranteed"
[[valuation_bases]]
name = "statutory_model_reg"
method = "ag38_section_8d_model_reg"
assumption_set = "ulsg_reserve_demo_statutory_2025Q1"
[[valuation_bases]]
name = "statutory_no_deficiency"
method = "ul_crvm_no_deficiency"
assumption_set = "ulsg_reserve_demo_statutory_2025Q1"
[[valuation_bases]]
name = "alt_min_1980_cso"
assumption_set = "ulsg_reserve_demo_altmin_2025Q1"
`)

	statBundle := func(id string) string {
		return fmt.Sprintf(`
bundle_id = %q
effective_start = "2025-01-01"
[discount]
rate = 0.0425
[inflation]
mode = "Flat"
rate = 0.0
[mortality]
table = "2024_cso"
[[mortality.adjustments]]
name = "Company Experience"
type = "overall_factor"
value = 0.92
[[mortality.adjustments]]
name = "Regulatory Margin"
type = "overall_factor"
value = 1.05
[[mortality.adjustments]]
name = "Selection Flat Extra"
type = "policy_year_offsets"
offsets = [[1, 0.002], [2, 0.001], [3, 0.0005]]
`, id)
	}
	altMinBundle := func(id string) string {
		return fmt.Sprintf(`
bundle_id = %q
effective_start = "2025-01-01"
[discount]
rate = 0.035
[inflation]
mode = "Flat"
rate = 0.0
[mortality]
table = "2024_cso"
[[mortality.adjustments]]
name = "AltMin Factor"
type = "overall_factor"
value = 1.50
`, id)
	}
	write(filepath.Join("assumptions", "use-cases", "ul_standard_statutory_2025Q1.toml"), statBundle("ul_standard_statutory_2025Q1"))
	write(filepath.Join("assumptions", "use-cases", "ulsg_reserve_demo_statutory_2025Q1.toml"), statBundle("ulsg_reserve_demo_statutory_2025Q1"))
	write(filepath.Join("assumptions", "use-cases", "ul_standard_altmin_2025Q1.toml"), altMinBundle("ul_standard_altmin_2025Q1"))
	write(filepath.Join("assumptions", "use-cases", "ulsg_reserve_demo_altmin_2025Q1.toml"), altMinBundle("ulsg_reserve_demo_altmin_2025Q1"))
	write(filepath.Join("assumptions", "use-cases", "vm20_statutory_2025Q1.toml"), `
bundle_id = "vm20_statutory_2025Q1"
effective_start = "2025-01-01"
[discount]
rate = 0.0425
[inflation]
mode = "Scenario"
base_date = "2025-01-01"
real_rate = 0.02
margin = 0.0025
[mortality]
table = "2024_cso"
[[mortality.adjustments]]
name = "Company Experience"
type = "overall_factor"
value = 0.92
[[mortality.adjustments]]
name = "VM-20 §9 Mortality Margin"
type = "overall_factor"
value = 1.05
[behavior.lapse.base]
table = "lapse_base"
[[behavior.lapse.base.adjustments]]
name = "VM-20 §9 Lapse Margin"
type = "overall_factor"
value = 0.85
[[expenses.categories]]
name = "maintenance"
deferrable = false
[expenses.categories.columns.per_policy]
inflate = true
anchor = "calendar"
stated = "CY(2025)"
[expenses.categories.columns.per_death]
inflate = true
anchor = "calendar"
stated = "CY(2025)"
[expenses.categories.columns.per_surrender]
inflate = true
anchor = "calendar"
stated = "CY(2025)"
[[expenses.categories.durations]]
from = 1
per_policy = 90.0
pct_paid_premium = 0.02
per_death = 450.0
per_surrender = 75.0
[[expenses.categories.adjustments]]
name = "VM-20 §9 Expense Margin"
type = "overall_factor"
value = 1.05
`)

	write(filepath.Join("tables", "coi", "m_ns.csv"), "Issue_Age,Policy_Year,Rate\n45,1,0.38\n45,2,0.50\n45,3,0.65\n")
	write(filepath.Join("tables", "coi_ulsg_guar", "m_ns.csv"), "Issue_Age,Policy_Year,Rate\n45,1,0.19\n45,2,0.25\n45,3,0.325\n")
	write(filepath.Join("tables", "ul_standard_mmp", "set.toml"), `
name = "ul_standard_mmp"
categorical = ["Gender", "Risk_Class"]
[[table]]
file = "m_ns.csv"
Gender = "M"
Risk_Class = "NS"
`)
	write(filepath.Join("tables", "ul_standard_mmp", "m_ns.csv"), "Issue_Age,Rate\n45,0.78\n")

	var lapseBuf, mortBuf strings.Builder
	lapseBuf.WriteString("Issue_Age,Policy_Year,Rate\n")
	mortBuf.WriteString("Issue_Age,Duration,Rate\n")
	for yr := 1; yr <= 75; yr++ {
		lr := 50.0
		if yr == 1 {
			lr = 132.5
		}
		fmt.Fprintf(&lapseBuf, "45,%d,%.1f\n", yr, lr)
		x := float64(45 + yr - 1)
		q := 1.0
		if yr < 75 {
			q = math.Min(0.0003+0.00012*math.Exp(0.096*(x-20.0)), 1.0)
		}
		fmt.Fprintf(&mortBuf, "45,%d,%.8f\n", yr, q)
	}
	write(filepath.Join("tables", "lapse", "lapse_base.csv"), lapseBuf.String())
	write(filepath.Join("tables", "mortality", "2024_cso", "m_ns.csv"), mortBuf.String())
	return dataDir, runConfig
}

func loadGolden(t *testing.T) *WorkbookConfig {
	t.Helper()
	dataDir, runConfig := repoData(t)
	cfg, err := LoadWorkbookConfig(dataDir, runConfig)
	if err != nil {
		t.Fatalf("LoadWorkbookConfig: %v", err)
	}
	return cfg
}

func TestGoldenScalars(t *testing.T) {
	cfg := loadGolden(t)
	approx := func(name string, got, want float64) {
		t.Helper()
		if math.Abs(got-want) > 1e-12 {
			t.Errorf("%s = %v, want %v", name, got, want)
		}
	}
	if cfg.Gender != "M" || cfg.RiskClass != "NS" || cfg.IssueAge != 45 {
		t.Errorf("policy = %s/%s/%d, want M/NS/45", cfg.Gender, cfg.RiskClass, cfg.IssueAge)
	}
	approx("SpecifiedAmount", cfg.SpecifiedAmount, 250000)
	approx("AnnualPremium", cfg.AnnualPremium, 3600) // 250000 × 0.0144
	if cfg.PremiumMode != 12 {
		t.Errorf("PremiumMode = %d, want 12", cfg.PremiumMode)
	}
	approx("InitialAV", cfg.InitialAV, 0) // NB opens at zero AV (fix/premium-issue-collection)
	approx("PremiumLoadPct", cfg.PremiumLoadPct, 0.05)
	approx("PolicyFee", cfg.PolicyFee, 120)
	approx("CreditedRate", cfg.CreditedRate, 0.045)
	approx("GuaranteedRate", cfg.GuaranteedRate, 0.04)
	if cfg.ProjectionMonths != 240 {
		t.Errorf("ProjectionMonths = %d, want 240", cfg.ProjectionMonths)
	}
	want := []float64{0.35, 0.30, 0.25}
	if len(cfg.UnitLoadSchedule) != len(want) {
		t.Fatalf("UnitLoadSchedule = %v, want %v", cfg.UnitLoadSchedule, want)
	}
	for i := range want {
		approx("UnitLoadSchedule", cfg.UnitLoadSchedule[i], want[i])
	}
}

// T-010 verify: COI values at three spot-checked ages match the CSV source.
// Attained 45/46/47 = policy years 1/2/3 of m_ns.csv issue age 45; the year-1
// rate 0.38/1000 was independently confirmed against the golden run's month-1
// COI charge (GOLDEN.md).
func TestGoldenCOITableSpotChecks(t *testing.T) {
	cfg := loadGolden(t)
	byAge := make(map[int]float64, len(cfg.COITable))
	for _, r := range cfg.COITable {
		byAge[r.Age] = r.Rate
	}
	for _, tc := range []struct {
		age  int
		rate float64
	}{{45, 0.38}, {46, 0.50}, {47, 0.65}} {
		got, ok := byAge[tc.age]
		if !ok {
			t.Errorf("COI table missing attained age %d", tc.age)
			continue
		}
		if math.Abs(got-tc.rate) > 1e-12 {
			t.Errorf("COI rate at %d = %v, want %v", tc.age, got, tc.rate)
		}
	}
	// The table must start at the issue age (registry lookups begin there).
	if cfg.COITable[0].Age != 45 {
		t.Errorf("COI table starts at %d, want 45", cfg.COITable[0].Age)
	}
}

// GPT corridor factor at 45 = 2.15 — confirmed against the golden run's
// month-1 corridor_factor trace value.
func TestGoldenGPTTableSpotChecks(t *testing.T) {
	cfg := loadGolden(t)
	for _, r := range cfg.GPTTable {
		if r.Age == 45 {
			if math.Abs(r.Rate-2.15) > 1e-12 {
				t.Errorf("GPT factor at 45 = %v, want 2.15", r.Rate)
			}
			return
		}
	}
	t.Error("GPT table missing attained age 45")
}

func TestLoadWorkbookConfig_PartialDefaultsAndZeroHorizonRejection(t *testing.T) {
	dataDir, _ := repoData(t)
	tmpDir := t.TempDir()

	// Omitted projection_months and premium_factor must resolve Rust's defaults
	// (120 months, 0.01 premium_factor) rather than zeroing out (#630 CFG-01).
	partialPath := filepath.Join(tmpDir, "partial.json")
	partialJSON := `{
		"products": ["ul_standard"],
		"contract_file": "contracts/golden_audit_nb.csv",
		"credited_rate_override": 4.5
	}`
	if err := os.WriteFile(partialPath, []byte(partialJSON), 0o600); err != nil {
		t.Fatalf("write partial.json: %v", err)
	}
	cfg, err := LoadWorkbookConfig(dataDir, partialPath)
	if err != nil {
		t.Fatalf("LoadWorkbookConfig(partial): %v", err)
	}
	if cfg.ProjectionMonths != 120 {
		t.Errorf("omitted projection_months = %d, want 120", cfg.ProjectionMonths)
	}
	if math.Abs(cfg.AnnualPremium-2500.0) > 1e-9 {
		t.Errorf("omitted premium_factor AnnualPremium = %v, want 2500.0 (250000 * 0.01)", cfg.AnnualPremium)
	}

	// Explicit projection_months = 0 must fail loudly rather than becoming 120.
	zeroPath := filepath.Join(tmpDir, "zero.json")
	zeroJSON := `{
		"products": ["ul_standard"],
		"contract_file": "contracts/golden_audit_nb.csv",
		"projection_months": 0,
		"credited_rate_override": 4.5
	}`
	if err := os.WriteFile(zeroPath, []byte(zeroJSON), 0o600); err != nil {
		t.Fatalf("write zero.json: %v", err)
	}
	if _, err := LoadWorkbookConfig(dataDir, zeroPath); err == nil || !strings.Contains(err.Error(), "projection_months") {
		t.Fatalf("expected explicit projection_months=0 error, got: %v", err)
	}
}
