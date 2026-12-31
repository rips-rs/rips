package jobs

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"sort"

	"github.com/BurntSushi/toml"
)

// ParseRunSetTOML decodes a TOML run-set config file into the same
// CreateRunSetRequest the JSON wire format and web form produce, so the
// downstream validate → resolveVariants → EnqueueRunSet pipeline is reused
// unchanged. This is the file-upload front door to run-set submission.
//
// Expected shape:
//
//	name = "mortality-sensitivity"
//
//	[base]
//	run_name        = "2026Q2 base"
//	owner           = "actuary"
//	projection_date = "2026-06-30"
//	products        = ["GUL3"]
//	contract_file   = "inforce.csv"
//
//	[[variant]]
//	name = "mort +5%"
//	mortality_multiplier = 1.05
//
//	[[variant]]
//	name = "mort -5%"
//	mortality_multiplier = 0.95
//
// The [base] table maps field-for-field onto CreateJobRequest — TOML keys are
// authored in the same snake_case as the struct's json tags. Each [[variant]]
// table contributes one variant: its `name` key is the variant name, and every
// other key becomes an RFC 7396 merge-patch override applied onto base —
// identical semantics to the JSON `overrides` object on the web form.
func ParseRunSetTOML(data []byte) (*CreateRunSetRequest, error) {
	var raw map[string]any
	if _, err := toml.Decode(string(data), &raw); err != nil {
		return nil, fmt.Errorf("invalid TOML: %w", err)
	}

	topKeys := make([]string, 0, len(raw))
	for k := range raw {
		topKeys = append(topKeys, k)
	}
	sort.Strings(topKeys)
	for _, k := range topKeys {
		if k != "name" && k != "base" && k != "variant" {
			return nil, fmt.Errorf("unknown top-level key %q", k)
		}
	}

	name, _ := raw["name"].(string)

	baseRaw, ok := raw["base"]
	if !ok {
		return nil, errors.New("missing [base] table")
	}
	baseMap, ok := baseRaw.(map[string]any)
	if !ok {
		return nil, errors.New("[base] must be a table")
	}
	base, err := mapToCreateJobRequest(baseMap)
	if err != nil {
		return nil, fmt.Errorf("[base]: %w", err)
	}

	variants, err := parseVariantTables(raw["variant"])
	if err != nil {
		return nil, err
	}

	return &CreateRunSetRequest{
		Name:     name,
		Base:     base,
		Variants: variants,
	}, nil
}

// parseVariantTables turns the decoded `[[variant]]` array-of-tables into the
// typed VariantSpec slice. Each table's `name` key is lifted out; every
// remaining key becomes a merge-patch override.
func parseVariantTables(v any) ([]VariantSpec, error) {
	if v == nil {
		return nil, errors.New("missing [[variant]] tables")
	}

	rows, ok := v.([]map[string]any)
	if !ok {
		// Some decoder paths yield []any of maps; normalise to []map[string]any.
		anyRows, ok2 := v.([]any)
		if !ok2 {
			return nil, errors.New("[[variant]] must be an array of tables")
		}
		rows = make([]map[string]any, 0, len(anyRows))
		for i, r := range anyRows {
			m, ok3 := r.(map[string]any)
			if !ok3 {
				return nil, fmt.Errorf("variant %d: not a table", i+1)
			}
			rows = append(rows, m)
		}
	}

	out := make([]VariantSpec, 0, len(rows))
	for _, row := range rows {
		vName, _ := row["name"].(string)
		overrides := make(map[string]any, len(row))
		for k, val := range row {
			if k == "name" {
				continue
			}
			overrides[k] = val
		}
		out = append(out, VariantSpec{Name: vName, Overrides: overrides})
	}
	return out, nil
}

// mapToCreateJobRequest converts a decoded TOML [base] table into a typed
// CreateJobRequest by round-tripping through JSON, so the struct's json tags
// drive field mapping (the same trick MergeOverrides uses for variant merges).
func mapToCreateJobRequest(m map[string]any) (CreateJobRequest, error) {
	var cjr CreateJobRequest
	b, err := json.Marshal(m)
	if err != nil {
		return cjr, fmt.Errorf("re-encode: %w", err)
	}
	dec := json.NewDecoder(bytes.NewReader(b))
	// Strict: a typo'd TOML [base] key must fail the upload, not be dropped
	// silently (mirrors the strict API intake and MergeOverrides).
	dec.DisallowUnknownFields()
	if err := dec.Decode(&cjr); err != nil {
		return cjr, fmt.Errorf("decode: %w", err)
	}
	return cjr, nil
}
