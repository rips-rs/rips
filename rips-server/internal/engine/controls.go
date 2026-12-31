package engine

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"
	"unicode"

	"github.com/google/uuid"
)

// CurrentControlCatalogVersion mirrors `actuarial_math::common::CURRENT_CONTROL_CATALOG_VERSION`
// and is frozen onto `jobs.control_catalog_version` at submission time (#631 CTL-01).
const CurrentControlCatalogVersion = "2026.12.19"

const (
	ResultQualityCompleted             = "completed"
	ResultQualityCompletedWithWarnings = "completed_with_warnings"
	ResultQualityIncomplete            = "incomplete"
	ResultQualityFailed                = "failed"

	PublicationEligible                = "eligible"
	PublicationEligibleWithDisclosures = "eligible_with_disclosures"
	PublicationResearchOnly            = "research_only"
	PublicationBlocked                 = "blocked"

	ControlSeverityRequired = "required"
	ControlSeverityAdvisory = "advisory"

	ControlStatePassed        = "passed"
	ControlStateFailed        = "failed"
	ControlStateWarning       = "warning"
	ControlStateNotApplicable = "not_applicable"
	ControlStateNotEvaluated  = "not_evaluated"

	verifyManifestTimeout = 15 * time.Second
	maxVerifyStderrBytes  = 512
)

// IsValidResultQuality reports whether s is a recognized ResultQuality enum value.
func IsValidResultQuality(s string) bool {
	switch s {
	case ResultQualityCompleted, ResultQualityCompletedWithWarnings, ResultQualityIncomplete, ResultQualityFailed:
		return true
	default:
		return false
	}
}

// IsValidPublicationStatus reports whether s is a recognized PublicationStatus enum value.
func IsValidPublicationStatus(s string) bool {
	switch s {
	case PublicationEligible, PublicationEligibleWithDisclosures, PublicationResearchOnly, PublicationBlocked:
		return true
	default:
		return false
	}
}

// IsValidControlSeverity reports whether s is a recognized ControlSeverity enum value.
func IsValidControlSeverity(s string) bool {
	return s == ControlSeverityRequired || s == ControlSeverityAdvisory
}

// IsValidControlOutcomeState reports whether s is a recognized ControlOutcome state.
func IsValidControlOutcomeState(s string) bool {
	switch s {
	case ControlStatePassed, ControlStateFailed, ControlStateWarning, ControlStateNotApplicable, ControlStateNotEvaluated:
		return true
	default:
		return false
	}
}

// ControlDefinition mirrors the authority fields of Rust `ControlDefinition`.
type ControlDefinition struct {
	ControlID string `json:"control_id"`
	Severity  string `json:"severity"`
}

// ControlCatalog mirrors Rust `ControlCatalog` exposed by `rips-engine inspect`.
type ControlCatalog struct {
	CatalogVersion string              `json:"catalog_version"`
	CatalogHash    string              `json:"catalog_hash"`
	Controls       []ControlDefinition `json:"controls"`
}

// Validate checks catalog identity, non-empty definitions, unique IDs, and severities.
func (c *ControlCatalog) Validate() error {
	if c == nil {
		return fmt.Errorf("control catalog is nil")
	}
	if strings.TrimSpace(c.CatalogVersion) == "" {
		return fmt.Errorf("control catalog version is empty")
	}
	if strings.TrimSpace(c.CatalogHash) == "" {
		return fmt.Errorf("control catalog hash is empty")
	}
	if len(c.Controls) == 0 {
		return fmt.Errorf("control catalog %q has no controls", c.CatalogVersion)
	}
	seen := make(map[string]struct{}, len(c.Controls))
	for _, def := range c.Controls {
		if strings.TrimSpace(def.ControlID) == "" {
			return fmt.Errorf("control catalog %q contains empty control_id", c.CatalogVersion)
		}
		if !IsValidControlSeverity(def.Severity) {
			return fmt.Errorf("control %q has invalid severity %q", def.ControlID, def.Severity)
		}
		if _, dup := seen[def.ControlID]; dup {
			return fmt.Errorf("control catalog %q contains duplicate control_id %q", c.CatalogVersion, def.ControlID)
		}
		seen[def.ControlID] = struct{}{}
	}
	return nil
}

// ResearchExceptionConfig mirrors Rust `ResearchExceptionConfig` (`controls.rs`).
type ResearchExceptionConfig struct {
	Actor                        string `json:"actor"`
	Reason                       string `json:"reason"`
	Scope                        string `json:"scope"`
	ApprovedAt                   string `json:"approved_at"`
	AllowIncompleteDistributions bool   `json:"allow_incomplete_distributions,omitempty"`
	AllowUnsupportedAssumptions  bool   `json:"allow_unsupported_assumptions,omitempty"`
	AllowRelaxedNumericalPolicy  bool   `json:"allow_relaxed_numerical_policy,omitempty"`
}

// canonicalSimpleFold maps each rune to the minimum rune in its unicode.SimpleFold
// orbit so equality matches strings.EqualFold / encoding/json field matching
// across ASCII and Unicode aliases (e.g. U+017F 'ſ' <-> 's', U+212A 'K' <-> 'k').
func canonicalSimpleFold(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for _, r := range s {
		minR := r
		for next := unicode.SimpleFold(r); next != r; next = unicode.SimpleFold(next) {
			if next < minR {
				minR = next
			}
		}
		b.WriteRune(minR)
	}
	return b.String()
}

func buildCanonicalKeyMap(keys ...string) map[string]string {
	m := make(map[string]string, len(keys))
	for _, k := range keys {
		m[canonicalSimpleFold(k)] = k
	}
	return m
}

