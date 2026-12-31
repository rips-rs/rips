package catalog

import (
	"math"
	"testing"
)

// sampleRow returns a fully-populated tracePeriodRow with distinct values
// so a swapped column↔field mapping shows up as a value mismatch.
func sampleRow() tracePeriodRow {
	return tracePeriodRow{
		Month:                     3,
		BomAccountValue:           1000.0,
		BomInforce:                0.8,
		Premium:                   80.0,
		CoiCharge:                 16.0,
		ExpenseCharges:            8.0,
		InterestCredited:          4.5,
		DeathBenefit:              50000.0,
		DeathClaims:               120.0,
		SurrenderValue:            900.0,
		SurrenderBenefits:         30.0,
		EomAccountValue:           1040.0,
		EomInforce:                0.79,
		MortalityRate:             0.001,
		LapseRate:                 0.005,
		AvReleasedAtDeath:         1.1,
		AvReleasedAtLapse:         2.2,
		PresentValue:              950.0,
		NlgActive:                 1,
		LoanBalance:               200.0,
		LoanAdvanced:              10.0,
		LoanRepaid:                5.0,
		LoanInterest:              1.2,
		Overloan:                  0,
		MaturityBenefit:           0.0,
		WithdrawalAmount:          25.0,
		WithdrawalSurrenderCharge: 1.5,
		WithdrawalFee:             0.25,
		Tax7702Qualifies:          1,
		Tax7702Limit:              120000.0,
		Tax7702Actual:             80000.0,
		Tax7702Excess:             0.0,
		CvatDbIncrease:            300.0,
		LapsePreventionTopUp:      12.0,
	}
}

// wantFieldPhases is the pinned field → (phase, value-extractor) mapping.
// It must stay in lockstep with the JSONL emitters in
// actuarial-math/src/flexible/engine_trace.rs so CH-sourced and JSONL-sourced
// month views group identically.
var wantFieldPhases = map[string]string{
	"bom_account_value":           "State",
	"bom_inforce":                 "State",
	"mortality_rate":              "Assumption",
	"lapse_prevention_top_up":     "Assumption",
	"cvat_db_increase":            "EnforceTaxLimits",
	"premium":                     "ApplyPremium",
	"nlg_active":                  "EvaluateNlg",
	"expense_charges":             "DeductExpenses",
	"death_benefit":               "CalcDeathBenefit",
	"coi_charge":                  "DeductCoi",
	"interest_credited":           "CreditInterest",
	"death_claims":                "ApplyMortality",
	"av_released_at_death":        "ApplyMortality",
	"loan_balance":                "MaintainLoan",
	"loan_advanced":               "MaintainLoan",
	"loan_repaid":                 "MaintainLoan",
	"loan_interest":               "MaintainLoan",
	"overloan":                    "MaintainLoan",
	"withdrawal_amount":           "ProcessWithdrawal",
	"withdrawal_surrender_charge": "ProcessWithdrawal",
	"withdrawal_fee":              "ProcessWithdrawal",
	"surrender_value":             "CalcSurrenderValue",
	"tax_7702_qualifies":          "Evaluate7702",
	"tax_7702_limit":              "Evaluate7702",
	"tax_7702_actual":             "Evaluate7702",
	"tax_7702_excess":             "Evaluate7702",
	"lapse_rate_effective":        "ApplyLapse",
	"surrender_benefits":          "ApplyLapse",
	"av_released_at_lapse":        "ApplyLapse",
	"eom_account_value":           "RecordEom",
	"eom_inforce":                 "RecordEom",
	"present_value":               "RecordEom",
	"maturity_benefit":            "RecordEom",
	// Derived per-contract companions (pool / bom_inforce).
	"premium_per_contract":        "Assumption",
	"expense_charge_per_contract": "Assumption",
	"coi_charge_per_contract":     "DeductCoi",
}

