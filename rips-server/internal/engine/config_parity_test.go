package engine

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"testing"
)

// wireKind is the JSON wire-type category used to detect Rust <-> Go type drift
// (e.g. changing a Rust u32 to String, f64 to bool, or Vec to Map).
type wireKind string

const (
	wireString wireKind = "string"
	wireBool   wireKind = "bool"
	wireInt    wireKind = "int"
	wireFloat  wireKind = "float"
	wireArray  wireKind = "array"
	wireMap    wireKind = "map"
	wireObject wireKind = "object"
	wireOpaque wireKind = "opaque" // json.RawMessage or untagged interface{}
)

// classifyRustType maps a Rust field type expression to its JSON wireKind.
func classifyRustType(raw string) wireKind {
	ty := strings.TrimSpace(raw)
	// Strip outer Option<...>
	if strings.HasPrefix(ty, "Option<") && strings.HasSuffix(ty, ">") {
		ty = strings.TrimSpace(ty[len("Option<") : len(ty)-1])
	}
	switch {
	case ty == "String" || ty == "NaiveDate" || ty == "AuditSource" || ty == "InnerLoopFrequency":
		return wireString
	case ty == "bool":
		return wireBool
	case ty == "u8" || ty == "u16" || ty == "u32" || ty == "u64" || ty == "usize" ||
		ty == "i8" || ty == "i16" || ty == "i32" || ty == "i64" || ty == "isize":
		return wireInt
	case ty == "f32" || ty == "f64":
		return wireFloat
	case strings.HasPrefix(ty, "Vec<"):
		return wireArray
	case strings.Contains(ty, "HashMap<") || strings.Contains(ty, "BTreeMap<"):
		return wireMap
	case ty == "DirsaBaseline":
		return wireOpaque
	default:
		return wireObject
	}
}

// classifyGoType maps a Go reflect.Type to its JSON wireKind.
func classifyGoType(typ reflect.Type) wireKind {
	if typ == reflect.TypeOf(json.RawMessage{}) {
		return wireOpaque
	}
	for typ.Kind() == reflect.Ptr {
		typ = typ.Elem()
	}
	switch typ.Kind() {
	case reflect.String:
		return wireString
	case reflect.Bool:
		return wireBool
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64,
		reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		return wireInt
	case reflect.Float32, reflect.Float64:
		return wireFloat
	case reflect.Slice, reflect.Array:
		return wireArray
	case reflect.Map:
		return wireMap
	case reflect.Struct:
		return wireObject
	case reflect.Interface:
		return wireOpaque
	default:
		return wireOpaque
	}
}

// wireKindsCompatible reports whether a Rust wireKind and a Go wireKind agree
// on the JSON wire representation. Go json.RawMessage / interface{} (wireOpaque)
// is explicitly allowed for engine-passthrough sections whose inner shape is
// owned by Rust and validated by #[serde(deny_unknown_fields)].
func wireKindsCompatible(rustK, goK wireKind) bool {
	if rustK == goK {
		return true
	}
	if goK == wireOpaque || rustK == wireOpaque {
		return true
	}
	return false
}

// parseRustStructFields extracts all `pub <name>: <type>,` field names and
// wire-type categories from a named Rust struct definition in src.
func parseRustStructFields(t *testing.T, src, structName string) map[string]wireKind {
	t.Helper()

	startRe := regexp.MustCompile(`(?m)^pub struct ` + regexp.QuoteMeta(structName) + `\s*\{`)
	loc := startRe.FindStringIndex(src)
	if loc == nil {
		t.Fatalf("could not find `pub struct %s {` in Rust source", structName)
	}

	bodyStart := loc[1]
	depth := 1
	bodyEnd := -1
	for i := bodyStart; i < len(src); i++ {
		switch src[i] {
		case '{':
			depth++
		case '}':
			depth--
			if depth == 0 {
				bodyEnd = i
			}
		}
		if bodyEnd >= 0 {
			break
		}
	}
	if bodyEnd < 0 {
		t.Fatalf("unterminated `pub struct %s` body in Rust source", structName)
	}

	body := src[bodyStart:bodyEnd]
	// Strip line comments so multi-line types parse cleanly.
	var cleaned []string
	for _, line := range strings.Split(body, "\n") {
		trimmed := strings.TrimSpace(line)
		if strings.HasPrefix(trimmed, "//") || strings.HasPrefix(trimmed, "#[") {
			continue
		}
		if idx := strings.Index(line, "//"); idx >= 0 {
			line = line[:idx]
		}
		cleaned = append(cleaned, line)
	}
	joined := strings.Join(cleaned, " ")

	fieldRe := regexp.MustCompile(`pub\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*:\s*([^,]+),`)
	fields := make(map[string]wireKind)
	for _, m := range fieldRe.FindAllStringSubmatch(joined, -1) {
		name := m[1]
		rawTy := strings.Join(strings.Fields(m[2]), " ")
		fields[name] = classifyRustType(rawTy)
	}
	if len(fields) == 0 {
		t.Fatalf("parsed 0 fields for Rust struct %s", structName)
	}
	return fields
}