var researchExceptionExactKeys = buildCanonicalKeyMap(
	"actor",
	"reason",
	"scope",
	"approved_at",
	"allow_incomplete_distributions",
	"allow_unsupported_assumptions",
	"allow_relaxed_numerical_policy",
)

var runConfigResearchExceptionExactKeys = buildCanonicalKeyMap(
	"research_exception",
)

func rejectDuplicateJSONKeys(raw []byte, foldAllObjects bool, exactRootKeys, exactAllKeys map[string]string) error {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	if err := walkJSONValue(dec, true, foldAllObjects, exactRootKeys, exactAllKeys); err != nil {
		return err
	}
	if _, err := dec.Token(); err != io.EOF {
		return fmt.Errorf("trailing JSON data")
	}
	return nil
}

func walkJSONValue(dec *json.Decoder, isRoot, foldAllObjects bool, exactRootKeys, exactAllKeys map[string]string) error {
	tok, err := dec.Token()
	if err != nil {
		return err
	}
	delim, ok := tok.(json.Delim)
	if !ok {
		return nil
	}
	switch delim {
	case '{':
		seen := make(map[string]struct{})
		for dec.More() {
			keyTok, err := dec.Token()
			if err != nil {
				return err
			}
			key, ok := keyTok.(string)
			if !ok {
				return fmt.Errorf("expected JSON object key string, got %T", keyTok)
			}
			var folded string
			needFold := foldAllObjects || isRoot || len(exactAllKeys) > 0
			if needFold {
				folded = canonicalSimpleFold(key)
			}
			if isRoot && len(exactRootKeys) > 0 {
				if canon, match := exactRootKeys[folded]; match && key != canon {
					return fmt.Errorf("non-canonical JSON key %q for %q", key, canon)
				}
			}
			if len(exactAllKeys) > 0 {
				if canon, match := exactAllKeys[folded]; match && key != canon {
					return fmt.Errorf("non-canonical JSON key %q for %q", key, canon)
				}
			}
			norm := key
			if foldAllObjects || isRoot {
				norm = folded
			}
			if _, dup := seen[norm]; dup {
				return fmt.Errorf("duplicate JSON key %q", key)
			}
			seen[norm] = struct{}{}
			if err := walkJSONValue(dec, false, foldAllObjects, nil, exactAllKeys); err != nil {
				return err
			}
		}
		end, err := dec.Token()
		if err != nil {
			return err
		}
		if end != json.Delim('}') {
			return fmt.Errorf("expected '}', got %v", end)
		}
		return nil
	case '[':
		for dec.More() {
			if err := walkJSONValue(dec, false, foldAllObjects, nil, exactAllKeys); err != nil {
				return err
			}
		}
		end, err := dec.Token()
		if err != nil {
			return err
		}
		if end != json.Delim(']') {
			return fmt.Errorf("expected ']', got %v", end)
		}
		return nil
	default:
		return fmt.Errorf("unexpected JSON delimiter %q", delim)
	}
}

// ParseResearchException strictly decodes a research_exception JSON object (rejecting unknown, duplicate, and null required/flag fields).
func ParseResearchException(raw json.RawMessage) (*ResearchExceptionConfig, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return nil, nil
	}
	if err := rejectDuplicateJSONKeys(trimmed, true, researchExceptionExactKeys, nil); err != nil {
		return nil, fmt.Errorf("decode research_exception: %w", err)
	}
	var wire struct {
		Actor                        *string         `json:"actor"`
		Reason                       *string         `json:"reason"`
		Scope                        *string         `json:"scope"`
		ApprovedAt                   *string         `json:"approved_at"`
		AllowIncompleteDistributions json.RawMessage `json:"allow_incomplete_distributions,omitempty"`
		AllowUnsupportedAssumptions  json.RawMessage `json:"allow_unsupported_assumptions,omitempty"`
		AllowRelaxedNumericalPolicy  json.RawMessage `json:"allow_relaxed_numerical_policy,omitempty"`
	}
	dec := json.NewDecoder(bytes.NewReader(trimmed))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&wire); err != nil {
		return nil, fmt.Errorf("decode research_exception: %w", err)
	}
	var trailing any
	if err := dec.Decode(&trailing); err != io.EOF {
		return nil, fmt.Errorf("decode research_exception: trailing JSON data")
	}
	if wire.Actor == nil {
		return nil, fmt.Errorf("decode research_exception: missing or null actor")
	}
	if wire.Reason == nil {
		return nil, fmt.Errorf("decode research_exception: missing or null reason")
	}
	if wire.Scope == nil {
		return nil, fmt.Errorf("decode research_exception: missing or null scope")
	}
	if wire.ApprovedAt == nil {
		return nil, fmt.Errorf("decode research_exception: missing or null approved_at")
	}
	parseOptionalBool := func(name string, rawFlag json.RawMessage) (bool, error) {
		bt := bytes.TrimSpace(rawFlag)
		if len(bt) == 0 {
			return false, nil
		}
		if bytes.Equal(bt, []byte("null")) {
			return false, fmt.Errorf("decode research_exception: %s must not be null", name)
		}
		var v bool
		if err := json.Unmarshal(bt, &v); err != nil {
			return false, fmt.Errorf("decode research_exception: invalid %s: %w", name, err)
		}
		return v, nil
	}
	allowInc, err := parseOptionalBool("allow_incomplete_distributions", wire.AllowIncompleteDistributions)
	if err != nil {
		return nil, err
	}
	allowUnsup, err := parseOptionalBool("allow_unsupported_assumptions", wire.AllowUnsupportedAssumptions)
	if err != nil {
		return nil, err
	}
	allowRelaxed, err := parseOptionalBool("allow_relaxed_numerical_policy", wire.AllowRelaxedNumericalPolicy)
	if err != nil {
		return nil, err
	}
	return &ResearchExceptionConfig{
		Actor:                        *wire.Actor,
		Reason:                       *wire.Reason,
		Scope:                        *wire.Scope,
		ApprovedAt:                   *wire.ApprovedAt,
		AllowIncompleteDistributions: allowInc,
		AllowUnsupportedAssumptions:  allowUnsup,
		AllowRelaxedNumericalPolicy:  allowRelaxed,
	}, nil
}

