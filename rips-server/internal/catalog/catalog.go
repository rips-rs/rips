// Package catalog provides the data model for the rips-engine inspect output.
//
// The Go server calls rips-engine inspect at startup, which dumps a JSON
// catalog of all products, assumptions, rate tables, lineages, file hashes,
// and run manifests. This package defines the Go structs that mirror that
// JSON contract and a loader that spawns the engine binary.
package catalog

import (
	"encoding/json"

	"github.com/rips-rs/rips/rips-server/internal/engine"
)

// InspectCatalog is the top-level JSON output from rips-engine inspect.
type InspectCatalog struct {
	Products    []Product         `json:"products"`
	Assumptions []AssumptionGroup `json:"assumptions"`
	// Bundles is the assumption-bundle catalog (data/assumptions/use-cases/),
	// each carrying its resolved discount_mode. Omitted by the engine when no
	// bundle files exist; nil on pre-bundle inspect output.
	Bundles          []BundleView              `json:"bundles,omitempty"`
	RateTables       []RateTable               `json:"rate_tables"`
	Lineages         []Lineage                 `json:"lineages"`
	FileHashes       map[string]string         `json:"file_hashes"`
	Runs             []Run                     `json:"runs"`
	Presentation     []PresentationEntry       `json:"presentation,omitempty"`
	Warnings         []string                  `json:"warnings,omitempty"`
	ControlCatalog   *engine.ControlCatalog    `json:"control_catalog,omitempty"`
	ClickhouseTables *ClickhouseTableContracts `json:"clickhouse_tables,omitempty"`
}

// ClickhouseTableContracts mirrors the Rust ClickhouseTableContracts exported
// by `rips-engine inspect` (#854).
type ClickhouseTableContracts struct {
	PolicyMonthlyPeriod []ClickhouseColumnContract `json:"policy_monthly_period"`
	BlockReserveMonthly []ClickhouseColumnContract `json:"block_reserve_monthly"`
}

// ClickhouseColumnContract describes one ClickHouse column exported by the Rust
// writer (type, nullability, pool-vs-contract unit basis, and accounting links).
type ClickhouseColumnContract struct {
	Name       string                `json:"name"`
	CHType     string                `json:"ch_type"`
	Nullable   bool                  `json:"nullable"`
	UnitBasis  string                `json:"unit_basis"`
	Accounting []ColumnAccountingRef `json:"accounting,omitempty"`
}

// ColumnAccountingRef records the ProjectionItem direction and counterpart for
// a monetary column backed by one or more accounting items.
type ColumnAccountingRef struct {
	Item        string `json:"item"`
	Direction   string `json:"direction"`
	Counterpart string `json:"counterpart"`
}

// PresentationEntry mirrors the Rust `PresentationView` in inspect.rs, mapping
// a chart-of-accounts code to its per-basis statement line and class.
type PresentationEntry struct {
	Account   string         `json:"account"`
	BasisOnly bool           `json:"basis_only,omitempty"`
	Statutory *StatementLine `json:"statutory,omitempty"`
	GAAP      *StatementLine `json:"gaap,omitempty"`
	Tax       *StatementLine `json:"tax,omitempty"`
}

// StatementLine names the financial statement line and class on one basis.
type StatementLine struct {
	Line  string `json:"line"`
	Class string `json:"class"`
}

// BundleView is one assumption bundle from the inspect catalog. Mirrors the
// Rust `BundleView` in src/bin/rips-engine/inspect.rs. The spot-rate-discount
// feature surfaces DiscountMode (the resolved [discount] section label).
type BundleView struct {
	BundleID        string                `json:"bundle_id"`
	FileName        string                `json:"file_name"`
	FileHash        string                `json:"file_hash"`
	EffectiveStart  string                `json:"effective_start"`
	EffectiveEnd    string                `json:"effective_end"`
	Description     string                `json:"description"`
	DiscountRate    float64               `json:"discount_rate"`
	DiscountMode    string                `json:"discount_mode"`
	MortalityTable  string                `json:"mortality_table"`
	SectionsPresent BundleSectionsPresent `json:"sections_present"`
	// Sections carries display-ready per-section content for the
	// /bundles/{id} detail page (T-042). Mirrors the Rust
	// `BundleSectionDetail`.
	Sections BundleSectionDetail `json:"sections"`
	// SectionStatus says whether the engine reads each section, computed by
	// the engine for THIS bundle. Keyed by TOML path ("behavior.lapse.shock").
	// Do not restate these answers in Go: this package used to carry its own
	// consumed/schema-only table, and it drifted out of step with the engine
	// in both directions.
	SectionStatus map[string]SectionStatus `json:"section_status"`
}

// SectionStatus mirrors the Rust `assumption_bundle::SectionStatus`: whether
// the engine reads one bundle section, for one bundle.
type SectionStatus struct {
	// Consumed says the engine reads this section when this bundle is used.
	Consumed bool `json:"consumed"`
	// Stated says the bundle declares something here. The engine warns on
	// Stated && !Consumed; the portal does not use it.
	Stated bool `json:"stated"`
	// Note explains the answer when it turns on the bundle's own contents or
	// on how the bundle is used. Empty when the generic chip text says enough.
	Note string `json:"note"`
}

// BundleSectionDetail holds display-ready content for every populated bundle
// section, formatted engine-side for the bundle-detail page. Mirrors the Rust
// `BundleSectionDetail`. Optional string fields are empty when the section is
// absent; slice fields are nil/empty when no rows exist.
type BundleSectionDetail struct {
	Discount             string          `json:"discount"`
	EarnedRate           string          `json:"earned_rate"`
	Inflation            string          `json:"inflation"`
	MortalityTable       string          `json:"mortality_table"`
	MortalityAdjustments []AdjustmentRow `json:"mortality_adjustments"`
	LapseBaseTable       string          `json:"lapse_base_table"`
	LapseBaseAdjustments []AdjustmentRow `json:"lapse_base_adjustments"`
	LapseShock           string          `json:"lapse_shock"`
	LapseDynamic         string          `json:"lapse_dynamic"`
	PremiumFunding       string          `json:"premium_funding"`
	Withdrawals          string          `json:"withdrawals"`
	Loans                string          `json:"loans"`
	ExpenseItems         []ExpenseRow    `json:"expense_items"`
	ExpenseAdjustments   []AdjustmentRow `json:"expense_adjustments"`
	CommissionItems      []CommissionRow `json:"commission_items"`
	CreditedRate         string          `json:"credited_rate"`
	IndexReturns         string          `json:"index_returns"`
	Dividend             string          `json:"dividend"`
}

