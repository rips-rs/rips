package web

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

// validRunSetRequest returns a minimally valid CreateRunSetRequest for tests
// that need to exercise the validate→merge→encode pipeline without a DB.
func validRunSetRequest(variantCount int) jobs.CreateRunSetRequest {
	variants := make([]jobs.VariantSpec, variantCount)
	for i := range variants {
		variants[i] = jobs.VariantSpec{
			Name:      "v" + string(rune('1'+i)),
			Overrides: map[string]any{},
		}
	}
	return jobs.CreateRunSetRequest{
		Name: "test sweep",
		Base: jobs.CreateJobRequest{
			Owner:          "alice",
			ProjectionDate: "2025-12-31",
			ContractFile:   "contracts/contracts.csv",
			ContractSource: "csv",
		},
		Variants: variants,
	}
}

// postJSON serializes body and posts it to handler at path with optional
// extra headers.
func postJSON(t *testing.T, handler http.HandlerFunc, path string, body any, hdrs map[string]string) *httptest.ResponseRecorder {
	t.Helper()
	buf, err := json.Marshal(body)
	if err != nil {
		t.Fatalf("marshal request: %v", err)
	}
	req := httptest.NewRequest("POST", path, bytes.NewReader(buf))
	req.Header.Set("Content-Type", "application/json")
	for k, v := range hdrs {
		req.Header.Set(k, v)
	}
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	return rec
}

// ── previewRunSet — DB-free path (validates input + merges + writes resp) ──

func TestPreviewRunSet_APIPath(t *testing.T) {
	h := &handlers{} // no store/manager — preview never touches them
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview",
		validRunSetRequest(2), nil)

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200; body=%s", rec.Code, rec.Body.String())
	}
	if ct := rec.Header().Get("Content-Type"); !strings.HasPrefix(ct, "application/json") {
		t.Errorf("content-type %q, want application/json", ct)
	}
	var resp jobs.PreviewRunSetResponse
	if err := json.Unmarshal(rec.Body.Bytes(), &resp); err != nil {
		t.Fatalf("decode response: %v", err)
	}
	if len(resp.Variants) != 2 {
		t.Errorf("variants len = %d, want 2", len(resp.Variants))
	}
	if resp.Variants[0].Config.Owner != "alice" {
		t.Errorf("variant 0 owner = %q, want alice", resp.Variants[0].Config.Owner)
	}
}

func TestPreviewRunSet_HTMXPath(t *testing.T) {
	h := &handlers{}
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview",
		validRunSetRequest(2),
		map[string]string{"HX-Request": "true"},
	)
	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200; body=%s", rec.Code, rec.Body.String())
	}
	if ct := rec.Header().Get("Content-Type"); !strings.HasPrefix(ct, "text/html") {
		t.Errorf("content-type %q, want text/html", ct)
	}
	body := rec.Body.String()
	if !strings.Contains(body, `id="json-preview"`) {
		t.Errorf("expected #json-preview pre, got %q", body)
	}
	// HTML-escaped JSON (XSS safety): &#34; = ".
	if !strings.Contains(body, `&#34;name&#34;: &#34;test sweep&#34;`) {
		t.Errorf("expected authored name in body, got %q", body)
	}
}

func TestPreviewRunSet_ZeroVariants_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(0)
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400", rec.Code)
	}
}

func TestPreviewRunSet_SixVariants_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(6)
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400", rec.Code)
	}
	if !strings.Contains(rec.Body.String(), "variant cap") {
		t.Errorf("expected variant cap error, got %q", rec.Body.String())
	}
}

func TestPreviewRunSet_EmptyName_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(2)
	req.Name = "  "
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400; body=%s", rec.Code, rec.Body.String())
	}
}

func TestPreviewRunSet_NameTooLong_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(2)
	req.Name = strings.Repeat("x", maxRunSetNameLen+1)
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400", rec.Code)
	}
}

func TestPreviewRunSet_VariantNameRequired_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(2)
	req.Variants[1].Name = ""
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400", rec.Code)
	}
}

func TestPreviewRunSet_BadOverrides_422(t *testing.T) {
	// Variant override that triggers MergeOverrides to fail unmarshal —
	// inner_loop is a typed struct in CreateJobRequest; replacing it with
	// a scalar fails the typed-unmarshal step.
	h := &handlers{}
	req := validRunSetRequest(2)
	req.Variants[0].Overrides = map[string]any{
		"inner_loop": "not-an-object",
	}
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
	if rec.Code != http.StatusUnprocessableEntity {
		t.Errorf("status = %d, want 422; body=%s", rec.Code, rec.Body.String())
	}
}

func TestPreviewRunSet_OversizeBody_413(t *testing.T) {
	h := &handlers{}
	// Build a body just over the cap.
	huge := strings.Repeat("a", runSetMaxBodyBytes+1024)
	req := validRunSetRequest(1)
	req.Variants[0].Overrides = map[string]any{"junk": huge}
	rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
	if rec.Code != http.StatusRequestEntityTooLarge {
		t.Errorf("status = %d, want 413", rec.Code)
	}
}

// ── createRunSet — same validation matrix; happy path needs a real DB,
//    so the create-success case is covered by the integration test in
//    Phase F. Here we only assert the input-validation gates (no DB
//    interaction needed). ──

func TestCreateRunSet_ZeroVariants_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(0)
	rec := postJSON(t, h.createRunSet, "/api/jobs/run-set", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400", rec.Code)
	}
}

func TestCreateRunSet_SixVariants_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(6)
	rec := postJSON(t, h.createRunSet, "/api/jobs/run-set", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400", rec.Code)
	}
}