// Validate mirrors `ResearchExceptionConfig::validate` plus strict RFC3339 timestamp parsing.
func (e *ResearchExceptionConfig) Validate() error {
	if e == nil {
		return fmt.Errorf("research_exception is nil")
	}
	if strings.TrimSpace(e.Actor) == "" {
		return fmt.Errorf("research_exception.actor must be non-empty")
	}
	if strings.TrimSpace(e.Reason) == "" {
		return fmt.Errorf("research_exception.reason must be non-empty")
	}
	if strings.TrimSpace(e.ApprovedAt) == "" {
		return fmt.Errorf("research_exception.approved_at must be non-empty RFC3339 timestamp")
	}
	if _, err := time.Parse(time.RFC3339Nano, e.ApprovedAt); err != nil {
		return fmt.Errorf("research_exception.approved_at is invalid RFC3339 timestamp: %w", err)
	}
	hasScope := false
	for _, tok := range strings.Split(e.Scope, ",") {
		if strings.TrimSpace(tok) != "" {
			hasScope = true
			break
		}
	}
	if !hasScope {
		return fmt.Errorf("research_exception.scope must name 'all' or one or more control IDs")
	}
	return nil
}

// Equal reports whether two research exceptions match on all governed fields (with normalized instants).
func (e *ResearchExceptionConfig) Equal(other *ResearchExceptionConfig) bool {
	if e == nil || other == nil {
		return e == other
	}
	t1, err1 := time.Parse(time.RFC3339Nano, e.ApprovedAt)
	t2, err2 := time.Parse(time.RFC3339Nano, other.ApprovedAt)
	sameTime := (err1 == nil && err2 == nil && t1.Equal(t2)) || e.ApprovedAt == other.ApprovedAt
	return e.Actor == other.Actor &&
		e.Reason == other.Reason &&
		e.Scope == other.Scope &&
		sameTime &&
		e.AllowIncompleteDistributions == other.AllowIncompleteDistributions &&
		e.AllowUnsupportedAssumptions == other.AllowUnsupportedAssumptions &&
		e.AllowRelaxedNumericalPolicy == other.AllowRelaxedNumericalPolicy
}

type ControlOutcome struct {
	State  string `json:"state"`
	Reason string `json:"reason,omitempty"`
}

type ControlEvaluation struct {
	ControlID string         `json:"control_id"`
	Severity  string         `json:"severity"`
	Outcome   ControlOutcome `json:"outcome"`
}

type ControlSummaryMetrics struct {
	TotalDue                  int     `json:"total_due"`
	PassedCount               int     `json:"passed_count"`
	FailedCount               int     `json:"failed_count"`
	WarningCount              int     `json:"warning_count"`
	NotApplicableCount        int     `json:"not_applicable_count"`
	NotEvaluatedCount         int     `json:"not_evaluated_count"`
	FailedRequiredCount       int     `json:"failed_required_count"`
	NotEvaluatedRequiredCount int     `json:"not_evaluated_required_count"`
	ApplicableCount           int     `json:"applicable_count"`
	ExecutedApplicableCount   int     `json:"executed_applicable_count"`
	PassedOfTotalRatio        float64 `json:"passed_of_total_ratio"`
	ExecutedOfApplicableRatio float64 `json:"executed_of_applicable_ratio"`
}

type ControlEvaluationReport struct {
	CatalogVersion      string                `json:"catalog_version"`
	CatalogHash         string                `json:"catalog_hash"`
	Evaluations         []ControlEvaluation   `json:"evaluations"`
	Summary             ControlSummaryMetrics `json:"summary"`
	AdvisoryDisclosures []string              `json:"advisory_disclosures,omitempty"`
}

type CategoryDiagnosticSummary struct {
	WarningCount                int      `json:"warning_count"`
	ErrorCount                  int      `json:"error_count"`
	CriticalCount               int      `json:"critical_count"`
	AffectedBlocks              []string `json:"affected_blocks,omitempty"`
	AffectedPolicyScenarioPairs int      `json:"affected_policy_scenario_pairs"`
	FirstExample                string   `json:"first_example,omitempty"`
}

type DiagnosticRollup struct {
	InfoCount     int                                  `json:"info_count,omitempty"`
	WarningCount  int                                  `json:"warning_count"`
	ErrorCount    int                                  `json:"error_count"`
	CriticalCount int                                  `json:"critical_count"`
	Categories    map[string]CategoryDiagnosticSummary `json:"categories,omitempty"`
}

// ManifestAssurance holds the typed summary returned by `rips-engine verify-manifest`
// (`actuarial_math::common::ManifestAssuranceVerdict`).
type ManifestAssurance struct {
	RunID, Status, ResultQuality, PublicationStatus string
	TotalPolicies, SuccessfulPolicies               *int
	FailedPolicies                                  *int
	BlocksProcessed                                 *int
	TotalTransactions                               *int64
	ThresholdBreachCount                            int
	PolicyCoverageComplete                          *bool
	PolicyCoverageExpected                          *int
	PolicyCoverageByBlockCount                      *int
	ScenarioCoverageComplete                        *bool
	ScenarioCoverageExpected                        *int
	HasCompletenessDisclosure                       bool
	CatalogVersion, CatalogHash                     string
	ControlReport                                   *ControlEvaluationReport
	ControlReportRaw, DiagnosticRollupRaw           json.RawMessage
	DiagnosticRollup                                *DiagnosticRollup
	ResearchException                               *ResearchExceptionConfig
	HasResearchException                            bool
}

