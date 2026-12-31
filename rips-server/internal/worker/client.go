package worker

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"mime/multipart"
	"net/http"
	"os"
	"path/filepath"
	"time"

	"github.com/google/uuid"

	"github.com/rips-rs/rips/rips-server/internal/engine"
	"github.com/rips-rs/rips/rips-server/internal/jobs"
)

const (
	controlRPCTimeout        = 30 * time.Second
	transferStreamingTimeout = 30 * time.Minute
	transferHeaderTimeout    = 2 * time.Minute
)

// Client communicates with the rips-server internal API.
type Client struct {
	baseURL                  string
	apiKey                   string
	httpClient               *http.Client
	transferClient           *http.Client
	defaultTransferTransport http.RoundTripper
}

// NewClient creates a Client for the given server URL.
// Control-plane RPCs (register, heartbeat, claim, progress) use a 30s timeout;
// streaming transfers (artifact uploads and data-bundle downloads) use a
// separate long-lived client so large bundles/traces are not aborted at 30s.
func NewClient(baseURL, apiKey string) *Client {
	var transferTransport http.RoundTripper
	if base, ok := http.DefaultTransport.(*http.Transport); ok {
		cloned := base.Clone()
		cloned.ResponseHeaderTimeout = transferHeaderTimeout
		transferTransport = cloned
	}
	return &Client{
		baseURL: baseURL,
		apiKey:  apiKey,
		httpClient: &http.Client{
			Timeout: controlRPCTimeout,
		},
		transferClient: &http.Client{
			Timeout:   transferStreamingTimeout,
			Transport: transferTransport,
		},
		defaultTransferTransport: transferTransport,
	}
}

// transferHTTPClient returns the long-timeout client for streaming uploads and
// data-bundle downloads. If a caller/test overrode httpClient.Transport directly
// without touching transferClient.Transport, reuse that custom transport so
// in-process test stubs intercept transfers as well as control RPCs.
func (c *Client) transferHTTPClient() *http.Client {
	if c.transferClient == nil {
		return c.httpClient
	}
	if c.httpClient != nil && c.httpClient.Transport != nil && c.transferClient.Transport == c.defaultTransferTransport {
		cloned := *c.transferClient
		cloned.Transport = c.httpClient.Transport
		return &cloned
	}
	return c.transferClient
}

// Register registers or re-registers the worker with the server.
func (c *Client) Register(w *jobs.Worker) error {
	return c.sendJSON(http.MethodPost, "/api/internal/workers/register", w, nil)
}

// Heartbeat sends a heartbeat for the given worker.
func (c *Client) Heartbeat(workerID uuid.UUID, activeJobs int) error {
	body := map[string]any{"active_jobs": activeJobs}
	return c.sendJSON(http.MethodPut, fmt.Sprintf("/api/internal/workers/%s/heartbeat", workerID), body, nil)
}

// drainAndClose drains any small unread response body before closing so
// net/http's Transport can reuse the underlying keep-alive TCP connection.
func drainAndClose(body io.ReadCloser) {
	if body == nil {
		return
	}
	_, _ = io.Copy(io.Discard, io.LimitReader(body, 4096))
	_ = body.Close()
}

// ClaimJob requests the next queued job for workerID via POST /api/internal/jobs/claim.
// Returns (nil, nil) when no job is available or when remote claiming is disabled (HTTP 204).
func (c *Client) ClaimJob(ctx context.Context, workerID uuid.UUID) (*jobs.Job, error) {
	data, err := json.Marshal(map[string]uuid.UUID{"worker_id": workerID})
	if err != nil {
		return nil, fmt.Errorf("marshal claim body: %w", err)
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.baseURL+"/api/internal/jobs/claim", bytes.NewReader(data))
	if err != nil {
		return nil, fmt.Errorf("create request: %w", err)
	}
	req.Header.Set("Content-Type", "application/json")
	c.setAuth(req)

	resp, err := c.httpClient.Do(req)
	if err != nil {
		return nil, fmt.Errorf("claim job: %w", err)
	}
	defer drainAndClose(resp.Body)

	if resp.StatusCode == http.StatusNoContent {
		return nil, nil
	}
	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(resp.Body)
		return nil, fmt.Errorf("claim job returned %d: %s", resp.StatusCode, body)
	}

	var job jobs.Job
	if err := json.NewDecoder(resp.Body).Decode(&job); err != nil {
		return nil, fmt.Errorf("decode claimed job: %w", err)
	}
	return &job, nil
}