// AdjustmentRow is one mortality/lapse/expense adjustment, display-ready.
// Mirrors the Rust `AdjustmentRow`.
type AdjustmentRow struct {
	Name    string `json:"name"`
	AdjType string `json:"adj_type"`
	Detail  string `json:"detail"`
}

// ExpenseRow is one company-expense item, display-ready. Mirrors the Rust
// `ExpenseRow`.
type ExpenseRow struct {
	Name       string  `json:"name"`
	Amount     float64 `json:"amount"`
	Basis      string  `json:"basis"`
	Timing     string  `json:"timing"`
	Deferrable bool    `json:"deferrable"`
	Inflates   bool    `json:"inflates"`
	YearRange  string  `json:"year_range"`
}

// CommissionRow is one commission-schedule item, display-ready. Mirrors the
// Rust `CommissionRow`.
type CommissionRow struct {
	Name       string  `json:"name"`
	Rate       float64 `json:"rate"`
	Basis      string  `json:"basis"`
	YearRange  string  `json:"year_range"`
	Deferrable bool    `json:"deferrable"`
}

// BundleSectionsPresent flags which top-level sections a bundle file declares.
// Mirrors the Rust `BundleSectionsPresent`.
type BundleSectionsPresent struct {
	EarnedRate             bool `json:"earned_rate"`
	Inflation              bool `json:"inflation"`
	BehaviorLapseBase      bool `json:"behavior_lapse_base"`
	BehaviorLapseShock     bool `json:"behavior_lapse_shock"`
	BehaviorLapseDynamic   bool `json:"behavior_lapse_dynamic"`
	BehaviorPremiumFunding bool `json:"behavior_premium_funding"`
	BehaviorWithdrawals    bool `json:"behavior_withdrawals"`
	BehaviorLoans          bool `json:"behavior_loans"`
	ExpensesItems          bool `json:"expenses_items"`
	ExpensesAdjustments    bool `json:"expenses_adjustments"`
	Commissions            bool `json:"commissions"`
	CreditedRate           bool `json:"credited_rate"`
	IndexReturns           bool `json:"index_returns"`
	Dividend               bool `json:"dividend"`
}

// ResolvedBundleRef is the run-manifest record of a bundle the engine resolved
// at run start. Mirrors the Rust `ResolvedBundleRef` in
// actuarial-math/src/common/manifest.rs. Carries DiscountMode so the
// run-detail page can show what discounting the run used, and (for the
// outer-loop bundle only) OuterLoopSource so the page can show how the bundle
// was selected.
type ResolvedBundleRef struct {
	BundleID       string `json:"bundle_id"`
	EffectiveStart string `json:"effective_start"`
	EffectiveEnd   string `json:"effective_end,omitempty"`
	SourcePath     string `json:"source_path,omitempty"`
	SourceTag      string `json:"source_tag"`
	DiscountMode   string `json:"discount_mode"`
	// EarnedRateMode is the resolved [earned_rate] mode label
	// ("from_assets" / "flat(…)" / "naer(…)"), empty when the bundle has no
	// [earned_rate] section. Mirrors the Rust ResolvedBundleRef field.
	EarnedRateMode string `json:"earned_rate_mode,omitempty"`
	// OuterLoopSource is the selection discriminator for the outer-loop
	// bundle: "explicit", "product_best_estimate", or
	// "product_statutory_fallback". Empty on per-basis (basis_bundles)
	// entries — the engine only sets it on outer_loop_bundle.
	OuterLoopSource string `json:"outer_loop_source,omitempty"`
}

// Product is a loaded product config with its source file hash.
type Product struct {
	ID       string `json:"id"`
	FileName string `json:"file_name"`
	FileHash string `json:"file_hash"`
}

// AssumptionGroup is a loaded assumption set with per-basis detail.
type AssumptionGroup struct {
	Group          string  `json:"group"`
	FileName       string  `json:"file_name"`
	FileHash       string  `json:"file_hash"`
	EffectiveStart string  `json:"effective_start"`
	EffectiveEnd   string  `json:"effective_end"`
	BasisCount     int     `json:"basis_count"`
	Bases          []Basis `json:"bases"`
}

// Basis is one valuation basis within an assumption group.
type Basis struct {
	Name                string                      `json:"name"`
	DiscountRate        float64                     `json:"discount_rate"`
	MortalityTable      string                      `json:"mortality_table"`
	LapseDisplay        string                      `json:"lapse_display"`
	CreditedRateDisplay string                      `json:"credited_rate_display"`
	AdjustmentOrder     string                      `json:"adjustment_order"`
	AdjustmentCount     int                         `json:"adjustment_count"`
	Dispositions        []EffectiveAssumptionRecord `json:"dispositions,omitempty"`
}

// AssumptionValueRef mirrors `actuarial_math::common::AssumptionValueRef` (#635 ASM).
type AssumptionValueRef struct {
	Source        string `json:"source"`
	ValueOrRef    string `json:"value_or_ref"`
	VersionOrHash string `json:"version_or_hash,omitempty"`
	Units         string `json:"units"`
}

// EffectiveAssumptionRecord mirrors `actuarial_math::common::EffectiveAssumptionRecord` (#635 ASM).
type EffectiveAssumptionRecord struct {
	ProductID      string              `json:"product_id"`
	BlockIDs       []string            `json:"block_ids,omitempty"`
	BasisRole      any                 `json:"basis_role"`
	EffectiveDate  string              `json:"effective_date"`
	ScenarioScope  string              `json:"scenario_scope"`
	InputKey       string              `json:"input_key"`
	Requested      *AssumptionValueRef `json:"requested,omitempty"`
	Effective      AssumptionValueRef  `json:"effective"`
	PrecedenceTier string              `json:"precedence_tier"`
	WinningSource  string              `json:"winning_source"`
	Disposition    string              `json:"disposition"`
	Explanation    string              `json:"explanation,omitempty"`
}