type manifestAssuranceVerdictWire struct {
	OK                         bool            `json:"ok"`
	Reason                     string          `json:"reason,omitempty"`
	RunID                      *string         `json:"run_id,omitempty"`
	Status                     *string         `json:"status,omitempty"`
	ResultQuality              *string         `json:"result_quality,omitempty"`
	PublicationStatus          *string         `json:"publication_status,omitempty"`
	TotalPolicies              *int            `json:"total_policies,omitempty"`
	SuccessfulPolicies         *int            `json:"successful_policies,omitempty"`
	FailedPolicies             *int            `json:"failed_policies,omitempty"`
	TotalTransactions          *int64          `json:"total_transactions,omitempty"`
	BlocksProcessed            *int            `json:"blocks_processed,omitempty"`
	ThresholdBreachCount       *int            `json:"threshold_breach_count,omitempty"`
	PolicyCoverageComplete     *bool           `json:"policy_coverage_complete,omitempty"`
	PolicyCoverageExpected     *int            `json:"policy_coverage_expected,omitempty"`
	PolicyCoverageByBlockCount *int            `json:"policy_coverage_by_block_count,omitempty"`
	ScenarioCoverageComplete   *bool           `json:"scenario_coverage_complete,omitempty"`
	ScenarioCoverageExpected   *int            `json:"scenario_coverage_expected,omitempty"`
	HasCompletenessDisclosure  *bool           `json:"has_completeness_disclosure,omitempty"`
	CatalogVersion             *string         `json:"catalog_version,omitempty"`
	CatalogHash                *string         `json:"catalog_hash,omitempty"`
	ControlReportRaw           json.RawMessage `json:"control_report,omitempty"`
	DiagnosticRollupRaw        json.RawMessage `json:"diagnostic_rollup,omitempty"`
	ResearchExceptionRaw       json.RawMessage `json:"research_exception,omitempty"`
}

func decodeSingleVerdict(stdout []byte) (*manifestAssuranceVerdictWire, error) {
	trimmed := bytes.TrimSpace(stdout)
	if len(trimmed) == 0 {
		return nil, fmt.Errorf("empty verifier stdout")
	}
	var wire manifestAssuranceVerdictWire
	dec := json.NewDecoder(bytes.NewReader(trimmed))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&wire); err != nil {
		return nil, fmt.Errorf("decode verifier verdict JSON: %w", err)
	}
	var trailing any
	if err := dec.Decode(&trailing); err != io.EOF {
		return nil, fmt.Errorf("trailing data in verifier verdict JSON")
	}
	return &wire, nil
}

func compactJSON(raw json.RawMessage) (json.RawMessage, error) {
	var buf bytes.Buffer
	if err := json.Compact(&buf, raw); err != nil {
		return nil, err
	}
	return append(json.RawMessage(nil), buf.Bytes()...), nil
}

func boundedStderr(b []byte) string {
	s := strings.TrimSpace(string(b))
	if len(s) > maxVerifyStderrBytes {
		return s[:maxVerifyStderrBytes] + "..."
	}
	return s
}