// PostProgressResult contains the server's response to a progress POST.
type PostProgressResult struct {
	Cancel bool
}

// PostProgress sends a batch of progress events to the server.
// HeaderAttemptID matches the coordinator's X-Rips-Attempt-ID header (#848).
const HeaderAttemptID = "X-Rips-Attempt-ID"

// PostProgress sends a batch of progress events to the server without an
// explicit attempt ID (prefer PostProgressForAttempt for claimed jobs).
func (c *Client) PostProgress(jobID uuid.UUID, events []engine.ProgressEvent) (*PostProgressResult, error) {
	return c.PostProgressForAttempt(jobID, nil, events)
}

// PostProgressForAttempt sends a batch of progress events scoped to attemptID
// so the coordinator can reject stale workers after timeout/reap (#848).
// Returns PostProgressResult indicating whether the job should be cancelled.
func (c *Client) PostProgressForAttempt(jobID uuid.UUID, attemptID *uuid.UUID, events []engine.ProgressEvent) (*PostProgressResult, error) {
	url := fmt.Sprintf("/api/internal/jobs/%s/progress", jobID)

	data, err := json.Marshal(events)
	if err != nil {
		return nil, fmt.Errorf("marshal events: %w", err)
	}

	req, err := http.NewRequest("POST", c.baseURL+url, bytes.NewReader(data))
	if err != nil {
		return nil, fmt.Errorf("create request: %w", err)
	}
	req.Header.Set("Content-Type", "application/json")
	if attemptID != nil && *attemptID != uuid.Nil {
		req.Header.Set(HeaderAttemptID, attemptID.String())
	}
	c.setAuth(req)

	resp, err := c.httpClient.Do(req)
	if err != nil {
		return nil, fmt.Errorf("post progress: %w", err)
	}
	defer drainAndClose(resp.Body)

	result := &PostProgressResult{}
	if resp.StatusCode == http.StatusConflict {
		result.Cancel = true
		return result, nil
	}

	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(resp.Body)
		return nil, fmt.Errorf("progress POST returned %d: %s", resp.StatusCode, body)
	}

	return result, nil
}

// OutputFile pairs a local file path on the worker with the relative path
// under output/runs/ on the server (e.g. "{run_id}.json", "{run_id}_panic.json",
// or "{run_id}_trace/policy_P1.jsonl").
type OutputFile struct {
	LocalPath string
	RelPath   string
}

// UploadOutput uploads top-level result files to the server using their base names.
func (c *Client) UploadOutput(jobID uuid.UUID, filePaths []string) error {
	files := make([]OutputFile, len(filePaths))
	for i, fp := range filePaths {
		files[i] = OutputFile{
			LocalPath: fp,
			RelPath:   filepath.Base(fp),
		}
	}
	return c.UploadOutputFiles(jobID, files)
}

// UploadOutputFiles uploads result files preserving their validated relative
// paths (top-level artifacts and single-level {run_id}_trace/<file> paths),
// streaming the multipart body via io.Pipe so large uploads are not buffered in RAM.
func (c *Client) UploadOutputFiles(jobID uuid.UUID, files []OutputFile) error {
	pr, pw := io.Pipe()
	writer := multipart.NewWriter(pw)
	contentType := writer.FormDataContentType()

	go func() {
		for _, of := range files {
			f, err := os.Open(of.LocalPath)
			if err != nil {
				_ = pw.CloseWithError(fmt.Errorf("open %s: %w", of.LocalPath, err))
				return
			}

			rel := of.RelPath
			if rel == "" {
				rel = filepath.Base(of.LocalPath)
			}
			part, err := writer.CreateFormFile("file", rel)
			if err != nil {
				f.Close()
				_ = pw.CloseWithError(fmt.Errorf("create form file: %w", err))
				return
			}

			if _, err := io.Copy(part, f); err != nil {
				f.Close()
				_ = pw.CloseWithError(fmt.Errorf("copy file: %w", err))
				return
			}
			f.Close()
		}

		if err := writer.Close(); err != nil {
			_ = pw.CloseWithError(fmt.Errorf("close multipart writer: %w", err))
			return
		}
		_ = pw.Close()
	}()

	url := fmt.Sprintf("%s/api/internal/jobs/%s/output", c.baseURL, jobID)
	req, err := http.NewRequest("POST", url, pr)
	if err != nil {
		_ = pr.Close()
		return fmt.Errorf("create request: %w", err)
	}
	req.Header.Set("Content-Type", contentType)
	c.setAuth(req)

	resp, err := c.transferHTTPClient().Do(req)
	if err != nil {
		_ = pr.Close()
		return fmt.Errorf("upload output: %w", err)
	}
	defer drainAndClose(resp.Body)

	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(resp.Body)
		return fmt.Errorf("upload returned %d: %s", resp.StatusCode, body)
	}

	return nil
}