// TableCoverageStatus mirrors `actuarial_math::common::TableCoverageStatus` (#635 ASM).
type TableCoverageStatus struct {
	Status        string `json:"status"`
	Method        string `json:"method,omitempty"`
	InteriorRange string `json:"interior_range,omitempty"`
	Axis          string `json:"axis,omitempty"`
	TableMax      int64  `json:"table_max,omitempty"`
	RequiredMax   int64  `json:"required_max,omitempty"`
	Rule          string `json:"rule,omitempty"`
	Detail        string `json:"detail,omitempty"`
}

// TableCoverageAudit mirrors `actuarial_math::common::TableCoverageAudit` (#635 ASM).
type TableCoverageAudit struct {
	ProductID       string              `json:"product_id"`
	BasisRole       any                 `json:"basis_role"`
	InputKey        string              `json:"input_key"`
	TableOrCurveID  string              `json:"table_or_curve_id"`
	TableHash       string              `json:"table_hash,omitempty"`
	RequiredDomain  string              `json:"required_domain"`
	AvailableDomain string              `json:"available_domain"`
	Coverage        TableCoverageStatus `json:"coverage"`
}

// AssumptionDispositionReport mirrors `actuarial_math::common::AssumptionDispositionReport` (#635 ASM).
type AssumptionDispositionReport struct {
	Records              []EffectiveAssumptionRecord `json:"records"`
	TableCoverage        []TableCoverageAudit        `json:"table_coverage"`
	RuntimeSubstitutions []string                    `json:"runtime_substitutions,omitempty"`
	ReconciledPostMarch  bool                        `json:"reconciled_post_march"`
}

// ResolvedValuationRule mirrors `actuarial_math::common::ResolvedValuationRule` (#639 VAL-01).
type ResolvedValuationRule struct {
	RuleID                string `json:"rule_id"`
	ProductID             string `json:"product_id"`
	CohortID              string `json:"cohort_id,omitempty"`
	Basis                 string `json:"basis"`
	Method                string `json:"method"`
	Edition               string `json:"edition"`
	AssumptionSet         string `json:"assumption_set"`
	BusinessScope         string `json:"business_scope"`
	TransitionElection    string `json:"transition_election,omitempty"`
	MatchedIssueDateRange string `json:"matched_issue_date_range,omitempty"`
	PolicyCount           int    `json:"policy_count"`
}

// NumericalPolicySummary mirrors the summary metadata of `actuarial_math::common::NumericalPolicy` (#642 NUM-01).
type NumericalPolicySummary struct {
	PolicyVersion     string   `json:"policy_version"`
	BasePolicyVersion string   `json:"base_policy_version"`
	PolicyHash        string   `json:"policy_hash"`
	OverrideFileHash  string   `json:"override_file_hash,omitempty"`
	RelaxedMetrics    []string `json:"relaxed_metrics,omitempty"`
}

// PopulationVerificationSummary mirrors the top-level summary fields of
// `actuarial_math::common::PopulationVerificationReport` (#633 POP-01..03).
type PopulationVerificationSummary struct {
	NumericalPolicyHash        string `json:"numerical_policy_hash"`
	ContractualSettlementCount int    `json:"contractual_settlement_count"`
	TotalExceptionCount        int    `json:"total_exception_count"`
	ExceptionsTruncated        bool   `json:"exceptions_truncated"`
	Pop01Passed                bool   `json:"pop01_passed"`
	Pop02Passed                bool   `json:"pop02_passed"`
	Pop03Passed                bool   `json:"pop03_passed"`
}

// ContractValueVerificationSummary mirrors the top-level summary fields of
// `actuarial_math::common::ContractValueVerificationReport` (#634 AV-01..03).
type ContractValueVerificationSummary struct {
	NumericalPolicyHash       string          `json:"numerical_policy_hash"`
	ApplicablePoliciesChecked int             `json:"applicable_policies_checked"`
	PolicyMonthCount          int             `json:"policy_month_count"`
	FirstDifferingEvent       json.RawMessage `json:"first_differing_event,omitempty"`
	TotalExceptionCount       int             `json:"total_exception_count"`
	ExceptionsTruncated       bool            `json:"exceptions_truncated"`
	Av01Passed                bool            `json:"av01_passed"`
	Av02Passed                bool            `json:"av02_passed"`
	Av03Passed                bool            `json:"av03_passed"`
}

// HasFirstDifferingEvent reports whether a deterministic first differing contract-value event was recorded.
func (s *ContractValueVerificationSummary) HasFirstDifferingEvent() bool {
	return len(s.FirstDifferingEvent) > 0 && string(s.FirstDifferingEvent) != "null"
}

// ReinsuranceVerificationSummary mirrors the top-level summary fields of
// `actuarial_math::common::ReinsuranceVerificationReport` (#636 REI-01..03).
type ReinsuranceVerificationSummary struct {
	NumericalPolicyHash        string          `json:"numerical_policy_hash"`
	ObservationsChecked        int             `json:"observations_checked"`
	BlockMonthsChecked         int             `json:"block_months_checked"`
	MultiScenarioBlocksChecked int             `json:"multi_scenario_blocks_checked"`
	FirstDifferingEvent        json.RawMessage `json:"first_differing_event,omitempty"`
	TotalExceptionCount        int             `json:"total_exception_count"`
	ExceptionsTruncated        bool            `json:"exceptions_truncated"`
	Rei01Passed                bool            `json:"rei01_passed"`
	Rei02Passed                bool            `json:"rei02_passed"`
	Rei03Passed                bool            `json:"rei03_passed"`
}

// HasFirstDifferingEvent reports whether a deterministic first differing reinsurance event was recorded.
func (s *ReinsuranceVerificationSummary) HasFirstDifferingEvent() bool {
	return len(s.FirstDifferingEvent) > 0 && string(s.FirstDifferingEvent) != "null"
}