// parseRustCustomDefaults extracts fields in structName carrying an explicit
// `#[serde(default = "fn_name")]` attribute (non-zero or `true` defaults).
func parseRustCustomDefaults(t *testing.T, src, structName string) map[string]string {
	t.Helper()

	startRe := regexp.MustCompile(`(?m)^pub struct ` + regexp.QuoteMeta(structName) + `\s*\{`)
	loc := startRe.FindStringIndex(src)
	if loc == nil {
		t.Fatalf("could not find `pub struct %s {` in Rust source", structName)
	}
	bodyStart := loc[1]
	depth := 1
	bodyEnd := -1
	for i := bodyStart; i < len(src); i++ {
		switch src[i] {
		case '{':
			depth++
		case '}':
			depth--
			if depth == 0 {
				bodyEnd = i
			}
		}
		if bodyEnd >= 0 {
			break
		}
	}
	body := src[bodyStart:bodyEnd]

	out := make(map[string]string)
	var pendingDefaultFn string
	defaultAttrRe := regexp.MustCompile(`#\[serde\([^]]*default\s*=\s*"([^"]+)"[^]]*\)\]`)
	pubFieldRe := regexp.MustCompile(`^\s*pub\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*:`)

	for _, line := range strings.Split(body, "\n") {
		trimmed := strings.TrimSpace(line)
		if trimmed == "" || strings.HasPrefix(trimmed, "//") {
			continue
		}
		if m := defaultAttrRe.FindStringSubmatch(trimmed); m != nil {
			pendingDefaultFn = m[1]
			continue
		}
		if strings.HasPrefix(trimmed, "#[") {
			continue
		}
		if m := pubFieldRe.FindStringSubmatch(line); m != nil {
			if pendingDefaultFn != "" {
				out[m[1]] = pendingDefaultFn
				pendingDefaultFn = ""
			}
			continue
		}
	}
	return out
}

// goStructJSONFieldTypes returns a map of JSON tag name -> raw reflect.Type
// (preserving pointer indirection) for all exported fields of typ.
func goStructJSONFieldTypes(t *testing.T, typ reflect.Type) map[string]reflect.Type {
	t.Helper()
	if typ.Kind() == reflect.Ptr {
		typ = typ.Elem()
	}
	out := make(map[string]reflect.Type)
	for i := 0; i < typ.NumField(); i++ {
		f := typ.Field(i)
		if !f.IsExported() {
			continue
		}
		tag := f.Tag.Get("json")
		if tag == "-" {
			continue
		}
		name := strings.Split(tag, ",")[0]
		out[name] = f.Type
	}
	return out
}

// goStructJSONFields returns a map of JSON tag name -> wireKind for all
// exported fields of the given Go struct type.
func goStructJSONFields(t *testing.T, typ reflect.Type) map[string]wireKind {
	t.Helper()
	if typ.Kind() == reflect.Ptr {
		typ = typ.Elem()
	}
	if typ.Kind() != reflect.Struct {
		t.Fatalf("expected struct type, got %v", typ.Kind())
	}
	fields := make(map[string]wireKind)
	for i := 0; i < typ.NumField(); i++ {
		f := typ.Field(i)
		if !f.IsExported() {
			continue
		}
		tag := f.Tag.Get("json")
		if tag == "-" {
			continue
		}
		name := strings.Split(tag, ",")[0]
		if name == "" {
			t.Fatalf("Go struct %s.%s is missing a json tag", typ.Name(), f.Name)
		}
		fields[name] = classifyGoType(f.Type)
	}
	return fields
}

func sortedFieldKeys(m map[string]wireKind) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