// ReadManifestAssurance resolves manifestPath safely inside runsDir and invokes
// `rips-engine verify-manifest --manifest <PATH> --expected-run-id <UUID>` as the
// single canonical authority for RunManifest schema and mathematical invariants (#862).
func ReadManifestAssurance(ctx context.Context, engineBinary, runsDir, manifestPath, expectedRunID string) (*ManifestAssurance, error) {
	expected := strings.TrimSpace(expectedRunID)
	if expected == "" {
		return nil, fmt.Errorf("expected run_id is required to verify manifest")
	}
	if _, err := uuid.Parse(expected); err != nil {
		return nil, fmt.Errorf("invalid expected run_id %q: %w", expected, err)
	}
	bin := strings.TrimSpace(engineBinary)
	if bin == "" {
		return nil, fmt.Errorf("engine binary path is required to verify manifest")
	}
	path, err := resolveSafeManifestPath(runsDir, manifestPath, expected)
	if err != nil {
		return nil, err
	}

	if ctx == nil {
		ctx = context.Background()
	}
	runCtx, cancel := context.WithTimeout(ctx, verifyManifestTimeout)
	defer cancel()

	cmd := exec.CommandContext(runCtx, bin, "verify-manifest", "--manifest", path, "--expected-run-id", expected)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) && exitErr.ExitCode() == 1 {
			if wire, dErr := decodeSingleVerdict(stdout.Bytes()); dErr == nil && !wire.OK && strings.TrimSpace(wire.Reason) != "" {
				return nil, fmt.Errorf("manifest verification failed: %s", strings.TrimSpace(wire.Reason))
			}
		}
		if s := boundedStderr(stderr.Bytes()); s != "" {
			return nil, fmt.Errorf("run %s verify-manifest: %w: %s", filepath.Base(bin), err, s)
		}
		return nil, fmt.Errorf("run %s verify-manifest: %w", filepath.Base(bin), err)
	}

	wire, err := decodeSingleVerdict(stdout.Bytes())
	if err != nil {
		return nil, err
	}
	if !wire.OK {
		reason := strings.TrimSpace(wire.Reason)
		if reason == "" {
			reason = "verifier returned ok=false on exit 0"
		}
		return nil, fmt.Errorf("manifest verification failed: %s", reason)
	}
	if wire.RunID == nil || strings.TrimSpace(*wire.RunID) == "" {
		return nil, fmt.Errorf("verifier verdict missing run_id")
	}
	runID := strings.TrimSpace(*wire.RunID)
	if runID != expected {
		return nil, fmt.Errorf("manifest run_id %q does not match expected run_id %q", runID, expected)
	}
	if wire.ResultQuality == nil || !IsValidResultQuality(strings.TrimSpace(*wire.ResultQuality)) {
		return nil, fmt.Errorf("verifier verdict has missing or invalid result_quality")
	}
	if wire.PublicationStatus == nil || !IsValidPublicationStatus(strings.TrimSpace(*wire.PublicationStatus)) {
		return nil, fmt.Errorf("verifier verdict has missing or invalid publication_status")
	}
	checkNonNegInt := func(name string, p *int) error {
		if p != nil && *p < 0 {
			return fmt.Errorf("verifier verdict has negative %s: %d", name, *p)
		}
		return nil
	}
	if err := checkNonNegInt("total_policies", wire.TotalPolicies); err != nil {
		return nil, err
	}
	if err := checkNonNegInt("successful_policies", wire.SuccessfulPolicies); err != nil {
		return nil, err
	}
	if err := checkNonNegInt("failed_policies", wire.FailedPolicies); err != nil {
		return nil, err
	}
	if err := checkNonNegInt("blocks_processed", wire.BlocksProcessed); err != nil {
		return nil, err
	}
	if err := checkNonNegInt("threshold_breach_count", wire.ThresholdBreachCount); err != nil {
		return nil, err
	}
	if err := checkNonNegInt("policy_coverage_expected", wire.PolicyCoverageExpected); err != nil {
		return nil, err
	}
	if err := checkNonNegInt("policy_coverage_by_block_count", wire.PolicyCoverageByBlockCount); err != nil {
		return nil, err
	}
	if err := checkNonNegInt("scenario_coverage_expected", wire.ScenarioCoverageExpected); err != nil {
		return nil, err
	}
	if wire.TotalTransactions != nil && *wire.TotalTransactions < 0 {
		return nil, fmt.Errorf("verifier verdict has negative total_transactions: %d", *wire.TotalTransactions)
	}

	repTrim := bytes.TrimSpace(wire.ControlReportRaw)
	if len(repTrim) == 0 || bytes.Equal(repTrim, []byte("null")) {
		return nil, fmt.Errorf("verifier verdict missing control_report")
	}
	var rep ControlEvaluationReport
	if err := json.Unmarshal(repTrim, &rep); err != nil {
		return nil, fmt.Errorf("decode verifier control_report: %w", err)
	}
	if strings.TrimSpace(rep.CatalogVersion) == "" || strings.TrimSpace(rep.CatalogHash) == "" {
		return nil, fmt.Errorf("verifier control_report missing catalog_version or catalog_hash")
	}
	repCompact, err := compactJSON(repTrim)
	if err != nil {
		return nil, fmt.Errorf("compact verifier control_report: %w", err)
	}

	catVer := rep.CatalogVersion
	if wire.CatalogVersion != nil && strings.TrimSpace(*wire.CatalogVersion) != "" {
		ver := strings.TrimSpace(*wire.CatalogVersion)
		if ver != rep.CatalogVersion {
			return nil, fmt.Errorf("verifier catalog_version %q disagrees with control_report catalog_version %q", ver, rep.CatalogVersion)
		}
		catVer = ver
	}
	catHash := rep.CatalogHash
	if wire.CatalogHash != nil && strings.TrimSpace(*wire.CatalogHash) != "" {
		h := strings.TrimSpace(*wire.CatalogHash)
		if h != rep.CatalogHash {
			return nil, fmt.Errorf("verifier catalog_hash %q disagrees with control_report catalog_hash %q", h, rep.CatalogHash)
		}
		catHash = h
	}

	out := &ManifestAssurance{
		RunID:                      runID,
		ResultQuality:              strings.TrimSpace(*wire.ResultQuality),
		PublicationStatus:          strings.TrimSpace(*wire.PublicationStatus),
		TotalPolicies:              wire.TotalPolicies,
		SuccessfulPolicies:         wire.SuccessfulPolicies,
		FailedPolicies:             wire.FailedPolicies,
		BlocksProcessed:            wire.BlocksProcessed,
		TotalTransactions:          wire.TotalTransactions,
		PolicyCoverageComplete:     wire.PolicyCoverageComplete,
		PolicyCoverageExpected:     wire.PolicyCoverageExpected,
		PolicyCoverageByBlockCount: wire.PolicyCoverageByBlockCount,
		ScenarioCoverageComplete:   wire.ScenarioCoverageComplete,
		ScenarioCoverageExpected:   wire.ScenarioCoverageExpected,
		CatalogVersion:             catVer,
		CatalogHash:                catHash,
		ControlReport:              &rep,
		ControlReportRaw:           repCompact,
	}
	if wire.Status != nil {
		out.Status = strings.TrimSpace(*wire.Status)
	}
	if wire.ThresholdBreachCount != nil {
		out.ThresholdBreachCount = *wire.ThresholdBreachCount
	}
	if wire.HasCompletenessDisclosure != nil {
		out.HasCompletenessDisclosure = *wire.HasCompletenessDisclosure
	}
	if rollTrim := bytes.TrimSpace(wire.DiagnosticRollupRaw); len(rollTrim) > 0 && !bytes.Equal(rollTrim, []byte("null")) {
		var roll DiagnosticRollup
		if err := json.Unmarshal(rollTrim, &roll); err != nil {
			return nil, fmt.Errorf("decode verifier diagnostic_rollup: %w", err)
		}
		rollCompact, err := compactJSON(rollTrim)
		if err != nil {
			return nil, fmt.Errorf("compact verifier diagnostic_rollup: %w", err)
		}
		out.DiagnosticRollup = &roll
		out.DiagnosticRollupRaw = rollCompact
	}
	if excTrim := bytes.TrimSpace(wire.ResearchExceptionRaw); len(excTrim) > 0 && !bytes.Equal(excTrim, []byte("null")) {
		exc, err := ParseResearchException(excTrim)
		if err != nil {
			return nil, fmt.Errorf("decode verifier research_exception: %w", err)
		}
		out.ResearchException = exc
		out.HasResearchException = exc != nil
	}
	return out, nil
}