// ReserveCoverageVerificationSummary mirrors the top-level summary fields of
// `actuarial_math::common::ReserveCoverageVerificationReport` (#641 RSV-01..03).
type ReserveCoverageVerificationSummary struct {
	NumericalPolicyHash         string          `json:"numerical_policy_hash"`
	ExpectedUnitsChecked        int             `json:"expected_units_checked"`
	ProducedObservationsChecked int             `json:"produced_observations_checked"`
	BlockBridgesChecked         int             `json:"block_bridges_checked"`
	FirstDifferingEvent         json.RawMessage `json:"first_differing_event,omitempty"`
	TotalExceptionCount         int             `json:"total_exception_count"`
	ExceptionsTruncated         bool            `json:"exceptions_truncated"`
	Rsv01Passed                 bool            `json:"rsv01_passed"`
	Rsv02Passed                 bool            `json:"rsv02_passed"`
	Rsv03Passed                 bool            `json:"rsv03_passed"`
}

// HasFirstDifferingEvent reports whether a deterministic first differing reserve-coverage event was recorded.
func (s *ReserveCoverageVerificationSummary) HasFirstDifferingEvent() bool {
	return len(s.FirstDifferingEvent) > 0 && string(s.FirstDifferingEvent) != "null"
}

// AssetVerificationSummary mirrors the top-level summary fields of
// `actuarial_math::common::AssetVerificationReport` (#638 AST-01..03).
type AssetVerificationSummary struct {
	NumericalPolicyHash    string          `json:"numerical_policy_hash"`
	HoldingsChecked        int             `json:"holdings_checked"`
	BlockMonthsChecked     int             `json:"block_months_checked"`
	PortfolioMonthsChecked int             `json:"portfolio_months_checked"`
	FirstDifferingEvent    json.RawMessage `json:"first_differing_event,omitempty"`
	TotalExceptionCount    int             `json:"total_exception_count"`
	ExceptionsTruncated    bool            `json:"exceptions_truncated"`
	Ast01Passed            bool            `json:"ast01_passed"`
	Ast02Passed            bool            `json:"ast02_passed"`
	Ast03Passed            bool            `json:"ast03_passed"`
}

// HasFirstDifferingEvent reports whether a deterministic first differing asset event was recorded.
func (s *AssetVerificationSummary) HasFirstDifferingEvent() bool {
	return len(s.FirstDifferingEvent) > 0 && string(s.FirstDifferingEvent) != "null"
}

// AccountingVerificationSummary mirrors the top-level summary fields of
// `actuarial_math::common::AccountingVerificationReport` (#637 ACC-01..03).
type AccountingVerificationSummary struct {
	Acc01Passed              bool            `json:"acc01_passed"`
	Acc02Passed              bool            `json:"acc02_passed"`
	Acc03Passed              bool            `json:"acc03_passed"`
	MinorUnitScale           int             `json:"minor_unit_scale"`
	ExpectedPostableEvents   int             `json:"expected_postable_events"`
	ExpectedNonPostingEvents int             `json:"expected_non_posting_events"`
	MatchedJournalGroups     int             `json:"matched_journal_groups"`
	UnbalancedJournals       int             `json:"unbalanced_journals"`
	RollforwardsChecked      int             `json:"rollforwards_checked"`
	WorkingStoreState        string          `json:"working_store_state"`
	WorkingStoreReason       string          `json:"working_store_reason,omitempty"`
	PermanentRollupState     string          `json:"permanent_rollup_state"`
	PermanentRollupReason    string          `json:"permanent_rollup_reason,omitempty"`
	EliminationsDisclosed    int             `json:"eliminations_disclosed"`
	FirstDifferingEvent      json.RawMessage `json:"first_differing_event,omitempty"`
	TotalExceptionCount      int             `json:"total_exception_count"`
	ExceptionsTruncated      bool            `json:"exceptions_truncated"`
}

// HasFirstDifferingEvent reports whether a deterministic first differing accounting event was recorded.
func (s *AccountingVerificationSummary) HasFirstDifferingEvent() bool {
	return len(s.FirstDifferingEvent) > 0 && string(s.FirstDifferingEvent) != "null"
}

// ReferenceVerificationSummary mirrors top-level summary fields of
// `actuarial_math::common::ReferencePortfolioVerificationReport` (#644 REF-01..03).
type ReferenceVerificationSummary struct {
	PortfolioVersion string `json:"portfolio_version"`
	ManifestHash     string `json:"manifest_hash"`
	CasesTotal       int    `json:"cases_total"`
	CasesEvaluated   int    `json:"cases_evaluated"`
	CasesPassed      int    `json:"cases_passed"`
	CasesFailed      int    `json:"cases_failed"`
	RevisionVerified *bool  `json:"revision_verified,omitempty"`
	Ref01Passed      bool   `json:"ref01_passed"`
	Ref02Passed      bool   `json:"ref02_passed"`
	Ref03Passed      bool   `json:"ref03_passed"`
}

// ExecutionEquivalenceSummary mirrors top-level summary fields of
// `actuarial_math::common::ExecutionEquivalenceReport` (#643 EQV-01..03).
type ExecutionEquivalenceSummary struct {
	NumericalPolicyHash string            `json:"numerical_policy_hash"`
	Routes              []json.RawMessage `json:"routes,omitempty"`
	Comparisons         []json.RawMessage `json:"comparisons,omitempty"`
	CoverageGaps        []json.RawMessage `json:"coverage_gaps,omitempty"`
	FirstDivergence     json.RawMessage   `json:"first_divergence,omitempty"`
	IntegrityErrors     []string          `json:"integrity_errors,omitempty"`
	Eqv01Passed         bool              `json:"eqv01_passed"`
	Eqv02Passed         bool              `json:"eqv02_passed"`
	Eqv03Passed         bool              `json:"eqv03_passed"`
}

// RoutesCount returns the number of execution routes evaluated.
func (s *ExecutionEquivalenceSummary) RoutesCount() int {
	return len(s.Routes)
}

// ComparisonsCount returns the number of route comparisons evaluated.
func (s *ExecutionEquivalenceSummary) ComparisonsCount() int {
	return len(s.Comparisons)
}

// CoverageGapsCount returns the number of unexecuted or refused hardware/execution paths.
func (s *ExecutionEquivalenceSummary) CoverageGapsCount() int {
	return len(s.CoverageGaps)
}