// TestRunConfigRustGoContractParity verifies bidirectional field-name AND
// JSON wire-type parity between the Rust structs in src/engine.rs (and
// actuarial-math/src/scenario/dirsa.rs) and their Go mirrors in
// rips-server/internal/engine/config.go (and dirsa.go).
//
// Because Rust RunConfig uses #[serde(deny_unknown_fields)], any drift in
// field names or scalar/container types causes silent UI omissions or runtime
// dispatch failures.
func TestRunConfigRustGoContractParity(t *testing.T) {
	rustPath := filepath.Join("..", "..", "..", "src", "engine.rs")
	raw, err := os.ReadFile(rustPath)
	if err != nil {
		t.Fatalf("read %s: %v", rustPath, err)
	}
	src := string(raw)

	type pair struct {
		rustStruct string
		goType     reflect.Type
		goOnly     map[string]bool
		rustOnly   map[string]bool
	}

	pairs := []pair{
		{
			rustStruct: "RunConfig",
			goType:     reflect.TypeOf(RunConfig{}),
			// Orchestration-only fields stripped by RunConfig.WriteTempFile
			// before handing JSON to rips-engine (--config).
			goOnly: map[string]bool{
				"job_type":      true,
				"scenario_dir":  true,
				"max_scenarios": true,
			},
		},
		{
			rustStruct: "AuditConfig",
			goType:     reflect.TypeOf(AuditConfig{}),
		},
		{
			rustStruct: "InnerLoopRunConfig",
			goType:     reflect.TypeOf(InnerLoopConfig{}),
		},
		{
			rustStruct: "TracestoreConfig",
			goType:     reflect.TypeOf(TracestoreConfig{}),
		},
		{
			rustStruct: "DirectionChangeConfig",
			goType:     reflect.TypeOf(DirectionChangeDetectionSpec{}),
		},
		{
			rustStruct: "DirectionChangeThresholdsConfig",
			goType:     reflect.TypeOf(DirectionChangeThresholdsConfig{}),
		},
		{
			rustStruct: "DirsaRunSpec",
			goType:     reflect.TypeOf(DirsaSpec{}),
		},
	}

	// Also verify TreasuryRateShock against actuarial-math/src/scenario/dirsa.rs.
	t.Run("TreasuryRateShock<->TreasuryRateShock", func(t *testing.T) {
		dirsaPath := filepath.Join("..", "..", "..", "actuarial-math", "src", "scenario", "dirsa.rs")
		dirsaRaw, err := os.ReadFile(dirsaPath)
		if err != nil {
			t.Fatalf("read %s: %v", dirsaPath, err)
		}
		rustFields := parseRustStructFields(t, string(dirsaRaw), "TreasuryRateShock")
		goFields := goStructJSONFields(t, reflect.TypeOf(TreasuryRateShock{}))
		for rf, rk := range rustFields {
			gk, ok := goFields[rf]
			if !ok {
				t.Errorf("Rust TreasuryRateShock field %q missing from Go TreasuryRateShock", rf)
				continue
			}
			if !wireKindsCompatible(rk, gk) {
				t.Errorf("TreasuryRateShock.%s wire type mismatch: Rust=%s, Go=%s", rf, rk, gk)
			}
		}
		for gf := range goFields {
			if _, ok := rustFields[gf]; !ok {
				t.Errorf("Go TreasuryRateShock field %q missing from Rust TreasuryRateShock", gf)
			}
		}
	})

	for _, p := range pairs {
		t.Run(p.rustStruct+"<->"+p.goType.Name(), func(t *testing.T) {
			rustFields := parseRustStructFields(t, src, p.rustStruct)
			rustCustomDefaults := parseRustCustomDefaults(t, src, p.rustStruct)
			goFields := goStructJSONFields(t, p.goType)
			goRawTypes := goStructJSONFieldTypes(t, p.goType)

			var missingInGo []string
			for rf, rk := range rustFields {
				if p.rustOnly[rf] {
					continue
				}
				gk, ok := goFields[rf]
				if !ok {
					missingInGo = append(missingInGo, rf)
					continue
				}
				if !wireKindsCompatible(rk, gk) {
					t.Errorf("%s.%s wire type mismatch: Rust=%s, Go=%s", p.rustStruct, rf, rk, gk)
				}
				// Invariant #2 (rips-server/AGENTS.md, #630 CFG-01): any Rust bool,
				// int, or float field with `#[serde(default = "...")]` (non-zero or
				// `true` default) MUST be a pointer or json.RawMessage on the Go
				// struct so omitted fields stay absent while explicit `false`/`0`
				// survives serialization.
				if defFn, hasCustom := rustCustomDefaults[rf]; hasCustom {
					if rk == wireBool || rk == wireInt || rk == wireFloat {
						rawGoTy := goRawTypes[rf]
						if rawGoTy != reflect.TypeOf(json.RawMessage{}) && rawGoTy.Kind() != reflect.Ptr {
							t.Errorf(
								"%s.%s has Rust #[serde(default = %q)] (%s) but Go %s.%s is value type %s; "+
									"must use a pointer type (e.g. *%s with omitempty) or json.RawMessage so omitted "+
									"values do not override Rust defaults and explicit zero/false is preserved",
								p.rustStruct, rf, defFn, rk, p.goType.Name(), rf, rawGoTy, rawGoTy,
							)
						}
					}
				}
			}
			sort.Strings(missingInGo)

			var missingInRust []string
			for gf := range goFields {
				if p.goOnly[gf] {
					continue
				}
				if _, ok := rustFields[gf]; !ok {
					missingInRust = append(missingInRust, gf)
				}
			}
			sort.Strings(missingInRust)

			if len(missingInGo) > 0 {
				t.Errorf("Rust %s has fields missing from Go %s: %v\n(Rust fields: %v)",
					p.rustStruct, p.goType.Name(), missingInGo, sortedFieldKeys(rustFields))
			}
			if len(missingInRust) > 0 {
				t.Errorf("Go %s has json fields missing from Rust %s: %v\n(Go fields: %v)",
					p.goType.Name(), p.rustStruct, missingInRust, sortedFieldKeys(goFields))
			}

			// Guard against stale allowlist entries.
			for gf := range p.goOnly {
				if _, ok := goFields[gf]; !ok {
					t.Errorf("goOnly allowlist entry %q no longer exists on Go %s", gf, p.goType.Name())
				}
				if _, ok := rustFields[gf]; ok {
					t.Errorf("goOnly allowlist entry %q now exists on Rust %s — remove from allowlist", gf, p.rustStruct)
				}
			}
		})
	}
}