func resolveSafeManifestPath(runsDir, manifestPath, expectedRunID string) (string, error) {
	isRegularFile := func(p string) (bool, error) {
		info, err := os.Stat(p)
		if err != nil {
			return false, err
		}
		if info.IsDir() {
			return false, fmt.Errorf("manifest path %q is a directory", filepath.Base(p))
		}
		return true, nil
	}

	if manifestPath != "" {
		clean := filepath.Clean(manifestPath)
		base := filepath.Base(clean)
		if runsDir != "" {
			cleanRuns := filepath.Clean(runsDir)
			prefix := cleanRuns + string(os.PathSeparator)
			if !strings.HasPrefix(clean, prefix) {
				// Reject traversal segments or any path outside runsDir whose basename
				// does not match the expected run's canonical `<expectedRunID>.json` or
				// scenario summary `<expectedRunID>_scenarios.json`.
				if strings.Contains(manifestPath, "..") || base == "." || base == ".." || !strings.HasSuffix(base, ".json") {
					return "", fmt.Errorf("manifest path %q escapes runs directory", manifestPath)
				}
				if expectedRunID == "" || (base != expectedRunID+".json" && base != expectedRunID+"_scenarios.json") {
					return "", fmt.Errorf("manifest path %q escapes runs directory", manifestPath)
				}
				remapped := filepath.Join(cleanRuns, expectedRunID+".json")
				if !strings.HasPrefix(remapped, prefix) {
					return "", fmt.Errorf("manifest path %q escapes runs directory", manifestPath)
				}
				ok, err := isRegularFile(remapped)
				if ok {
					return remapped, nil
				}
				if err != nil && !os.IsNotExist(err) {
					return "", fmt.Errorf("stat manifest %q: %w", filepath.Base(remapped), err)
				}
				return "", fmt.Errorf("manifest path %q not found in runs directory", manifestPath)
			}
		}
		target := clean
		if expectedRunID != "" && base == expectedRunID+"_scenarios.json" {
			target = filepath.Join(filepath.Dir(clean), expectedRunID+".json")
		}
		ok, err := isRegularFile(target)
		if ok {
			return target, nil
		}
		if err != nil && !os.IsNotExist(err) {
			return "", fmt.Errorf("stat manifest %q: %w", filepath.Base(target), err)
		}
		return "", fmt.Errorf("manifest file %q not found", filepath.Base(target))
	}

	if runsDir != "" && expectedRunID != "" {
		if _, err := uuid.Parse(expectedRunID); err != nil {
			return "", fmt.Errorf("invalid run_id %q: %w", expectedRunID, err)
		}
		canon := filepath.Join(filepath.Clean(runsDir), expectedRunID+".json")
		ok, err := isRegularFile(canon)
		if ok {
			return canon, nil
		}
		if err != nil && !os.IsNotExist(err) {
			return "", fmt.Errorf("stat manifest %q: %w", filepath.Base(canon), err)
		}
		return "", fmt.Errorf("manifest file %q not found", filepath.Base(canon))
	}

	return "", fmt.Errorf("manifest path and runs directory unavailable for run %q", expectedRunID)
}

// AssuranceVerificationInput supplies all independent control-plane inputs needed
// to produce one coherent, fail-closed completion decision (#847, #862).
type AssuranceVerificationInput struct {
	EventRunID              string
	ExpectedRunID           string // from EventRunStarted or already-established job.RunID, when known
	EventStatus             string
	EventResultQuality      string
	EventPublication        string
	EventTotalPolicies      int
	EventSuccessfulPolicies int
	FailedPolicies          int
	EventBlocksProcessed    int
	EventTotalTransactions  int64
	FrozenCatalogVersion    string
	TrustedCatalog          *ControlCatalog
	RunConfigRaw            json.RawMessage
	Manifest                *ManifestAssurance
	ManifestErr             error
}

// AssuranceDecision is the single resolved assurance outcome for a completion.
type AssuranceDecision struct {
	ResultQuality     string
	PublicationStatus string
	Reason            string // non-empty whenever publication is blocked or research_only, or evidence failed verification
	AttachReport      bool   // true only when Manifest.ControlReport passed identity/catalog checks
	AttachRollup      bool   // true when Manifest.DiagnosticRollup is readable and belongs to this run
}

func blockedDecision(rq, reason string, attachRollup bool) AssuranceDecision {
	if rq != ResultQualityFailed && rq != ResultQualityIncomplete {
		rq = ResultQualityIncomplete
	}
	return AssuranceDecision{
		ResultQuality:     rq,
		PublicationStatus: PublicationBlocked,
		Reason:            reason,
		AttachReport:      false,
		AttachRollup:      attachRollup,
	}
}

func nonEligiblePublicationReason(resultQuality, publicationStatus string, report *ControlEvaluationReport) string {
	switch publicationStatus {
	case PublicationResearchOnly:
		return "authorized research_exception active; barred from production release"
	case PublicationBlocked:
		if resultQuality == ResultQualityFailed {
			return "result_quality is failed"
		}
		if resultQuality == ResultQualityIncomplete {
			return "result_quality is incomplete"
		}
		if report != nil && report.Summary.FailedRequiredCount > 0 {
			return fmt.Sprintf("%d required control(s) failed", report.Summary.FailedRequiredCount)
		}
		if report != nil && report.Summary.NotEvaluatedRequiredCount > 0 {
			return fmt.Sprintf("%d required control(s) not evaluated", report.Summary.NotEvaluatedRequiredCount)
		}
		return "publication blocked by control evaluation"
	default:
		return ""
	}
}