// HasFirstDivergence reports whether a deterministic first divergence was recorded.
func (s *ExecutionEquivalenceSummary) HasFirstDivergence() bool {
	return len(s.FirstDivergence) > 0 && string(s.FirstDivergence) != "null"
}

// PropertyVerificationSummary mirrors top-level summary fields of
// `actuarial_math::common::PropertyVerificationReport` (#645 PROP-01..03).
type PropertyVerificationSummary struct {
	Seed                     uint64            `json:"seed"`
	GeneratorVersion         string            `json:"generator_version"`
	NumericalPolicyHash      string            `json:"numerical_policy_hash"`
	CasesPerFamily           int               `json:"cases_per_family"`
	TotalCasesAttempted      int               `json:"total_cases_attempted"`
	TotalCasesExecuted       int               `json:"total_cases_executed"`
	TotalCasesDiscarded      int               `json:"total_cases_discarded"`
	TotalRegressionsExecuted int               `json:"total_regressions_executed"`
	TotalFailures            int               `json:"total_failures"`
	AnyVacuous               bool              `json:"any_vacuous"`
	Prop03NotEvaluated       bool              `json:"prop03_not_evaluated"`
	Failures                 []json.RawMessage `json:"failures,omitempty"`
	Prop01Passed             bool              `json:"prop01_passed"`
	Prop02Passed             bool              `json:"prop02_passed"`
	Prop03Passed             bool              `json:"prop03_passed"`
}

// MetamorphicVerificationSummary mirrors top-level summary fields of
// `actuarial_math::common::MetamorphicVerificationReport` (#647 META-01..03).
type MetamorphicVerificationSummary struct {
	Seed                uint64          `json:"seed"`
	SpecVersion         string          `json:"spec_version"`
	NumericalPolicyHash string          `json:"numerical_policy_hash"`
	TotalCases          int             `json:"total_cases"`
	ApplicableCount     int             `json:"applicable_count"`
	ExcludedCount       int             `json:"excluded_count"`
	PassedCount         int             `json:"passed_count"`
	FailedCount         int             `json:"failed_count"`
	Vacuous             bool            `json:"vacuous"`
	Meta03NotEvaluated  bool            `json:"meta03_not_evaluated"`
	FirstDivergence     json.RawMessage `json:"first_divergence,omitempty"`
	Meta01Passed        bool            `json:"meta01_passed"`
	Meta02Passed        bool            `json:"meta02_passed"`
	Meta03Passed        bool            `json:"meta03_passed"`
}

// ReplayProvenanceSummary mirrors top-level summary fields of
// `actuarial_math::common::ReplayProvenance` (#646 REP-01..02).
type ReplayProvenanceSummary struct {
	FormatVersion              string          `json:"format_version"`
	BundleRelPath              string          `json:"bundle_rel_path"`
	BundleDigest               string          `json:"bundle_digest"`
	ArtifactCount              int             `json:"artifact_count"`
	BlobCount                  int             `json:"blob_count"`
	MarketInputCount           int             `json:"market_input_count"`
	ComputationalArtifactCount int             `json:"computational_artifact_count"`
	RandomStreamCount          int             `json:"random_stream_count"`
	ExecutionSettings          json.RawMessage `json:"execution_settings"`
	NestedDependencies         json.RawMessage `json:"nested_dependencies"`
	OutputSummary              json.RawMessage `json:"output_summary"`
}

// ReplayVerificationSummary mirrors top-level summary fields of
// `actuarial_math::common::ReplayVerificationReport` (#646 REP-03).
type ReplayVerificationSummary struct {
	TargetRunID                      string          `json:"target_run_id"`
	Mode                             string          `json:"mode"`
	Outcome                          string          `json:"outcome"`
	BundleDigest                     string          `json:"bundle_digest,omitempty"`
	CheckedArtifacts                 int             `json:"checked_artifacts"`
	VerifiedArtifacts                int             `json:"verified_artifacts"`
	ComparedMetrics                  int             `json:"compared_metrics"`
	ReconstructedNumericalPolicyHash string          `json:"reconstructed_numerical_policy_hash,omitempty"`
	FirstMissingOrChanged            json.RawMessage `json:"first_missing_or_changed,omitempty"`
	FirstDivergence                  json.RawMessage `json:"first_divergence,omitempty"`
	Rep01Passed                      bool            `json:"rep01_passed"`
	Rep02Passed                      bool            `json:"rep02_passed"`
	Rep03Passed                      bool            `json:"rep03_passed"`
}

// RunComparisonManifestDiffSummary mirrors the manifest-diff block on
// `actuarial_math::common::RunComparisonReport` (#648 CMP-01).
type RunComparisonManifestDiffSummary struct {
	BaselineRunID            string            `json:"baseline_run_id"`
	CandidateRunID           string            `json:"candidate_run_id"`
	ChangedCategories        []string          `json:"changed_categories,omitempty"`
	AffectedCohorts          []json.RawMessage `json:"affected_cohorts,omitempty"`
	UnalignedAxes            []string          `json:"unaligned_axes,omitempty"`
	ExecutionPathChanged     bool              `json:"execution_path_changed"`
	QualityOrCompletenessGap string            `json:"quality_or_completeness_gap,omitempty"`
}

// RunComparisonSummary mirrors top-level summary fields of
// `actuarial_math::common::RunComparisonReport` (#648 CMP-01..03).
type RunComparisonSummary struct {
	FormatVersion       string                           `json:"format_version"`
	CompareID           string                           `json:"compare_id"`
	BaselineRunID       string                           `json:"baseline_run_id"`
	CandidateRunID      string                           `json:"candidate_run_id"`
	ManifestDiff        RunComparisonManifestDiffSummary `json:"manifest_diff"`
	ClaimedSingleDriver string                           `json:"claimed_single_driver,omitempty"`
	IsolatedRerunUsed   bool                             `json:"isolated_rerun_used"`
	IsolatedRerunID     string                           `json:"isolated_rerun_id,omitempty"`
	Classification      string                           `json:"classification"`
	NonfiniteCount      int                              `json:"nonfinite_count"`
	SummariesByLevel    []json.RawMessage                `json:"summaries_by_level,omitempty"`
	FirstDivergence     json.RawMessage                  `json:"first_divergence,omitempty"`
	BridgeContributions []json.RawMessage                `json:"bridge_contributions,omitempty"`
	NumericalPolicyHash string                           `json:"numerical_policy_hash"`
	Cmp01Passed         bool                             `json:"cmp01_passed"`
	Cmp02Passed         bool                             `json:"cmp02_passed"`
	Cmp03Passed         bool                             `json:"cmp03_passed"`
	Detail              string                           `json:"detail"`
}

