package web

import (
	"bytes"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

// uploadRequest builds a multipart POST to /jobs/new-set/upload carrying the
// given TOML body as the config_file part.
func uploadRequest(t *testing.T, toml string) *http.Request {
	t.Helper()
	var buf bytes.Buffer
	mw := multipart.NewWriter(&buf)
	fw, err := mw.CreateFormFile("config_file", "set.toml")
	if err != nil {
		t.Fatalf("CreateFormFile: %v", err)
	}
	if _, err := fw.Write([]byte(toml)); err != nil {
		t.Fatalf("write part: %v", err)
	}
	mw.Close()

	req := httptest.NewRequest(http.MethodPost, "/jobs/new-set/upload", &buf)
	req.Header.Set("Content-Type", mw.FormDataContentType())
	return req
}

// These cases all fail before Manager.EnqueueRunSet is reached, so a
// zero-value pageHandlers (nil manager) is sufficient to exercise the new
// front-door logic: multipart read, TOML parse, and cap validation.
func TestUploadRunSetForm_RejectsBadInput(t *testing.T) {
	p := &pageHandlers{}

	t.Run("no file part", func(t *testing.T) {
		var buf bytes.Buffer
		mw := multipart.NewWriter(&buf)
		mw.Close()
		req := httptest.NewRequest(http.MethodPost, "/jobs/new-set/upload", &buf)
		req.Header.Set("Content-Type", mw.FormDataContentType())
		rec := httptest.NewRecorder()

		p.uploadRunSetForm(rec, req)
		if rec.Code != http.StatusBadRequest {
			t.Fatalf("status = %d, want 400", rec.Code)
		}
	})

	t.Run("malformed toml", func(t *testing.T) {
		req := uploadRequest(t, `name = "x" [base`)
		rec := httptest.NewRecorder()
		p.uploadRunSetForm(rec, req)
		if rec.Code != http.StatusBadRequest {
			t.Fatalf("status = %d, want 400", rec.Code)
		}
		if !strings.Contains(rec.Body.String(), "invalid TOML") {
			t.Errorf("body did not mention invalid TOML: %s", rec.Body.String())
		}
	})

	t.Run("over variant cap", func(t *testing.T) {
		var b strings.Builder
		b.WriteString("name = \"big\"\n\n[base]\nowner = \"a\"\nrun_name = \"r\"\nprojection_date = \"2026-06-30\"\ncontract_file = \"i.csv\"\n\n")
		for i := 0; i < maxVariantsPerRunSetUpload+1; i++ {
			b.WriteString("[[variant]]\nname = \"v")
			b.WriteByte(byte('0' + i%10))
			b.WriteString("\"\n\n")
		}
		req := uploadRequest(t, b.String())
		rec := httptest.NewRecorder()
		p.uploadRunSetForm(rec, req)
		if rec.Code != http.StatusBadRequest {
			t.Fatalf("status = %d, want 400", rec.Code)
		}
		if !strings.Contains(rec.Body.String(), "variant cap") {
			t.Errorf("body did not mention variant cap: %s", rec.Body.String())
		}
	})
}