// FetchDataBundleResult contains the result of a data bundle fetch.
type FetchDataBundleResult struct {
	Data    []byte // tar.gz content (nil if not modified)
	Hash    string // content hash
	Changed bool   // true if new data was downloaded
}

// FetchDataBundle downloads the data bundle into memory, using the cached hash
// for If-None-Match. Delegates to FetchDataBundleStream so HTTP/ETag handling
// lives in one place.
func (c *Client) FetchDataBundle(currentHash string) (*FetchDataBundleResult, error) {
	res := &FetchDataBundleResult{Hash: currentHash}
	changed, err := c.FetchDataBundleStream(currentHash, func(r io.Reader, hash string) error {
		data, readErr := io.ReadAll(r)
		if readErr != nil {
			return fmt.Errorf("read data bundle: %w", readErr)
		}
		res.Data = data
		res.Hash = hash
		return nil
	})
	if err != nil {
		return nil, err
	}
	res.Changed = changed
	return res, nil
}

// FetchDataBundleStream streams the data bundle response body directly into
// onBundle without buffering the entire archive in memory via io.ReadAll.
func (c *Client) FetchDataBundleStream(currentHash string, onBundle func(r io.Reader, hash string) error) (changed bool, err error) {
	req, err := http.NewRequest("GET", c.baseURL+"/api/internal/data-bundle", nil)
	if err != nil {
		return false, fmt.Errorf("create request: %w", err)
	}
	c.setAuth(req)

	if currentHash != "" {
		req.Header.Set("If-None-Match", fmt.Sprintf(`"%s"`, currentHash))
	}

	resp, err := c.transferHTTPClient().Do(req)
	if err != nil {
		return false, fmt.Errorf("fetch data bundle: %w", err)
	}
	defer drainAndClose(resp.Body)

	if resp.StatusCode == http.StatusNotModified {
		return false, nil
	}

	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(resp.Body)
		return false, fmt.Errorf("data bundle returned %d: %s", resp.StatusCode, body)
	}

	hash := resp.Header.Get("ETag")
	if len(hash) >= 2 && hash[0] == '"' && hash[len(hash)-1] == '"' {
		hash = hash[1 : len(hash)-1]
	}
	if err := onBundle(resp.Body, hash); err != nil {
		return false, err
	}
	return true, nil
}

func (c *Client) sendJSON(method, path string, body any, result any) error {
	data, err := json.Marshal(body)
	if err != nil {
		return fmt.Errorf("marshal body: %w", err)
	}

	req, err := http.NewRequest(method, c.baseURL+path, bytes.NewReader(data))
	if err != nil {
		return fmt.Errorf("create request: %w", err)
	}
	req.Header.Set("Content-Type", "application/json")
	c.setAuth(req)

	resp, err := c.httpClient.Do(req)
	if err != nil {
		return fmt.Errorf("%s %s: %w", method, path, err)
	}
	defer drainAndClose(resp.Body)

	if resp.StatusCode >= 400 {
		respBody, _ := io.ReadAll(resp.Body)
		return fmt.Errorf("%s %s returned %d: %s", method, path, resp.StatusCode, respBody)
	}

	if result != nil {
		return json.NewDecoder(resp.Body).Decode(result)
	}
	return nil
}

func (c *Client) setAuth(req *http.Request) {
	if c.apiKey != "" {
		req.Header.Set("Authorization", "Bearer "+c.apiKey)
	}
}