// ReserveMovementBridgeSummary mirrors top-level summary fields of
// `actuarial_math::common::ReserveMovementBridgeReport` (#640 MOV-01..03).
type ReserveMovementBridgeSummary struct {
	FormatVersion                 string            `json:"format_version"`
	BridgeID                      string            `json:"bridge_id"`
	OpeningRunID                  string            `json:"opening_run_id"`
	ClosingRunID                  string            `json:"closing_run_id"`
	SourceCompareID               string            `json:"source_compare_id,omitempty"`
	AllocationMethod              string            `json:"allocation_method"`
	InteractionConvention         string            `json:"interaction_convention"`
	ComparisonPopulation          string            `json:"comparison_population"`
	CounterfactualSteps           []json.RawMessage `json:"counterfactual_steps,omitempty"`
	Scopes                        []json.RawMessage `json:"scopes,omitempty"`
	DeduplicatedContributionCount int               `json:"deduplicated_contribution_count"`
	NetUnexplainedResidual        float64           `json:"net_unexplained_residual"`
	GrossAbsUnexplainedResidual   float64           `json:"gross_abs_unexplained_residual"`
	BreachingScopeCount           int               `json:"breaching_scope_count"`
	FirstBreachingScope           json.RawMessage   `json:"first_breaching_scope,omitempty"`
	UnmeasuredDriverCount         int               `json:"unmeasured_driver_count"`
	NonfiniteCount                int               `json:"nonfinite_count"`
	NumericalPolicyHash           string            `json:"numerical_policy_hash"`
	ResidualMetricID              string            `json:"residual_metric_id"`
	Mov01Passed                   bool              `json:"mov01_passed"`
	Mov02Passed                   bool              `json:"mov02_passed"`
	Mov03Passed                   bool              `json:"mov03_passed"`
	Detail                        string            `json:"detail"`
}

// AssuranceFamilySummary mirrors `actuarial_math::common::ControlFamilySummary` (#649 AUD-01).
type AssuranceFamilySummary struct {
	Family                    string  `json:"family"`
	SamplingScope             string  `json:"sampling_scope"`
	ExpectedCount             int     `json:"expected_count"`
	PassedCount               int     `json:"passed_count"`
	WarningCount              int     `json:"warning_count"`
	FailedCount               int     `json:"failed_count"`
	NotApplicableCount        int     `json:"not_applicable_count"`
	NotEvaluatedCount         int     `json:"not_evaluated_count"`
	ApplicableCount           int     `json:"applicable_count"`
	ExecutedApplicableCount   int     `json:"executed_applicable_count"`
	ChecksCount               int     `json:"checks_count"`
	ObservationsCount         int     `json:"observations_count"`
	AffectedPolicyCount       int     `json:"affected_policy_count"`
	PassedOfTotalRatio        float64 `json:"passed_of_total_ratio"`
	ExecutedOfApplicableRatio float64 `json:"executed_of_applicable_ratio"`
}

// AssuranceExceptionRecord mirrors `actuarial_math::common::AssuranceExceptionRecord` (#649 AUD-02).
type AssuranceExceptionRecord struct {
	ExceptionID      string   `json:"exception_id"`
	Family           string   `json:"family"`
	ControlID        string   `json:"control_id"`
	Severity         string   `json:"severity"`
	ComparisonRule   string   `json:"comparison_rule"`
	Message          string   `json:"message"`
	Basis            string   `json:"basis,omitempty"`
	BlockID          string   `json:"block_id,omitempty"`
	ScenarioIndex    *uint32  `json:"scenario_index,omitempty"`
	PolicyID         string   `json:"policy_id,omitempty"`
	PeriodMonth      *uint32  `json:"period_month,omitempty"`
	Expected         *float64 `json:"expected,omitempty"`
	Actual           *float64 `json:"actual,omitempty"`
	SignedDifference *float64 `json:"signed_difference,omitempty"`
	AbsDifference    *float64 `json:"abs_difference,omitempty"`
	Tolerance        *float64 `json:"tolerance,omitempty"`
	SourceEvidence   string   `json:"source_evidence"`
	ReplayReference  string   `json:"replay_reference,omitempty"`
}

// AssuranceStoreStatus mirrors `actuarial_math::common::EvidenceStoreStatus` (#649 AUD-03).
type AssuranceStoreStatus struct {
	Store     string `json:"store"`
	StoreName string `json:"store_name"`
	Required  bool   `json:"required"`
	Status    string `json:"status"`
	Detail    string `json:"detail"`
}

// CorrectiveRerunLink mirrors `actuarial_math::common::CorrectiveRerunLink` (#649 AUD-03).
type CorrectiveRerunLink struct {
	OriginalRunID    string   `json:"original_run_id"`
	CorrectiveRunID  string   `json:"corrective_run_id"`
	LinkedControlIDs []string `json:"linked_control_ids,omitempty"`
	Rationale        string   `json:"rationale"`
	LinkedAtUTC      string   `json:"linked_at_utc"`
}