// VerifyCompletionAssurance enforces Go's control-plane guarantees on top of the
// verified manifest verdict produced by `rips-engine verify-manifest` (#847, #862):
// run identity, frozen catalog binding, event-vs-manifest agreement, and strict
// `run_config.research_exception` reconciliation.
func VerifyCompletionAssurance(in AssuranceVerificationInput) AssuranceDecision {
	hasRollup := in.Manifest != nil && in.Manifest.DiagnosticRollup != nil

	eventRunID := strings.TrimSpace(in.EventRunID)
	if eventRunID == "" {
		return blockedDecision(ResultQualityIncomplete, "missing run_id on completion event", false)
	}
	if _, err := uuid.Parse(eventRunID); err != nil {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("invalid completion run_id %q: %v", eventRunID, err), false)
	}
	if exp := strings.TrimSpace(in.ExpectedRunID); exp != "" && eventRunID != exp {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("completion run_id %q disagrees with established run_id %q", eventRunID, exp), false)
	}
	if strings.TrimSpace(in.FrozenCatalogVersion) == "" {
		return blockedDecision(ResultQualityIncomplete, "missing frozen control_catalog_version on job", hasRollup)
	}
	if in.TrustedCatalog == nil {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("trusted control catalog metadata unavailable for version %q", in.FrozenCatalogVersion), hasRollup)
	}
	if err := in.TrustedCatalog.Validate(); err != nil {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("invalid trusted control catalog metadata: %v", err), hasRollup)
	}
	if in.TrustedCatalog.CatalogVersion != in.FrozenCatalogVersion {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("trusted control catalog version %q does not match frozen version %q", in.TrustedCatalog.CatalogVersion, in.FrozenCatalogVersion), hasRollup)
	}
	if in.ManifestErr != nil {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("unreadable or invalid manifest assurance: %v", in.ManifestErr), false)
	}
	if in.Manifest == nil {
		return blockedDecision(ResultQualityIncomplete, "missing manifest assurance evidence", false)
	}
	if in.Manifest.RunID != eventRunID {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("manifest run_id %q does not match completion run_id %q", in.Manifest.RunID, eventRunID), false)
	}
	if !IsValidResultQuality(in.Manifest.ResultQuality) {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("missing or unrecognized manifest result_quality %q", in.Manifest.ResultQuality), hasRollup)
	}
	if !IsValidPublicationStatus(in.Manifest.PublicationStatus) {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("missing or unrecognized manifest publication_status %q", in.Manifest.PublicationStatus), hasRollup)
	}
	if evRQ := strings.TrimSpace(in.EventResultQuality); evRQ != "" {
		if !IsValidResultQuality(evRQ) {
			return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("unrecognized event result_quality %q", evRQ), hasRollup)
		}
		if evRQ != in.Manifest.ResultQuality {
			return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("event result_quality %q disagrees with manifest result_quality %q", evRQ, in.Manifest.ResultQuality), hasRollup)
		}
	}
	if evPS := strings.TrimSpace(in.EventPublication); evPS != "" {
		if !IsValidPublicationStatus(evPS) {
			return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("unrecognized event publication_status %q", evPS), hasRollup)
		}
		if evPS != in.Manifest.PublicationStatus {
			return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("event publication_status %q disagrees with manifest publication_status %q", evPS, in.Manifest.PublicationStatus), hasRollup)
		}
	}
	if evSt := strings.TrimSpace(in.EventStatus); evSt != "" && evSt != "completed" {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("completion event status %q contradicts completion", evSt), hasRollup)
	}
	if in.Manifest.Status != "" && in.Manifest.Status != "completed" {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("manifest status %q contradicts completion", in.Manifest.Status), hasRollup)
	}
	if in.EventTotalPolicies < 0 {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("negative event total_policies %d", in.EventTotalPolicies), hasRollup)
	}
	if in.EventSuccessfulPolicies < 0 {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("negative event successful_policies %d", in.EventSuccessfulPolicies), hasRollup)
	}
	if in.FailedPolicies < 0 {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("negative event failed_policies %d", in.FailedPolicies), hasRollup)
	}
	if in.EventBlocksProcessed < 0 {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("negative event blocks_processed %d", in.EventBlocksProcessed), hasRollup)
	}
	if in.EventTotalTransactions < 0 {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("negative event total_transactions %d", in.EventTotalTransactions), hasRollup)
	}
	if in.EventTotalPolicies > 0 {
		if in.EventSuccessfulPolicies > in.EventTotalPolicies {
			return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("event successful_policies (%d) exceeds total_policies (%d)", in.EventSuccessfulPolicies, in.EventTotalPolicies), hasRollup)
		}
		if in.EventSuccessfulPolicies+in.FailedPolicies < in.EventTotalPolicies {
			return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("event policy counts inconsistent: successful (%d) + failed (%d) < total (%d)", in.EventSuccessfulPolicies, in.FailedPolicies, in.EventTotalPolicies), hasRollup)
		}
	}
	if in.Manifest.FailedPolicies != nil && *in.Manifest.FailedPolicies != in.FailedPolicies {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("event failed_policies %d disagrees with manifest failed_policies %d", in.FailedPolicies, *in.Manifest.FailedPolicies), hasRollup)
	}
	effectiveFailed := in.FailedPolicies
	if in.Manifest.FailedPolicies != nil && *in.Manifest.FailedPolicies > effectiveFailed {
		effectiveFailed = *in.Manifest.FailedPolicies
	}
	if in.Manifest.TotalPolicies != nil && in.EventTotalPolicies != *in.Manifest.TotalPolicies {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("event total_policies %d disagrees with manifest total_policies %d", in.EventTotalPolicies, *in.Manifest.TotalPolicies), hasRollup)
	}
	if in.Manifest.SuccessfulPolicies != nil && in.EventSuccessfulPolicies != *in.Manifest.SuccessfulPolicies {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("event successful_policies %d disagrees with manifest successful_policies %d", in.EventSuccessfulPolicies, *in.Manifest.SuccessfulPolicies), hasRollup)
	}
	if in.Manifest.BlocksProcessed != nil && in.EventBlocksProcessed != *in.Manifest.BlocksProcessed {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("event blocks_processed %d disagrees with manifest blocks_processed %d", in.EventBlocksProcessed, *in.Manifest.BlocksProcessed), hasRollup)
	}
	// Note: projection.rs writes RunManifest with total_transactions=0 before ClickHouse
	// ledger writes compute the final tx_count emitted on run_completed, so only reject
	// disagreement when the manifest already records a positive count.
	if in.Manifest.TotalTransactions != nil && *in.Manifest.TotalTransactions > 0 && in.EventTotalTransactions != *in.Manifest.TotalTransactions {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("event total_transactions %d disagrees with manifest total_transactions %d", in.EventTotalTransactions, *in.Manifest.TotalTransactions), hasRollup)
	}
	if effectiveFailed > 0 && (in.Manifest.ResultQuality == ResultQualityCompleted || in.Manifest.ResultQuality == ResultQualityCompletedWithWarnings) {
		return blockedDecision(ResultQualityIncomplete, fmt.Sprintf("result_quality %q contradicts %d failed policies", in.Manifest.ResultQuality, effectiveFailed), hasRollup)
	}
	if in.Manifest.ControlReport == nil {
		return blockedDecision(in.Manifest.ResultQuality, "missing control_report in manifest", hasRollup)
	}

	rep := in.Manifest.ControlReport
	if in.Manifest.CatalogVersion != "" && in.Manifest.CatalogVersion != rep.CatalogVersion {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("manifest catalog_version %q disagrees with control_report catalog_version %q", in.Manifest.CatalogVersion, rep.CatalogVersion), hasRollup)
	}
	if in.Manifest.CatalogHash != "" && in.Manifest.CatalogHash != rep.CatalogHash {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("manifest catalog_hash %q disagrees with control_report catalog_hash %q", in.Manifest.CatalogHash, rep.CatalogHash), hasRollup)
	}
	if rep.CatalogVersion != in.FrozenCatalogVersion {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("control_report catalog_version %q does not match frozen version %q", rep.CatalogVersion, in.FrozenCatalogVersion), hasRollup)
	}
	if rep.CatalogHash == "" || rep.CatalogHash != in.TrustedCatalog.CatalogHash {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("control_report catalog_hash %q does not match trusted hash %q for version %q", rep.CatalogHash, in.TrustedCatalog.CatalogHash, in.FrozenCatalogVersion), hasRollup)
	}

	// Reconcile authoritative job-level research_exception across run_config and manifest.
	cfgExc, err := extractConfigResearchException(in.RunConfigRaw)
	if err != nil {
		return blockedDecision(in.Manifest.ResultQuality, fmt.Sprintf("invalid job run_config research_exception: %v", err), hasRollup)
	}
	if cfgExc != nil || in.Manifest.HasResearchException {
		if cfgExc != nil && !in.Manifest.HasResearchException {
			return blockedDecision(in.Manifest.ResultQuality, "job run_config declares research_exception missing from manifest", hasRollup)
		}
		if cfgExc == nil && in.Manifest.HasResearchException {
			return blockedDecision(in.Manifest.ResultQuality, "manifest declares research_exception absent from job run_config", hasRollup)
		}
		if !cfgExc.Equal(in.Manifest.ResearchException) {
			return blockedDecision(in.Manifest.ResultQuality, "manifest research_exception disagrees with job run_config", hasRollup)
		}
		if err := in.Manifest.ResearchException.Validate(); err != nil {
			return blockedDecision(in.Manifest.ResultQuality, err.Error(), hasRollup)
		}
		if in.Manifest.PublicationStatus == PublicationEligible || in.Manifest.PublicationStatus == PublicationEligibleWithDisclosures {
			return AssuranceDecision{
				ResultQuality:     in.Manifest.ResultQuality,
				PublicationStatus: PublicationBlocked,
				Reason:            fmt.Sprintf("manifest publication_status %q contradicts active research_exception", in.Manifest.PublicationStatus),
				AttachReport:      true,
				AttachRollup:      hasRollup,
			}
		}
	}

	return AssuranceDecision{
		ResultQuality:     in.Manifest.ResultQuality,
		PublicationStatus: in.Manifest.PublicationStatus,
		Reason:            nonEligiblePublicationReason(in.Manifest.ResultQuality, in.Manifest.PublicationStatus, rep),
		AttachReport:      true,
		AttachRollup:      hasRollup,
	}
}

func extractConfigResearchException(raw json.RawMessage) (*ResearchExceptionConfig, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return nil, nil
	}
	if err := rejectDuplicateJSONKeys(trimmed, false, runConfigResearchExceptionExactKeys, nil); err != nil {
		return nil, fmt.Errorf("parse run_config: %w", err)
	}
	var holder struct {
		ResearchException json.RawMessage `json:"research_exception"`
	}
	if err := json.Unmarshal(trimmed, &holder); err != nil {
		return nil, fmt.Errorf("parse run_config: %w", err)
	}
	return ParseResearchException(holder.ResearchException)
}
