package jobs

import (
	"bytes"
	"encoding/json"
	"fmt"
	"reflect"
	"sort"
	"strconv"
	"strings"
)

// maxMergeDepth caps recursion in validatePatchKeys and mergePatchDepth as a
// defensive guard against deeply-nested user input. Real RunConfig overrides
// nest only a handful of levels (rate_shock, inner_loop, audit), so 32 is generous.
const maxMergeDepth = 32

var rawMessageType = reflect.TypeOf(json.RawMessage(nil))

// MergeOverrides applies overrides onto base using RFC 7396 JSON merge-patch
// semantics. The base is round-tripped through map[string]any so the merge
// can operate on a generic representation; the result is unmarshalled back
// into CreateJobRequest so type errors (e.g., a scalar override on a typed
// struct field) surface here rather than at engine dispatch.
//
// Rules (mirrors design.md §5):
//   - Object on both sides → recurse, key by key.
//   - Scalar / array values → override replaces base entirely.
//   - Explicit null → key removed from the result.
//   - Unknown keys in overrides → returns an error. Patch keys are validated
//     against CreateJobRequest's JSON schema before RFC 7396 null deletion so
//     unknown keys with null values (or under nil parent structs) fail loudly
//     instead of disappearing before the strict final unmarshal.
//   - Type mismatch on a typed field → returns an unmarshal error.
//
// Returns error on JSON marshal/unmarshal failure or an unknown override key.
func MergeOverrides(base CreateJobRequest, overrides map[string]any) (CreateJobRequest, error) {
	if err := validatePatchKeys(reflect.TypeOf(CreateJobRequest{}), overrides, "", 0); err != nil {
		return CreateJobRequest{}, err
	}

	raw, err := json.Marshal(base)
	if err != nil {
		return CreateJobRequest{}, fmt.Errorf("marshal base: %w", err)
	}
	var baseMap map[string]any
	baseDec := json.NewDecoder(bytes.NewReader(raw))
	baseDec.UseNumber()
	if err := baseDec.Decode(&baseMap); err != nil {
		return CreateJobRequest{}, fmt.Errorf("unmarshal base map: %w", err)
	}

	if err := mergePatch(baseMap, overrides); err != nil {
		return CreateJobRequest{}, err
	}

	merged, err := json.Marshal(baseMap)
	if err != nil {
		return CreateJobRequest{}, fmt.Errorf("marshal merged: %w", err)
	}
	var result CreateJobRequest
	dec := json.NewDecoder(bytes.NewReader(merged))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&result); err != nil {
		return CreateJobRequest{}, fmt.Errorf("unmarshal merged config: %w", err)
	}
	return result, nil
}

// validatePatchKeys checks every key in patch against the JSON schema of t
// before RFC 7396 null entries are deleted. Opaque json.RawMessage and
// interface{} fields pass through untouched; non-struct/non-map leaves defer
// to the typed final decode so scalar/object mismatches keep their existing error.
func validatePatchKeys(t reflect.Type, patch map[string]any, prefix string, depth int) error {
	if len(patch) == 0 {
		return nil
	}
	if depth > maxMergeDepth {
		return fmt.Errorf("override nesting exceeds maximum depth %d", maxMergeDepth)
	}
	for t.Kind() == reflect.Ptr {
		t = t.Elem()
	}
	if t == rawMessageType || t.Kind() == reflect.Interface {
		return nil
	}

	keys := make([]string, 0, len(patch))
	for k := range patch {
		keys = append(keys, k)
	}
	sort.Strings(keys)

	joinPath := func(k string) string {
		if prefix == "" {
			return k
		}
		return prefix + "." + k
	}

	switch t.Kind() {
	case reflect.Map:
		keyKind := t.Key().Kind()
		isUint := keyKind == reflect.Uint || keyKind == reflect.Uint8 ||
			keyKind == reflect.Uint16 || keyKind == reflect.Uint32 || keyKind == reflect.Uint64
		for _, k := range keys {
			p := joinPath(k)
			if isUint {
				if _, err := strconv.ParseUint(k, 10, t.Key().Bits()); err != nil {
					return fmt.Errorf("invalid override key %q: expected unsigned integer", p)
				}
			}
			if sub, ok := patch[k].(map[string]any); ok {
				if err := validatePatchKeys(t.Elem(), sub, p, depth+1); err != nil {
					return err
				}
			}
		}
	case reflect.Struct:
		fields := structJSONFields(t)
		for _, k := range keys {
			p := joinPath(k)
			ft, ok := fields[k]
			if !ok {
				return fmt.Errorf("unknown override key %q", p)
			}
			if patch[k] == nil {
				continue
			}
			if sub, ok := patch[k].(map[string]any); ok {
				if err := validatePatchKeys(ft, sub, p, depth+1); err != nil {
					return err
				}
			}
		}
	}
	return nil
}

// structJSONFields indexes exported struct fields by their JSON tag name,
// skipping json:"-" and unexported fields and flattening anonymous embeds.
func structJSONFields(t reflect.Type) map[string]reflect.Type {
	out := make(map[string]reflect.Type, t.NumField())
	for i := 0; i < t.NumField(); i++ {
		f := t.Field(i)
		if !f.IsExported() {
			continue
		}
		tag := f.Tag.Get("json")
		if tag == "-" {
			continue
		}
		name, _, _ := strings.Cut(tag, ",")
		if name == "" && f.Anonymous {
			ft := f.Type
			for ft.Kind() == reflect.Ptr {
				ft = ft.Elem()
			}
			if ft.Kind() == reflect.Struct {
				for k, v := range structJSONFields(ft) {
					out[k] = v
				}
				continue
			}
		}
		if name == "" {
			name = f.Name
		}
		out[name] = f.Type
	}
	return out
}

// mergePatch applies an RFC 7396 patch onto dst in place, returning an error
// if recursive nesting exceeds maxMergeDepth rather than silently dropping keys.
func mergePatch(dst map[string]any, patch map[string]any) error {
	return mergePatchDepth(dst, patch, 0)
}

func mergePatchDepth(dst map[string]any, patch map[string]any, depth int) error {
	if depth > maxMergeDepth {
		return fmt.Errorf("override nesting exceeds maximum depth %d", maxMergeDepth)
	}
	for k, v := range patch {
		if v == nil {
			delete(dst, k)
			continue
		}
		if patchObj, patchIsObj := v.(map[string]any); patchIsObj {
			dstObj, dstIsObj := dst[k].(map[string]any)
			if !dstIsObj {
				dstObj = make(map[string]any, len(patchObj))
				dst[k] = dstObj
			}
			if err := mergePatchDepth(dstObj, patchObj, depth+1); err != nil {
				return err
			}
		} else {
			dst[k] = v
		}
	}
	return nil
}
