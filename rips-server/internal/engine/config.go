package engine

import (
	"bytes"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

// RunConfig is the JSON configuration passed to rips-engine via --config.
// Mirrors the Rust RunConfig struct in src/engine.rs.
type RunConfig struct {
	RunName                   string           `json:"run_name,omitempty"`
	Owner                     string           `json:"owner,omitempty"`
	ProjectionDate            string           `json:"projection_date"`
	Products                  []string         `json:"products,omitempty"`
	ContractFile              string           `json:"contract_file,omitempty"`
	ContractSource            string           `json:"contract_source,omitempty"`
	ContractSnapshot          string           `json:"contract_snapshot,omitempty"`
	ProjectionMonths          *int             `json:"projection_months,omitempty"`
	InnerLoop                 *InnerLoopConfig `json:"inner_loop,omitempty"`
	AssetModel                string           `json:"asset_model,omitempty"`
	Parallel                  *bool            `json:"parallel,omitempty"`
	PremiumFactor             *float64         `json:"premium_factor,omitempty"`
	ProductMappings           string           `json:"product_mappings,omitempty"`
	ReinsuranceConfig         string           `json:"reinsurance_config,omitempty"`
	BucketsFile               string           `json:"buckets_file,omitempty"`
	WithdrawalsFile           string           `json:"withdrawals_file,omitempty"`
	HoldingsFile              string           `json:"holdings_file,omitempty"`
	CreditSpreadFile          string           `json:"credit_spread_file,omitempty"`
	CreditSpreadUltimateFile  string           `json:"credit_spread_ultimate_file,omitempty"`
	CreditSpreadGradingMonths *int             `json:"credit_spread_grading_months,omitempty"`
	Attribution               bool             `json:"attribution,omitempty"`
	JobType                   string           `json:"job_type,omitempty"`
	ScenarioDir               string           `json:"scenario_dir,omitempty"`
	MaxScenarios              *int             `json:"max_scenarios,omitempty"`
	CreditedRateOverride      *float64         `json:"credited_rate_override,omitempty"`
	MortalityMultiplier       *float64         `json:"mortality_multiplier,omitempty"`
	LapseScale                *float64         `json:"lapse_scale,omitempty"`

	// RateShock is the DIRSA modifier shock applied to a stochastic scenario
	// set (run-scenarios) after loading. Used by sensitivity analysis to
	// isolate rate effects from scenario dispersion. Mirrors the Rust
	// Option<TreasuryRateShock> field on RunConfig.
	RateShock *TreasuryRateShock `json:"rate_shock,omitempty"`

	// Dirsa is the DIRSA source configuration consumed by the run-dirsa
	// subcommand. Required when JobType == "dirsa"; ignored otherwise.
	// Mirrors the Rust Option<DirsaRunSpec> field on RunConfig.
	Dirsa *DirsaSpec `json:"dirsa,omitempty"`

	// DirectionChangeDetection enables the ALM direction-change detector
	// (see docs/error_and_warning_logging.md). Omit or set enabled=false
	// to preserve existing run behaviour. Threshold overrides are
	// optional; unset fields fall back to engine defaults.
	DirectionChangeDetection *DirectionChangeDetectionSpec `json:"direction_change_detection,omitempty"`

	// Audit selects policies for the audit detail rollforward and
	// (when CaptureCalculationTrace is true) for the per-policy
	// calculation-trace JSONL. Mirrors the Rust AuditConfig at
	// `src/engine.rs::AuditConfig`. Nil means no audit output.
	Audit *AuditConfig `json:"audit,omitempty"`

	// Tracestore controls which ClickHouse trace tables the engine writes at
	// end-of-run and which source the audit endpoint reads from. Nil means no
	// tracestore writes — existing run behaviour is unchanged. Mirrors the
	// Rust TracestoreConfig at `src/engine.rs::TracestoreConfig`.
	Tracestore *TracestoreConfig `json:"tracestore,omitempty"`

	// ProjectionAssumptions is an optional path (relative to data_dir or
	// absolute) to a TOML file that overrides per-run policyholder behavior
	// assumptions (lapse_prevention, premium_strategy, withdrawal_rate,
	// loan_utilization_rate). When empty/nil the engine uses programmatic
	// defaults. Mirrors the Rust Option<String> field on RunConfig.
	// See docs/products/projection_assumptions_reference.md for the file format.
	ProjectionAssumptions string `json:"projection_assumptions,omitempty"`

	// OuterLoopAssumptionBundle names the bundle that drives the outer-loop
	// projection (assumption-bundle Step 5 / REQ-091). Nil = let the engine
	// resolve the product's best_estimate (then statutory) default. Mirrors
	// the Rust Option<String> field on RunConfig.
	OuterLoopAssumptionBundle *string `json:"outer_loop_assumption_bundle,omitempty"`

	// BasisOverrides maps a basis name (e.g. "statutory") to a bundle id that
	// overrides the product TOML's default for that basis (Step 5 / REQ-092).
	// Empty = product defaults. Mirrors the Rust BTreeMap<String, String>.
	BasisOverrides map[string]string `json:"basis_overrides,omitempty"`

	// ValuationElections maps a regulatory transition election key (e.g.
	// "vm20_2027_transition") to an elected value (e.g. "retrospective_all")
	// consumed by versioned [[valuation_rules]] applicability routing
	// (spec/valuation-versioning, #628 Track 3A, #639 VAL-01). Mirrors the Rust
	// BTreeMap<String, String> field on RunConfig.
	ValuationElections map[string]string `json:"valuation_elections,omitempty"`

	// NumericalPolicyFile is an optional TOML override file path (relative to
	// data_dir or absolute) applied onto the compiled default NumericalPolicy
	// at preflight (spec/numerical-policy, #642 NUM-01). Mirrors the Rust
	// Option<String> field on RunConfig.
	NumericalPolicyFile *string `json:"numerical_policy_file,omitempty"`

	// Engine-passthrough sections, carried opaquely as raw JSON from
	// jobs.CreateJobRequest to the --config file. Content is validated by the
	// Rust RunConfig deserializer (deny_unknown_fields) at dispatch; the
	// paired golden tests pin the field surface on both sides.
	CreditedRateStrategies json.RawMessage `json:"credited_rate_strategies,omitempty"`
	NewMoneyCrediting      json.RawMessage `json:"new_money_crediting,omitempty"`
	BlockAdjustments       json.RawMessage `json:"block_adjustments,omitempty"`
	// Blocks / BlocksFile declare which products share one asset portfolio
	// (issue #101 phase 3b). Passed through opaquely like the other nested
	// sections — the engine owns their shape, and mirroring it here would
	// re-create the struct drift these fields exist to prevent.
	Blocks                     json.RawMessage      `json:"blocks,omitempty"`
	BlocksFile                 *string              `json:"blocks_file,omitempty"`
	ScenarioBasedReserves      json.RawMessage      `json:"scenario_based_reserves,omitempty"`
	ParWlOpening               json.RawMessage      `json:"par_wl_opening,omitempty"`
	Reinvestment               json.RawMessage      `json:"reinvestment,omitempty"`
	RemoteWorkers              json.RawMessage      `json:"remote_workers,omitempty"`
	UseGpu                     *bool                `json:"use_gpu,omitempty"`
	FullMechanicsHorizonMonths *uint32              `json:"full_mechanics_horizon_months,omitempty"`
	CteAggregationGrouping     json.RawMessage      `json:"cte_aggregation_grouping,omitempty"`
	ReconciliationMode         json.RawMessage      `json:"reconciliation_mode,omitempty"`
	DecrementMode              *DecrementModeConfig `json:"decrement_mode,omitempty"`
	ReserveMeasure             json.RawMessage      `json:"reserve_measure,omitempty"`
	ErrorThresholds            json.RawMessage      `json:"error_thresholds,omitempty"`
	ModelRisk                  json.RawMessage      `json:"model_risk,omitempty"`
	VaGreeks                   json.RawMessage      `json:"va_greeks,omitempty"`
	UlGreeks                   json.RawMessage      `json:"ul_greeks,omitempty"`
	DynamicHedging             json.RawMessage      `json:"dynamic_hedging,omitempty"`
	ResearchException          json.RawMessage      `json:"research_exception,omitempty"`
}

// DecrementModeConfig mirrors actuarial_math::policy_month::DecrementMode
// (`{"mode":"expected_fractional"}` or `{"mode":"discrete_stochastic","seed":<u64>}`).
type DecrementModeConfig struct {
	Mode string  `json:"mode"`
	Seed *uint64 `json:"seed,omitempty"`
}

// AuditConfig mirrors the Rust AuditConfig (`src/engine.rs:210`). The
// engine takes the union of `PolicyIDs` and a deterministic random
// sample sized by `SampleRate`. Setting `CaptureCalculationTrace`
// additionally writes the per-policy Stage 2 trace JSONL that powers
// the `/runs/{id}/policy/{id}/trace` drill-through and the
// trace-sourced view at `/runs/{id}/audit`.
type AuditConfig struct {
	PolicyIDs               []string `json:"policy_ids,omitempty"`
	SampleRate              float64  `json:"sample_rate,omitempty"`
	SampleSeed              uint64   `json:"sample_seed,omitempty"`
	CaptureCalculationTrace bool     `json:"capture_calculation_trace,omitempty"`
	// HoldingIDs flags asset holdings (bond/MBS/swap CUSIPs or
	// user-assigned ids) for per-holding calculation trace. Phase 1
	// of the asset-side trace plan: flagged holdings get their own
	// `holding_{id}.jsonl` file under `output/runs/{run_id}_trace/`.
	HoldingIDs []string `json:"holding_ids,omitempty"`
}

// DirectionChangeDetectionSpec mirrors the Rust DirectionChangeConfig on
// RunConfig (see src/engine.rs). Serialized as `direction_change_detection`.
// Enabled is a pointer because Rust defaults it to `true`
// (`#[serde(default = "default_true")]`), so `{}` must omit `enabled` rather
// than serializing Go's zero value `false`.
type DirectionChangeDetectionSpec struct {
	Enabled    *bool                            `json:"enabled,omitempty"`
	Thresholds *DirectionChangeThresholdsConfig `json:"thresholds,omitempty"`
}

// DirectionChangeThresholdsConfig mirrors the Rust struct of the same
// name. All fields are pointers so an omitted threshold falls back to
// the engine default rather than serializing as 0.0.
type DirectionChangeThresholdsConfig struct {
	ReserveChange    *float64 `json:"reserve_change,omitempty"`
	PremiumVariance  *float64 `json:"premium_variance,omitempty"`
	AccountValueDrop *float64 `json:"account_value_drop,omitempty"`
	EarnedRateSwing  *float64 `json:"earned_rate_swing,omitempty"`
}

// InnerLoopConfig mirrors the Rust InnerLoopRunConfig. The scenario registry
// and stochastic sections are engine-passthrough raw JSON (see the passthrough
// note on RunConfig).
type InnerLoopConfig struct {
	Frequency          string          `json:"frequency"`
	MonthlyUntil       *uint32         `json:"monthly_until,omitempty"`
	Bases              []string        `json:"bases,omitempty"`
	InnerLoopScenarios json.RawMessage `json:"inner_loop_scenarios,omitempty"`
	Stochastic         json.RawMessage `json:"stochastic,omitempty"`
	Gpvad              json.RawMessage `json:"gpvad,omitempty"`
}

// TracestoreConfig mirrors the Rust TracestoreConfig at `src/engine.rs`.
// Controls which ClickHouse trace tables the engine writes at end-of-run.
// Both the audit endpoint (`/runs/{id}/audit`) and Stage 3 policy trace viewer
// read exclusively from ClickHouse (`BuildAuditFromClickhouseWithOptions` /
// `LoadPolicyTraceFromClickhouseInDir`); `audit_source` is retained on the wire
// schema for backward compatibility with stored configs and Rust contract parity.
type TracestoreConfig struct {
	// Pointer booleans with `omitempty` satisfy both halves of Go<->Rust default
	// parity (`rips-server/AGENTS.md` #2, #630 CFG-01):
	//   - omitted fields stay `nil` and are omitted on the wire so Rust's
	//     `#[serde(default = "default_true")]` (or `default` false for
	//     `write_calculation_trace`) remains authoritative;
	//   - explicit `false` (`BoolPtr(false)`) is non-nil and serializes `"false"`
	//     rather than being dropped by value-type `omitempty`.
	WriteMonthlyPeriods        *bool `json:"write_monthly_periods,omitempty"`
	WriteReserveBreakdowns     *bool `json:"write_reserve_breakdowns,omitempty"`
	WriteBlockAssetMonthly     *bool `json:"write_block_asset_monthly,omitempty"`
	WriteBlockLiabilityMonthly *bool `json:"write_block_liability_monthly,omitempty"`
	WriteBlockScenarioReserve  *bool `json:"write_block_scenario_reserve,omitempty"`
	WriteCalculationTrace      *bool `json:"write_calculation_trace,omitempty"`
	// AuditSource is retained on the RunConfig wire schema for Rust parity and
	// historical job configs; production audit and policy trace routes read
	// exclusively from ClickHouse (`"clickhouse"` is the default).
	AuditSource string `json:"audit_source,omitempty"`
}

// BoolPtr returns a pointer to v for optional RunConfig boolean fields.
func BoolPtr(v bool) *bool { return &v }

// IntPtr returns a pointer to v for optional RunConfig integer fields.
func IntPtr(v int) *int { return &v }

// DefaultServerTracestore is the tracestore policy applied to server-submitted
// runs that don't specify one: persist the per-policy detail tables to
// ClickHouse (so runs can be audited and sweep variants compared) and route the
// audit/trace UI to ClickHouse. Mirrors the engine's own TracestoreConfig
// default write flags; calculation_trace stays opt-in (billions of rows).
func DefaultServerTracestore() *TracestoreConfig {
	return &TracestoreConfig{
		WriteMonthlyPeriods:        BoolPtr(true),
		WriteReserveBreakdowns:     BoolPtr(true),
		WriteBlockAssetMonthly:     BoolPtr(true),
		WriteBlockLiabilityMonthly: BoolPtr(true),
		WriteBlockScenarioReserve:  BoolPtr(true),
		AuditSource:                "clickhouse",
	}
}

// DisabledServerTracestore is the opt-out policy: skip the high-volume detail
// writes (for large production runs) and keep the audit/trace UI on the JSONL
// path. Explicit `false` flags are required so the engine's default-true serde
// fallback does not re-enable the writes.
func DisabledServerTracestore() *TracestoreConfig {
	// NOTE: block_liability_monthly is cheap (blocks × months) and is the
	// assumption-sensitive data #89 makes always-on; a future refinement could
	// keep it (and block_asset) on even on opt-out, gating only the high-volume
	// per-policy tables. For now opt-out is uniform: nothing is written.
	return &TracestoreConfig{
		WriteMonthlyPeriods:        BoolPtr(false),
		WriteReserveBreakdowns:     BoolPtr(false),
		WriteBlockAssetMonthly:     BoolPtr(false),
		WriteBlockLiabilityMonthly: BoolPtr(false),
		WriteBlockScenarioReserve:  BoolPtr(false),
		AuditSource:                "trace",
	}
}

// NormalizeTracestore fills the default tracestore policy at the single-job and
// run-set enqueue chokepoints:
//   - When Tracestore is nil, applies DefaultServerTracestore() (intentional
//     server-submission policy so queued jobs persist ClickHouse audit tables;
//     pre-existing stored jobs are never re-normalized).
//   - When Tracestore is non-nil (e.g. partial `{"tracestore":{"write_calculation_trace":true}}`),
//     fills only omitted (`nil`) default-on flags with `true` and empty
//     AuditSource with `"clickhouse"`, preserving every explicit `true`/`false`.
func (c *RunConfig) NormalizeTracestore() {
	if c.Tracestore == nil {
		c.Tracestore = DefaultServerTracestore()
		return
	}
	if c.Tracestore.WriteMonthlyPeriods == nil {
		c.Tracestore.WriteMonthlyPeriods = BoolPtr(true)
	}
	if c.Tracestore.WriteReserveBreakdowns == nil {
		c.Tracestore.WriteReserveBreakdowns = BoolPtr(true)
	}
	if c.Tracestore.WriteBlockAssetMonthly == nil {
		c.Tracestore.WriteBlockAssetMonthly = BoolPtr(true)
	}
	if c.Tracestore.WriteBlockLiabilityMonthly == nil {
		c.Tracestore.WriteBlockLiabilityMonthly = BoolPtr(true)
	}
	if c.Tracestore.WriteBlockScenarioReserve == nil {
		c.Tracestore.WriteBlockScenarioReserve = BoolPtr(true)
	}
	if c.Tracestore.AuditSource == "" {
		c.Tracestore.AuditSource = "clickhouse"
	}
}

// ValidateSettings checks typed RunConfig fields for unsupported enabled
// options and invalid units/ranges before enqueue (#630 CFG-02). Each returned
// string names the exact field and corrective action.
func (c *RunConfig) ValidateSettings() []string {
	if c == nil {
		return nil
	}
	var issues []string
	if c.ProjectionMonths != nil && *c.ProjectionMonths <= 0 {
		issues = append(issues, fmt.Sprintf(
			"projection_months must be >= 1 (got %d); specify a positive horizon in months",
			*c.ProjectionMonths,
		))
	}
	if c.Attribution {
		issues = append(issues,
			"attribution: true is unsupported (ALM attribution post-processing is unwired); set attribution: false or omit attribution, and submit a run-set (/api/jobs/run-set) to compare assumption variants",
		)
	}
	if c.PremiumFactor != nil && (math.IsNaN(*c.PremiumFactor) || math.IsInf(*c.PremiumFactor, 0) || *c.PremiumFactor < 0) {
		issues = append(issues, fmt.Sprintf(
			"premium_factor must be a finite non-negative decimal fraction of face amount (e.g. 0.01 for 1%%), got %v",
			*c.PremiumFactor,
		))
	}
	if c.MortalityMultiplier != nil && (math.IsNaN(*c.MortalityMultiplier) || math.IsInf(*c.MortalityMultiplier, 0) || *c.MortalityMultiplier < 0) {
		issues = append(issues, fmt.Sprintf(
			"mortality_multiplier must be a finite non-negative scale factor (e.g. 0.80 for a 20%% reduction or 1.20 for a 20%% increase), got %v",
			*c.MortalityMultiplier,
		))
	}
	if c.LapseScale != nil && (math.IsNaN(*c.LapseScale) || math.IsInf(*c.LapseScale, 0) || *c.LapseScale < 0) {
		issues = append(issues, fmt.Sprintf(
			"lapse_scale must be a finite non-negative scale factor (e.g. 0.80 for a 20%% reduction or 1.20 for a 20%% increase), got %v",
			*c.LapseScale,
		))
	}
	if c.CreditedRateOverride != nil {
		pct := *c.CreditedRateOverride
		if math.IsNaN(pct) || math.IsInf(pct, 0) || pct < 0 || pct > 100 {
			issues = append(issues, fmt.Sprintf(
				"credited_rate_override must be a finite percentage in [0.0, 100.0] (e.g. 4.5 for 4.5%%), got %v",
				pct,
			))
		}
	}
	if c.Audit != nil {
		sr := c.Audit.SampleRate
		if math.IsNaN(sr) || math.IsInf(sr, 0) || sr < 0 || sr > 1 {
			issues = append(issues, fmt.Sprintf(
				"audit.sample_rate must be a decimal fraction in [0.0, 1.0] (e.g. 0.05 for 5%%, not percentage points), got %v",
				sr,
			))
		}
	}
	if len(c.ValuationElections) > 0 {
		keys := make([]string, 0, len(c.ValuationElections))
		for k := range c.ValuationElections {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			v := c.ValuationElections[k]
			if strings.TrimSpace(k) == "" {
				issues = append(issues, "valuation_elections must not contain empty election keys")
			} else if strings.TrimSpace(v) == "" {
				issues = append(issues, fmt.Sprintf("valuation_elections.%s must be a non-empty election value", k))
			}
		}
	}
	if c.NumericalPolicyFile != nil && strings.TrimSpace(*c.NumericalPolicyFile) == "" {
		issues = append(issues, "numerical_policy_file must be a non-empty path")
	}
	if c.DecrementMode != nil {
		switch c.DecrementMode.Mode {
		case "expected_fractional":
			if c.DecrementMode.Seed != nil {
				issues = append(issues, "decrement_mode.seed must be omitted when mode is 'expected_fractional'")
			}
		case "discrete_stochastic":
			if c.DecrementMode.Seed == nil {
				issues = append(issues, "decrement_mode.seed is required when mode is 'discrete_stochastic'")
			}
		default:
			issues = append(issues, fmt.Sprintf(
				"decrement_mode.mode must be 'expected_fractional' or 'discrete_stochastic' (got %q)",
				c.DecrementMode.Mode,
			))
		}
	}
	if len(bytes.TrimSpace(c.ResearchException)) > 0 && string(bytes.TrimSpace(c.ResearchException)) != "null" {
		var re struct {
			Actor                        string `json:"actor"`
			Reason                       string `json:"reason"`
			Scope                        string `json:"scope"`
			ApprovedAt                   string `json:"approved_at"`
			AllowIncompleteDistributions bool   `json:"allow_incomplete_distributions"`
			AllowUnsupportedAssumptions  bool   `json:"allow_unsupported_assumptions"`
			AllowRelaxedNumericalPolicy  bool   `json:"allow_relaxed_numerical_policy"`
		}
		dec := json.NewDecoder(bytes.NewReader(c.ResearchException))
		dec.DisallowUnknownFields()
		if err := dec.Decode(&re); err != nil {
			issues = append(issues, fmt.Sprintf("research_exception is invalid (%v)", err))
		} else {
			if len(bytes.TrimSpace([]byte(re.Actor))) == 0 {
				issues = append(issues, "research_exception.actor must be non-empty")
			}
			if len(bytes.TrimSpace([]byte(re.Reason))) == 0 {
				issues = append(issues, "research_exception.reason must be non-empty")
			}
			if len(bytes.TrimSpace([]byte(re.Scope))) == 0 {
				issues = append(issues, "research_exception.scope must name 'all' or one or more control IDs")
			}
			if len(bytes.TrimSpace([]byte(re.ApprovedAt))) == 0 {
				issues = append(issues, "research_exception.approved_at must be non-empty RFC3339 timestamp")
			}
		}
	}
	return issues
}

// InspectStoredRunConfig evaluates a persisted `jobs.run_config` blob without
// breaking read-side deserialization (#630 CFG-02): historical jobs remain
// readable on GET /jobs/{id} and GET /api/jobs/{id}, while retired/unknown keys
// or unsupported settings (such as `attribution: true`) are flagged explicitly
// and blocked from silent drop on resubmit.
func InspectStoredRunConfig(raw json.RawMessage) []string {
	if len(bytes.TrimSpace(raw)) == 0 {
		return nil
	}
	var issues []string

	var strictCfg RunConfig
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	dec.UseNumber()
	if err := dec.Decode(&strictCfg); err != nil {
		issues = append(issues, fmt.Sprintf(
			"stored run_config contains retired or unknown fields (%v); remove or migrate unrecognized keys before resubmitting",
			err,
		))
	}

	var lenientCfg RunConfig
	if err := json.Unmarshal(raw, &lenientCfg); err != nil {
		if len(issues) == 0 {
			issues = append(issues, fmt.Sprintf("stored run_config cannot be parsed (%v)", err))
		}
		return issues
	}
	issues = append(issues, lenientCfg.ValidateSettings()...)
	return issues
}

// WriteTempFile writes the RunConfig as JSON to a temporary file and returns
// the path. The caller is responsible for removing the file when done.
//
// Orchestration-only fields (JobType, ScenarioDir, MaxScenarios) are stripped
// before serialization. They live on the Go struct for storage and worker
// dispatch (see worker/executor.go: subcommand selection and --scenario-dir /
// --max-scenarios CLI args), but the Rust engine's RunConfig deserializer uses
// `#[serde(deny_unknown_fields)]` and rejects them outright.
func (c *RunConfig) WriteTempFile(jobID string) (string, error) {
	dir := os.TempDir()
	path := filepath.Join(dir, fmt.Sprintf("rips-run-%s.json", jobID))

	engineCfg := *c
	engineCfg.JobType = ""
	engineCfg.ScenarioDir = ""
	engineCfg.MaxScenarios = nil

	data, err := json.MarshalIndent(&engineCfg, "", "  ")
	if err != nil {
		return "", fmt.Errorf("marshal run config: %w", err)
	}

	if err := os.WriteFile(path, data, 0600); err != nil {
		return "", fmt.Errorf("write config file: %w", err)
	}

	return path, nil
}