func TestMonthlyPeriodRecordsFieldAndPhaseSet(t *testing.T) {
	row := sampleRow()
	recs := monthlyPeriodRecords("P1", row)

	got := make(map[string]CalculationRecord, len(recs))
	for _, r := range recs {
		if _, dup := got[r.Field]; dup {
			t.Errorf("field %q emitted twice for one row", r.Field)
		}
		got[r.Field] = r
	}

	for field, phase := range wantFieldPhases {
		r, ok := got[field]
		if !ok {
			t.Errorf("field %q missing from emitted records", field)
			continue
		}
		if r.Phase != phase {
			t.Errorf("field %q: phase %q, want %q", field, r.Phase, phase)
		}
		if r.Basis != DefaultBasis {
			t.Errorf("field %q: basis %q, want %q", field, r.Basis, DefaultBasis)
		}
		if r.Month != row.Month {
			t.Errorf("field %q: month %d, want %d", field, r.Month, row.Month)
		}
		if r.PolicyID != "P1" {
			t.Errorf("field %q: policy %q, want P1", field, r.PolicyID)
		}
	}
	for field := range got {
		if _, ok := wantFieldPhases[field]; !ok {
			t.Errorf("unexpected field %q emitted (not in the pinned mapping)", field)
		}
	}

	// premium_refund must never be emitted from the flat table: the CH column
	// is pool-level while the JSONL trace record of the same name is
	// per-contract (scale collision on the same key).
	if _, ok := got["premium_refund"]; ok {
		t.Error("premium_refund must not be emitted from policy_monthly_period")
	}

	// lapse_rate keeps its rename: DB column → lapse_rate_effective.
	if _, ok := got["lapse_rate"]; ok {
		t.Error(`raw "lapse_rate" emitted; the record field must be "lapse_rate_effective"`)
	}
}

func TestMonthlyPeriodRecordsValues(t *testing.T) {
	row := sampleRow()
	recs := monthlyPeriodRecords("P1", row)
	got := make(map[string]float64, len(recs))
	for _, r := range recs {
		got[r.Field] = r.Value
	}

	// Spot-check direct copies, including uint8 → float64 flags.
	if got["lapse_rate_effective"] != row.LapseRate {
		t.Errorf("lapse_rate_effective = %v, want %v", got["lapse_rate_effective"], row.LapseRate)
	}
	if got["tax_7702_qualifies"] != 1.0 {
		t.Errorf("tax_7702_qualifies = %v, want 1.0", got["tax_7702_qualifies"])
	}
	if got["overloan"] != 0.0 {
		t.Errorf("overloan = %v, want 0.0", got["overloan"])
	}
	if got["lapse_prevention_top_up"] != row.LapsePreventionTopUp {
		t.Errorf("lapse_prevention_top_up = %v, want %v", got["lapse_prevention_top_up"], row.LapsePreventionTopUp)
	}

	// Derived per-contract trio = pool / bom_inforce.
	wantDerived := map[string]float64{
		"premium_per_contract":        row.Premium / row.BomInforce,
		"expense_charge_per_contract": row.ExpenseCharges / row.BomInforce,
		"coi_charge_per_contract":     row.CoiCharge / row.BomInforce,
	}
	for field, want := range wantDerived {
		if math.Abs(got[field]-want) > 1e-12 {
			t.Errorf("%s = %v, want %v", field, got[field], want)
		}
	}
}

func TestMonthlyPeriodRecordsZeroInforceSuppressesDerived(t *testing.T) {
	row := sampleRow()
	row.BomInforce = 0
	recs := monthlyPeriodRecords("P1", row)
	for _, r := range recs {
		switch r.Field {
		case "premium_per_contract", "expense_charge_per_contract", "coi_charge_per_contract":
			t.Errorf("derived field %q emitted with bom_inforce = 0", r.Field)
		}
	}
}

func TestDedupeFlatRecords(t *testing.T) {
	flat := []CalculationRecord{
		{Month: 1, Field: "premium", Basis: DefaultBasis, Value: 80},
		{Month: 1, Field: "premium_per_contract", Basis: DefaultBasis, Value: 100},
		{Month: 2, Field: "premium", Basis: DefaultBasis, Value: 81},
	}
	exact := []CalculationRecord{
		// Shadows month 1's derived per-contract record with the engine's
		// exact value; month 2 and the pool-level premium stay flat-sourced.
		{Month: 1, Field: "premium_per_contract", Basis: DefaultBasis, Value: 100.0000001},
	}

	kept := dedupeFlatRecords(flat, exact)
	if len(kept) != 2 {
		t.Fatalf("kept %d records, want 2: %+v", len(kept), kept)
	}
	for _, r := range kept {
		if r.Month == 1 && r.Field == "premium_per_contract" {
			t.Error("shadowed flat record survived dedup")
		}
	}

	// No exact records → flat passes through untouched.
	same := dedupeFlatRecords(flat, nil)
	if len(same) != len(flat) {
		t.Errorf("dedup with no exact records dropped rows: %d of %d", len(same), len(flat))
	}
}