// AssuranceEvidenceSummary mirrors `actuarial_math::common::AssuranceEvidenceSummary` (#649 AUD-01..03).
type AssuranceEvidenceSummary struct {
	FormatVersion               string                     `json:"format_version"`
	AssuranceID                 string                     `json:"assurance_id"`
	RunID                       string                     `json:"run_id"`
	ManifestSha256              string                     `json:"manifest_sha256"`
	JobStatus                   string                     `json:"job_status"`
	ResultQuality               string                     `json:"result_quality"`
	PublicationStatus           string                     `json:"publication_status"`
	CatalogVersion              string                     `json:"catalog_version"`
	CatalogHash                 string                     `json:"catalog_hash"`
	PortfolioTotals             json.RawMessage            `json:"portfolio_totals"`
	ChecksCount                 int                        `json:"checks_count"`
	ObservationsCount           int                        `json:"observations_count"`
	AffectedPolicyCount         int                        `json:"affected_policy_count"`
	FamilySummaries             []AssuranceFamilySummary   `json:"family_summaries,omitempty"`
	TotalExceptionCount         int                        `json:"total_exception_count"`
	TruncatedExceptionCount     int                        `json:"truncated_exception_count"`
	Exceptions                  []AssuranceExceptionRecord `json:"exceptions,omitempty"`
	EvidenceStores              []AssuranceStoreStatus     `json:"evidence_stores,omitempty"`
	HasUnavailableRequiredStore bool                       `json:"has_unavailable_required_store"`
	CorrectiveLinks             []CorrectiveRerunLink      `json:"corrective_links,omitempty"`
	ReplayBundleDigest          string                     `json:"replay_bundle_digest,omitempty"`
	SummaryDigest               string                     `json:"summary_digest"`
	Aud01Passed                 bool                       `json:"aud01_passed"`
	Aud02Passed                 bool                       `json:"aud02_passed"`
	Aud03Passed                 bool                       `json:"aud03_passed"`
	Detail                      string                     `json:"detail"`
}

// OperationsGovernanceSummary mirrors `actuarial_math::common::OperationsGovernanceReport` (#650 OPS-01..03).
type OperationsGovernanceSummary struct {
	FormatVersion            string          `json:"format_version"`
	OpsID                    string          `json:"ops_id"`
	RequireReleaseReview     bool            `json:"require_release_review"`
	TierSchedule             json.RawMessage `json:"tier_schedule"`
	TiersExecuted            []string        `json:"tiers_executed"`
	SamplePlan               json.RawMessage `json:"sample_plan"`
	WorkerCountsVerified     []int           `json:"worker_counts_verified"`
	WorkerSelectionInvariant bool            `json:"worker_selection_invariant"`
	Retention                json.RawMessage `json:"retention"`
	Benchmarks               json.RawMessage `json:"benchmarks,omitempty"`
	ReleaseReport            json.RawMessage `json:"release_report,omitempty"`
	Ops01Passed              bool            `json:"ops01_passed"`
	Ops02Passed              bool            `json:"ops02_passed"`
	Ops03Passed              bool            `json:"ops03_passed"`
	ReportDigest             string          `json:"report_digest"`
	Detail                   string          `json:"detail"`
}

// RateTable is a loaded rate table set with metadata.
type RateTable struct {
	Name         string `json:"name"`
	FileName     string `json:"file_name"`
	FileHash     string `json:"file_hash"`
	VariantCount int    `json:"variant_count"`
}

// Lineage is a table lineage chain for a (group, basis) pair.
type Lineage struct {
	Group            string `json:"group"`
	Basis            string `json:"basis"`
	BaseTableName    string `json:"base_table_name"`
	BaseFileHash     string `json:"base_file_hash"`
	FinalFingerprint string `json:"final_fingerprint"`
	AdjustmentOrder  string `json:"adjustment_order"`
	AdjustmentCount  int    `json:"adjustment_count"`
}