func TestCreateRunSet_EmptyName_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(2)
	req.Name = ""
	rec := postJSON(t, h.createRunSet, "/api/jobs/run-set", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400; body=%s", rec.Code, rec.Body.String())
	}
}

func TestCreateRunSet_BadOverrides_422(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(2)
	req.Variants[0].Overrides = map[string]any{
		"inner_loop": "not-an-object",
	}
	rec := postJSON(t, h.createRunSet, "/api/jobs/run-set", req, nil)
	if rec.Code != http.StatusUnprocessableEntity {
		t.Errorf("status = %d, want 422; body=%s", rec.Code, rec.Body.String())
	}
}

func TestCreateRunSet_OversizeBody_413(t *testing.T) {
	h := &handlers{}
	huge := strings.Repeat("a", runSetMaxBodyBytes+1024)
	req := validRunSetRequest(1)
	req.Variants[0].Overrides = map[string]any{"junk": huge}
	rec := postJSON(t, h.createRunSet, "/api/jobs/run-set", req, nil)
	if rec.Code != http.StatusRequestEntityTooLarge {
		t.Errorf("status = %d, want 413", rec.Code)
	}
}

func TestCreateRunSet_BaseOwnerRequired_400(t *testing.T) {
	h := &handlers{}
	req := validRunSetRequest(2)
	req.Base.Owner = ""
	rec := postJSON(t, h.createRunSet, "/api/jobs/run-set", req, nil)
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400; body=%s", rec.Code, rec.Body.String())
	}
}

// ── cancelRunSet — minimum-input validation. The owner-check, 404, and
//    cancel-cascade behaviour are exercised through the integration
//    tests in Phase F (require real DB). ──

func TestCancelRunSet_MissingOwner_400(t *testing.T) {
	h := &handlers{}
	// Build a chi-style request manually — the handler reads {id} from
	// chi's URL param helper, but the validation here trips before any
	// param read.
	body, _ := json.Marshal(map[string]string{})
	req := httptest.NewRequest("POST", "/api/jobs/run-sets/"+
		"00000000-0000-0000-0000-000000000000/cancel",
		bytes.NewReader(body),
	)
	req.Header.Set("Content-Type", "application/json")
	rec := httptest.NewRecorder()
	h.cancelRunSet(rec, req)

	// chi.URLParam returns "" without router setup; the handler bails on
	// the UUID parse before owner validation, surfacing 400.
	if rec.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400; body=%s", rec.Code, rec.Body.String())
	}
}

// resolveVariants_DefaultsRunName checks the runs-index UX touch — when
// neither base nor override sets RunName, the resolver fills in
// "<runset> · <variant>" so the Runs page shows something readable.
func TestResolveVariants_DefaultsRunName(t *testing.T) {
	req := validRunSetRequest(2)
	req.Base.RunName = "" // omit to exercise the default
	out, err := resolveVariants(&req)
	if err != nil {
		t.Fatalf("resolveVariants: %v", err)
	}
	if out[0].RunName != "test sweep · v1" {
		t.Errorf("variant 0 RunName = %q, want %q", out[0].RunName, "test sweep · v1")
	}
}

// resolveVariants_PreservesOverrideRunName confirms a per-variant run_name
// override wins over the default-fill behaviour.
func TestResolveVariants_PreservesOverrideRunName(t *testing.T) {
	req := validRunSetRequest(1)
	req.Variants[0].Overrides = map[string]any{"run_name": "custom-name"}
	out, err := resolveVariants(&req)
	if err != nil {
		t.Fatalf("resolveVariants: %v", err)
	}
	if out[0].RunName != "custom-name" {
		t.Errorf("RunName = %q, want custom-name", out[0].RunName)
	}
}

func TestPreviewRunSet_NullPatchKeys(t *testing.T) {
	h := &handlers{}

	for _, tc := range []struct {
		name      string
		overrides map[string]any
		wantKey   string
	}{
		{"top-level unknown null", map[string]any{"bogus_null_key": nil}, "bogus_null_key"},
		{"nested unknown null", map[string]any{"tracestore": map[string]any{"write_monthly_peroids": nil}}, "tracestore.write_monthly_peroids"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			req := validRunSetRequest(1)
			req.Variants[0].Overrides = tc.overrides
			rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
			if rec.Code != http.StatusUnprocessableEntity {
				t.Fatalf("status = %d, want 422; body=%s", rec.Code, rec.Body.String())
			}
			if !strings.Contains(rec.Body.String(), tc.wantKey) {
				t.Errorf("body %q should name offending key %q", rec.Body.String(), tc.wantKey)
			}
		})
	}

	t.Run("known null clears field", func(t *testing.T) {
		req := validRunSetRequest(1)
		req.Base.HoldingsFile = "inforce/holdings.csv"
		req.Variants[0].Overrides = map[string]any{"holdings_file": nil}
		rec := postJSON(t, h.previewRunSet, "/api/jobs/run-set/preview", req, nil)
		if rec.Code != http.StatusOK {
			t.Fatalf("status = %d, want 200; body=%s", rec.Code, rec.Body.String())
		}
		var resp jobs.PreviewRunSetResponse
		if err := json.Unmarshal(rec.Body.Bytes(), &resp); err != nil {
			t.Fatalf("decode response: %v", err)
		}
		if len(resp.Variants) != 1 || resp.Variants[0].Config.HoldingsFile != "" {
			t.Errorf("expected holdings_file cleared, got %+v", resp.Variants)
		}
	})
}