// Run is a loaded run manifest with metadata.
type Run struct {
	RunID               string            `json:"run_id"`
	RunName             string            `json:"run_name"`
	CreatedAt           string            `json:"created_at"`
	ProjectionStartDate string            `json:"projection_start_date"`
	Status              string            `json:"status"`
	TotalPolicies       int               `json:"total_policies"`
	BlocksProcessed     int               `json:"blocks_processed"`
	ElapsedMs           int64             `json:"elapsed_ms"`
	HasMonthlyData      bool              `json:"has_monthly_data"`
	HasAuditData        bool              `json:"has_audit_data"`
	HasTraceData        bool              `json:"has_trace_data"`
	ProductHashes       map[string]string `json:"product_hashes"`
	AssumptionHashes    map[string]string `json:"assumption_hashes"`
	RateTableHashes     map[string]string `json:"rate_table_hashes"`
	LineageFingerprints map[string]string `json:"lineage_fingerprints"`
	// EngineBuild is the rips-engine build provenance from the manifest.
	// nil for pre-Phase-4 runs; the trail page renders "build info not
	// recorded" in that case. Wire format mirrors
	// `actuarial_math::common::BuildInfo` and the Go-side
	// `jobs.EngineBuild` — kept as a separate type here because catalog
	// is the per-run reader (which loads from manifests on disk) while
	// jobs.EngineBuild is the worker registration shape (which arrives
	// over HTTP). Same JSON shape, different lifetimes.
	EngineBuild *EngineBuild `json:"engine_build,omitempty"`

	// ThresholdBreaches lists each per-category rate threshold that
	// was exceeded at run completion. Empty for runs without
	// threshold monitoring configured (the default). Wire format
	// mirrors `actuarial_math::common::manifest::ThresholdBreach`.
	ThresholdBreaches []ThresholdBreach `json:"threshold_breaches,omitempty"`

	// OuterLoopBundle maps product id -> the outer-loop assumption
	// bundle that product resolved (per-product-assumptions Phase 2),
	// including its resolved discount_mode. Pre-Phase-2 single refs are
	// normalized by the Rust inspect mirror under the "(anchor)" key.
	// Empty on pre-Step-5 manifests (the run-detail section is then
	// omitted).
	OuterLoopBundle map[string]ResolvedBundleRef `json:"outer_loop_bundle,omitempty"`

	// BasisBundles maps product id -> basis name -> resolved bundle
	// reference (with discount_mode) — per-product-assumptions Phase 1.
	// Pre-per-product manifests are normalized by the Rust inspect
	// mirror under the "(anchor)" product key. Empty on pre-Step-5
	// manifests or runs with no inner-loop reserves.
	BasisBundles map[string]map[string]ResolvedBundleRef `json:"basis_bundles,omitempty"`

	// ReinvestmentModes maps each affinity group (product key) to the
	// human-readable label of the reinvestment strategy that governed
	// its bond-portfolio asset model (reinvest-config R1, REQ-031/032).
	// Groups without a configured strategy record "legacy_threshold".
	// Empty on pre-feature manifests and simple-asset-model runs.
	ReinvestmentModes map[string]string `json:"reinvestment_modes,omitempty"`

	// PhnyFlags lists AG 53 "Projected High Net Yield" review-threshold
	// crossings evaluated at run setup (reinvest-asset-classes R2,
	// REQ-141/151): "<group>/<class>@<tenor>mo" -> "net_spread 3.4% > 3%".
	// Review triggers requiring documented rationale — never errors.
	// Empty on pre-feature manifests and runs with no flagged classes.
	PhnyFlags map[string]string `json:"phny_flags,omitempty"`

	// ScenarioBasedReserves maps "<block>/<name>" to a one-line summary of a
	// configured CALM / Bermuda SBA post-process reserve (consumption mode,
	// valuation-window size, prescribed-scenario labels). Config provenance for
	// the candidate values in the block_scenario_reserve table. Empty when none
	// are configured (scenario-based-reserve feature).
	ScenarioBasedReserves map[string]string `json:"scenario_based_reserves,omitempty"`

	// AssumptionDispositions carries the contextual five-disposition ledger and
	// pre-march table-coverage audit recorded on the RunManifest (#635 ASM).
	AssumptionDispositions *AssumptionDispositionReport `json:"assumption_dispositions,omitempty"`

	// ResolvedValuationRules maps product/cohort key -> basis -> resolved
	// valuation rule provenance (#639 VAL-01).
	ResolvedValuationRules map[string]map[string]ResolvedValuationRule `json:"resolved_valuation_rules,omitempty"`

	// NumericalPolicy records the frozen effective numerical policy provenance (#642 NUM-01).
	NumericalPolicy *NumericalPolicySummary `json:"numerical_policy,omitempty"`

	// PopulationVerification records population & termination reconciliation outcomes (#633 POP-01..03).
	PopulationVerification *PopulationVerificationSummary `json:"population_verification,omitempty"`

	// ContractValueVerification records contract-value, loan, and guarantee reconciliation outcomes (#634 AV-01..03).
	ContractValueVerification *ContractValueVerificationSummary `json:"contract_value_verification,omitempty"`

	// ReinsuranceVerification records gross/ceded/net & multi-scenario reinsurance reconciliation outcomes (#636 REI-01..03).
	ReinsuranceVerification *ReinsuranceVerificationSummary `json:"reinsurance_verification,omitempty"`

	// ReserveCoverageVerification records required reserve calculation & aggregate bridge outcomes (#641 RSV-01..03).
	ReserveCoverageVerification *ReserveCoverageVerificationSummary `json:"reserve_coverage_verification,omitempty"`

	// AssetVerification records holding roll-forward, cash bridge, and portfolio tie-out outcomes (#638 AST-01..03).
	AssetVerification *AssetVerificationSummary `json:"asset_verification,omitempty"`

	// AccountingVerification records actuarial event, minor-unit ledger, and post-once presentation outcomes (#637 ACC-01..03).
	AccountingVerification *AccountingVerificationSummary `json:"accounting_verification,omitempty"`

	// ReferenceVerification records independent reference-portfolio verification outcomes (#644 REF-01..03).
	ReferenceVerification *ReferenceVerificationSummary `json:"reference_verification,omitempty"`

	// ExecutionEquivalence records multi-path execution equivalence verification outcomes (#643 EQV-01..03).
	ExecutionEquivalence *ExecutionEquivalenceSummary `json:"execution_equivalence,omitempty"`

	// PropertyVerification records property-based contract invariant verification outcomes (#645 PROP-01..03).
	PropertyVerification *PropertyVerificationSummary `json:"property_verification,omitempty"`

	// MetamorphicVerification records metamorphic validation & exclusion outcomes (#647 META-01..03).
	MetamorphicVerification *MetamorphicVerificationSummary `json:"metamorphic_verification,omitempty"`

	// ReplayProvenance records immutable input bundle & execution provenance (#646 REP-01..02).
	ReplayProvenance *ReplayProvenanceSummary `json:"replay_provenance,omitempty"`

	// ReplayVerification records bundle integrity & isolated replay comparison outcomes (#646 REP-03).
	ReplayVerification *ReplayVerificationSummary `json:"replay_verification,omitempty"`

	// RunComparison records manifest-first comparison & driver isolation outcomes (#648 CMP-01..03).
	RunComparison *RunComparisonSummary `json:"run_comparison,omitempty"`

	// ReserveMovementBridge records signed reserve movement bridge & residual isolation outcomes (#640 MOV-01..03).
	ReserveMovementBridge *ReserveMovementBridgeSummary `json:"reserve_movement_bridge,omitempty"`

	// AssuranceSummary records immutable per-family assurance rollups and exception links (#649 AUD-01..03).
	AssuranceSummary *AssuranceEvidenceSummary `json:"assurance_summary,omitempty"`

	// OperationsGovernance records six-tier operational governance, deterministic sampling, retention, and release review (#650 OPS-01..03).
	OperationsGovernance *OperationsGovernanceSummary `json:"operations_governance,omitempty"`

	// DecrementMode records outer-loop discrete stochastic decrement provenance when enabled (#451).
	DecrementMode *engine.DecrementModeConfig `json:"decrement_mode,omitempty"`
}

// ThresholdBreach is the Go-side mirror of the manifest's
// `ThresholdBreach` shape — one breach per persistable diagnostic
// category whose rate exceeded the configured threshold at run
// completion. Used by the diagnostics page to render a banner.
type ThresholdBreach struct {
	Category     string  `json:"category"`
	Count        uint64  `json:"count"`
	PolicyMonths uint64  `json:"policy_months"`
	Rate         float64 `json:"rate"`
	Threshold    float64 `json:"threshold"`
}

// EngineBuild is the manifest-side mirror of the BuildInfo struct emitted
// by `rips-engine version --json` and baked into every run manifest. The
// JSON field order matches the canonical Rust serialization so a
// round-trip test pins the contract.
type EngineBuild struct {
	Version        string   `json:"version"`
	GitSHA         string   `json:"git_sha"`
	GitShort       string   `json:"git_short"`
	GitDirty       bool     `json:"git_dirty"`
	BuildTimestamp string   `json:"build_timestamp"`
	RustcVersion   string   `json:"rustc_version"`
	RustcTarget    string   `json:"rustc_target"`
	Features       []string `json:"features"`
}
