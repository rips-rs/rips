//! Canonical strict Rust verifier for `RunManifest` publication assurance (`#860`, `#861`).
//!
//! Backed by [`ControlCatalog::current`], [`DiagnosticRollup::derive_result_quality`],
//! [`derive_publication_status`], and a strict JSON pre-scanner rejecting trailing
//! tokens, exact duplicate keys everywhere, Unicode simple-fold aliases (`ſ`/`K`/case)
//! in root and assurance sub-trees, explicit `null` on assurance fields, unknown keys
//! (including inside internally-tagged `outcome`), and `String` vs `u32` ID confusion
//! (`retried_ids=["1"]` vs `[1]`). [`RunManifest`](super::manifest::RunManifest)
//! remains lenient for historical `inspect` compatibility.
//!
//! # Assurance-Bearing `RunManifest` Field Inventory (40 Fields)
//!
//! | # | Field | Controls / Role | Strict Check |
//! |---|---|---|---|
//! | 1 | `run_id` | Identity | Non-null UUID, matches `expected_run_id` |
//! | 2 | `status` | Execution status | Non-null `"completed"` or `"failed"`; `"failed"` forbids release |
//! | 3 | `total_policies` | Policy count | Non-null `usize`, matches `policy_coverage × scenario_coverage` |
//! | 4 | `successful_policies` | Succeeded count | Non-null `usize`, `successful + failed == total_policies` |
//! | 5 | `failed_policies` | Failed count | Non-null `usize`; must be `0` when `result_quality.is_complete()` |
//! | 6 | `total_transactions` | Ledger count | Non-null `usize` |
//! | 7 | `blocks_processed` | Block count | Non-null `usize`, matches `by_block × scenario_coverage` |
//! | 8 | `threshold_breaches` | `QLT-02` | Non-null strict objects; non-empty `category`, finite `rate`/`threshold` |
//! | 9 | `degradation_counts` | Provenance | Non-null `BTreeMap<String, usize>` |
//! | 10 | `reinsurance` | `REI-01..03` | Non-null when present; forbids `not_applicable` |
//! | 11 | `decrement_mode` | Provenance | Non-null valid `DecrementMode` |
//! | 12 | `result_quality` | `CTL-03`, `QLT-02` | Required non-null; reconciled vs `derive_result_quality` |
//! | 13 | `publication_status` | `CTL-03` | Required non-null; reconciled vs `derive_publication_status` |
//! | 14 | `diagnostic_rollup` | `QLT-02`, `QLT-02W` | Strict keys; required if `QLT-02` evaluated; category sums match |
//! | 15 | `policy_coverage` | `QLT-01` | Strict keys & `String` IDs; required if `QLT-01` evaluated; non-empty `by_block` when `expected>0 && blocks>0` |
//! | 16 | `scenario_coverage` | `QLT-01`, `QLT-03`, `EQV-02` | Strict keys & `u32` IDs; required if `QLT-01`/`QLT-03` evaluated |
//! | 17 | `control_report` | `CTL-01..03` | Required; strict keys incl. `outcome`; internal, catalog & `CTL-03` checks |
//! | 18 | `research_exception` | `CTL-03`, `QLT-03` | Strict keys; validated when present |
//! | 19 | `completeness_disclosure` | `QLT-03` | Strict keys; matches `research_exception`, `included < expected`, `omitted` unique & summed |
//! | 20 | `assumption_dispositions` | `ASM-01..03` | Required if evaluated; reconciled vs `ASM-01..03` |
//! | 21 | `resolved_valuation_rules` | `VAL-01` | Required non-empty if `VAL-01=passed` (`total_policies>0`) |
//! | 22 | `valuation_verification` | `VAL-02..03` | Required if evaluated; violations & audit presence vs `VAL-02..03` |
//! | 23 | `numerical_policy` | `NUM-01` | Required if evaluated; `verify_hash()` & `relaxed_metrics` vs `NUM-01` |
//! | 24 | `numerical_verification` | `NUM-02..03` | Required if evaluated; violations/nonfinite/series/draw/bias vs `NUM-02..03` |
//! | 25 | `population_verification` | `POP-01..03` | Required if evaluated; `pop01..03_passed` |
//! | 26 | `reference_verification` | `REF-01..03` | Required if evaluated; `ref01..03_passed` |
//! | 27 | `execution_equivalence` | `EQV-01..03` | Required if `EQV-01`/`EQV-03` evaluated; `eqv01..03_passed` (else `EQV-02` vs `scenario_coverage`) |
//! | 28 | `contract_value_verification` | `AV-01..03` | Required if evaluated; `av01..03_passed` |
//! | 29 | `reinsurance_verification` | `REI-01..03` | Required if evaluated; `rei01..03_passed` |
//! | 30 | `reserve_coverage_verification` | `RSV-01..03` | Required if evaluated; `rsv01..03_passed` |
//! | 31 | `asset_verification` | `AST-01..03` | Required if evaluated; `ast01..03_passed` |
//! | 32 | `accounting_verification` | `ACC-01..03` | Required if evaluated; `acc01..03_passed` |
//! | 33 | `property_verification` | `PROP-01..03` | Required if evaluated; `prop01..03_passed` |
//! | 34 | `metamorphic_verification` | `META-01..03` | Required if evaluated; `meta01..03_passed` |
//! | 35 | `replay_provenance` | `REP-01..02` | Required if `REP-01`/`REP-02` passed; artifact/digest/checksum |
//! | 36 | `replay_verification` | `REP-03` | Required if evaluated; `rep03_passed` |
//! | 37 | `run_comparison` | `CMP-01..03` | Required if evaluated; `cmp01..03_passed` |
//! | 38 | `reserve_movement_bridge` | `MOV-01..03` | Required if evaluated; `mov01..03_passed` |
//! | 39 | `assurance_summary` | `AUD-01..03` | Required if evaluated; `aud01..03_passed` |
//! | 40 | `operations_governance` | `OPS-01..03` | Required if evaluated; `ops01..03_passed` |

use std::collections::{BTreeMap, BTreeSet};

use serde::de::{
    self, DeserializeOwned, EnumAccess, IntoDeserializer, MapAccess, SeqAccess, VariantAccess,
    Visitor,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::accounting_reconciliation::{AccountingExceptionKind, AccountingVerificationReport};
use super::asset_reconciliation::{AssetReconciliationExceptionKind, AssetVerificationReport};
use super::assumptions::AssumptionDispositionReport;
use super::assurance_report::AssuranceEvidenceSummary;
use super::comparison::RunComparisonReport;
use super::contract_value::{ContractValueExceptionKind, ContractValueVerificationReport};
use super::controls::{
    ControlCatalog, ControlEvaluationRecord, ControlEvaluationReport, ControlOutcome,
    ControlSeverity, CoverageSummary, DiagnosticRollup, DistributionCompletenessDisclosure,
    PolicyCoverageSummary, PublicationStatus, ResearchExceptionConfig, ResultQuality,
    derive_publication_status,
};
use super::execution_equivalence::ExecutionEquivalenceReport;
use super::manifest::{ReinsuranceManifestProvenance, RunManifest, ThresholdBreach};
use super::metamorphic::MetamorphicVerificationReport;
use super::numerical::{
    CohortBiasSummary, MaterialityRule, NumericalPolicy, NumericalVerificationReport,
    StatisticalEquivalenceOutcome,
};
use super::operations_governance::OperationsGovernanceReport;
use super::population::{
    PopulationExceptionKind, PopulationScopeKind, PopulationVerificationReport,
};
use super::property_invariants::PropertyVerificationReport;
use super::reference_portfolio::ReferencePortfolioVerificationReport;
use super::reinsurance_reconciliation::{ReinsuranceExceptionKind, ReinsuranceVerificationReport};
use super::replay::{ReplayProvenance, ReplayVerificationReport};
use super::reserve_coverage::{ReserveCoverageExceptionKind, ReserveCoverageVerificationReport};
use super::reserve_movement::ReserveMovementBridgeReport;
use super::valuation::{ResolvedValuationRule, ValuationVerificationReport};
use crate::policy_month::DecrementMode;

const ASSURANCE_ROOT_FIELDS: &[&str] = &[
    "run_id",
    "status",
    "total_policies",
    "successful_policies",
    "failed_policies",
    "total_transactions",
    "blocks_processed",
    "threshold_breaches",
    "degradation_counts",
    "reinsurance",
    "decrement_mode",
    "result_quality",
    "publication_status",
    "diagnostic_rollup",
    "policy_coverage",
    "scenario_coverage",
    "control_report",
    "research_exception",
    "completeness_disclosure",
    "assumption_dispositions",
    "resolved_valuation_rules",
    "valuation_verification",
    "numerical_policy",
    "numerical_verification",
    "population_verification",
    "reference_verification",
    "execution_equivalence",
    "contract_value_verification",
    "reinsurance_verification",
    "reserve_coverage_verification",
    "asset_verification",
    "accounting_verification",
    "property_verification",
    "metamorphic_verification",
    "replay_provenance",
    "replay_verification",
    "run_comparison",
    "reserve_movement_bridge",
    "assurance_summary",
    "operations_governance",
];

const CASE_SENSITIVE_ROOT_MAPS: &[&str] = &[
    "product_hashes",
    "assumption_hashes",
    "rate_table_hashes",
    "lineage_fingerprints",
    "solved_endowment_premiums",
    "outer_loop_bundle",
    "basis_bundles",
    "reinvestment_modes",
    "phny_flags",
    "scenario_based_reserves",
    "aggregate_stochastic_reserve",
];

/// Typed verdict returned by [`verify_manifest_assurance`] and `rips-engine verify-manifest`.
/// `ok: true` means valid/consistent evidence even when `publication_status` is `blocked` or `research_only`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestAssuranceVerdict {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_quality: Option<ResultQuality>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_status: Option<PublicationStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_policies: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successful_policies: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_policies: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_transactions: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks_processed: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_breach_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_coverage_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_coverage_expected: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_coverage_by_block_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_coverage_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_coverage_expected: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_completeness_disclosure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_report: Option<ControlEvaluationReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_rollup: Option<DiagnosticRollup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub research_exception: Option<ResearchExceptionConfig>,
}

impl ManifestAssuranceVerdict {
    fn fail(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: Some(reason.into()),
            ..Self::default()
        }
    }
}

// ============================================================================
// Hand-Written Strict JSON Pre-Scanner
// ============================================================================

fn fold_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\u{017F}' => out.push('s'),
            '\u{212A}' => out.push('k'),
            _ => out.extend(ch.to_lowercase()),
        }
    }
    out
}

struct StrictJsonScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
    folded_root: BTreeMap<String, &'static str>,
}

impl<'a> StrictJsonScanner<'a> {
    fn scan(raw: &'a str) -> Result<(), String> {
        let folded_root = ASSURANCE_ROOT_FIELDS
            .iter()
            .map(|&f| (fold_key(f), f))
            .collect();
        let mut s = Self {
            bytes: raw.as_bytes(),
            pos: 0,
            folded_root,
        };
        s.skip_ws();
        match s.peek() {
            Some(b'{') => s.obj(0, true, true, "$")?,
            Some(_) => return Err("manifest JSON root must be an object".to_string()),
            None => return Err("manifest JSON is empty".to_string()),
        }
        s.skip_ws();
        if s.pos < s.bytes.len() {
            return Err(format!("trailing JSON data at byte offset {}", s.pos));
        }
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn next_b(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn val(&mut self, depth: usize, fold: bool, path: &str) -> Result<(), String> {
        if depth > 128 {
            return Err(format!("JSON nesting depth exceeded at {path}"));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.obj(depth + 1, false, fold, path),
            Some(b'[') => self.arr(depth + 1, fold, path),
            Some(b'"') => self.str_lit(path).map(|_| ()),
            Some(b't') => self.expect(b"true", path),
            Some(b'f') => self.expect(b"false", path),
            Some(b'n') => self.expect(b"null", path),
            Some(b'-' | b'0'..=b'9') => self.num(path),
            Some(b) => Err(format!("invalid JSON byte 0x{b:02x} at {path}")),
            None => Err(format!("unexpected end of JSON at {path}")),
        }
    }

    fn expect(&mut self, lit: &[u8], path: &str) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("invalid JSON literal at {path}"))
        }
    }

    fn obj(&mut self, depth: usize, is_root: bool, fold: bool, path: &str) -> Result<(), String> {
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        let (mut exact, mut folded_seen) = (BTreeSet::new(), BTreeMap::new());
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected key string at {path}"));
            }
            let key = self.str_lit(path)?;
            if !exact.insert(key.clone()) {
                return Err(format!("duplicate JSON key '{key}' at {path}"));
            }
            let fk = fold_key(&key);
            if is_root
                && let Some(&canon) = self.folded_root.get(&fk)
                && key != canon
            {
                return Err(format!(
                    "non-canonical Unicode/case alias key '{key}' for '{canon}' at {path}"
                ));
            }
            if fold && let Some(prev) = folded_seen.insert(fk, key.clone()) {
                return Err(format!(
                    "folded duplicate JSON key '{key}' collides with '{prev}' at {path}"
                ));
            }
            self.skip_ws();
            if self.next_b() != Some(b':') {
                return Err(format!("expected ':' at {path}.{key}"));
            }
            let child_fold = if is_root {
                !CASE_SENSITIVE_ROOT_MAPS.contains(&key.as_str())
            } else {
                fold
            };
            self.val(depth, child_fold, &format!("{path}.{key}"))?;
            self.skip_ws();
            match self.next_b() {
                Some(b',') => continue,
                Some(b'}') => return Ok(()),
                _ => return Err(format!("expected ',' or '}}' at {path}")),
            }
        }
    }

    fn arr(&mut self, depth: usize, fold: bool, path: &str) -> Result<(), String> {
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        let mut i = 0usize;
        loop {
            self.val(depth, fold, &format!("{path}[{i}]"))?;
            i += 1;
            self.skip_ws();
            match self.next_b() {
                Some(b',') => continue,
                Some(b']') => return Ok(()),
                _ => return Err(format!("expected ',' or ']' at {path}")),
            }
        }
    }

    fn str_lit(&mut self, path: &str) -> Result<String, String> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let b = self
                .next_b()
                .ok_or_else(|| format!("unterminated string at {path}"))?;
            match b {
                b'"' => return Ok(out),
                b'\\' => match self
                    .next_b()
                    .ok_or_else(|| format!("unterminated escape at {path}"))?
                {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.hex4(path)?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.next_b() != Some(b'\\') || self.next_b() != Some(b'u') {
                                return Err(format!("lone high surrogate \\u{code:04X} at {path}"));
                            }
                            let low = self.hex4(path)?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(format!(
                                    "invalid low surrogate \\u{low:04X} at {path}"
                                ));
                            }
                            let cp = 0x10000
                                + (((code as u32) - 0xD800) << 10)
                                + ((low as u32) - 0xDC00);
                            out.push(
                                char::from_u32(cp)
                                    .ok_or_else(|| format!("invalid surrogate at {path}"))?,
                            );
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(format!("lone low surrogate \\u{code:04X} at {path}"));
                        } else {
                            out.push(
                                char::from_u32(code as u32)
                                    .ok_or_else(|| format!("invalid \\u{code:04X} at {path}"))?,
                            );
                        }
                    }
                    e => return Err(format!("invalid escape '\\{}' at {path}", e as char)),
                },
                0x00..=0x1F => return Err(format!("unescaped control char 0x{b:02x} at {path}")),
                b if b < 0x80 => out.push(b as char),
                _ => {
                    let start = self.pos - 1;
                    let width = match b {
                        0xC0..=0xDF => 2,
                        0xE0..=0xEF => 3,
                        0xF0..=0xF7 => 4,
                        _ => return Err(format!("invalid UTF-8 byte at {path}")),
                    };
                    let slice = self
                        .bytes
                        .get(start..start + width)
                        .ok_or_else(|| format!("truncated UTF-8 at {path}"))?;
                    out.push_str(
                        std::str::from_utf8(slice)
                            .map_err(|_| format!("invalid UTF-8 at {path}"))?,
                    );
                    self.pos = start + width;
                }
            }
        }
    }

    fn hex4(&mut self, path: &str) -> Result<u16, String> {
        let s = self
            .bytes
            .get(self.pos..self.pos + 4)
            .and_then(|sl| std::str::from_utf8(sl).ok())
            .ok_or_else(|| format!("invalid \\uXXXX escape at {path}"))?;
        let v = u16::from_str_radix(s, 16)
            .map_err(|_| format!("invalid hex escape \\u{s} at {path}"))?;
        self.pos += 4;
        Ok(v)
    }

    fn num(&mut self, path: &str) -> Result<(), String> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next_b() {
            Some(b'0') => {}
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid JSON number at {path}")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid fraction at {path}"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid exponent at {path}"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }
}

// ============================================================================
// Recursive Strict Value Deserializer (deny_unknown_fields across all sub-reports)
// ============================================================================

struct StrictValueDeserializer<'a>(&'a Value);

struct StrictSeqAccess<'a> {
    iter: std::slice::Iter<'a, Value>,
}

impl<'de> SeqAccess<'de> for StrictSeqAccess<'de> {
    type Error = serde_json::Error;
    fn next_element_seed<T: de::DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        match self.iter.next() {
            Some(v) => seed.deserialize(StrictValueDeserializer(v)).map(Some),
            None => Ok(None),
        }
    }
}

struct StrictMapAccess<'a> {
    iter: serde_json::map::Iter<'a>,
    value: Option<&'a Value>,
}

impl<'de> MapAccess<'de> for StrictMapAccess<'de> {
    type Error = serde_json::Error;
    fn next_key_seed<K: de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        match self.iter.next() {
            Some((k, v)) => {
                self.value = Some(v);
                seed.deserialize(k.as_str().into_deserializer()).map(Some)
            }
            None => Ok(None),
        }
    }
    fn next_value_seed<V: de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let v = self
            .value
            .take()
            .ok_or_else(|| de::Error::custom("map value missing for key"))?;
        seed.deserialize(StrictValueDeserializer(v))
    }
}

struct StrictEnumAccess<'a> {
    variant: &'a str,
    payload: Option<&'a Value>,
}

impl<'de> EnumAccess<'de> for StrictEnumAccess<'de> {
    type Error = serde_json::Error;
    type Variant = StrictVariantAccess<'de>;
    fn variant_seed<V: de::DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Self::Error> {
        let val = seed.deserialize(self.variant.into_deserializer())?;
        Ok((val, StrictVariantAccess(self.payload)))
    }
}

struct StrictVariantAccess<'a>(Option<&'a Value>);

impl<'de> VariantAccess<'de> for StrictVariantAccess<'de> {
    type Error = serde_json::Error;
    fn unit_variant(self) -> Result<(), Self::Error> {
        match self.0 {
            None => Ok(()),
            Some(_) => Err(de::Error::custom("expected unit variant")),
        }
    }
    fn newtype_variant_seed<T: de::DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<T::Value, Self::Error> {
        let v = self
            .0
            .ok_or_else(|| de::Error::custom("expected newtype variant payload"))?;
        seed.deserialize(StrictValueDeserializer(v))
    }
    fn tuple_variant<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let Some(Value::Array(arr)) = self.0 else {
            return Err(de::Error::custom("expected array for tuple variant"));
        };
        visitor.visit_seq(StrictSeqAccess { iter: arr.iter() })
    }
    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let Some(Value::Object(map)) = self.0 else {
            return Err(de::Error::custom("expected object for struct variant"));
        };
        for k in map.keys() {
            if !fields.contains(&k.as_str()) {
                return Err(de::Error::custom(format!(
                    "unknown field '{k}' in struct variant"
                )));
            }
        }
        visitor.visit_map(StrictMapAccess {
            iter: map.iter(),
            value: None,
        })
    }
}

macro_rules! fwd_scalar {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                self.0.$method(visitor)
            }
        )*
    };
}

impl<'de> Deserializer<'de> for StrictValueDeserializer<'de> {
    type Error = serde_json::Error;

    fwd_scalar!(
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_string,
        deserialize_bytes,
        deserialize_byte_buf,
        deserialize_unit,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.0 {
            Value::Array(arr) => visitor.visit_seq(StrictSeqAccess { iter: arr.iter() }),
            Value::Object(map) => visitor.visit_map(StrictMapAccess {
                iter: map.iter(),
                value: None,
            }),
            other => other.deserialize_any(visitor),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        if self.0.is_null() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_unit_struct(name, visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.0 {
            Value::Array(arr) => visitor.visit_seq(StrictSeqAccess { iter: arr.iter() }),
            _ => Err(de::Error::custom("expected JSON array")),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.0 {
            Value::Object(map) => visitor.visit_map(StrictMapAccess {
                iter: map.iter(),
                value: None,
            }),
            _ => Err(de::Error::custom("expected JSON object")),
        }
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let Value::Object(map) = self.0 else {
            return Err(de::Error::custom(format!(
                "expected JSON object for {name}"
            )));
        };
        for k in map.keys() {
            if !fields.contains(&k.as_str()) {
                return Err(de::Error::custom(format!("unknown field '{k}' in {name}")));
            }
        }
        visitor.visit_map(StrictMapAccess {
            iter: map.iter(),
            value: None,
        })
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.0 {
            Value::String(s) => visitor.visit_enum(StrictEnumAccess {
                variant: s.as_str(),
                payload: None,
            }),
            Value::Object(map) if map.len() == 1 => {
                let (k, v) = map.iter().next().unwrap();
                visitor.visit_enum(StrictEnumAccess {
                    variant: k.as_str(),
                    payload: Some(v),
                })
            }
            _ => Err(de::Error::custom(format!(
                "expected string or single-entry object for enum {name}"
            ))),
        }
    }
}

// ============================================================================
// Strict Key/Null Validation (core non-null + internally-tagged enums)
// ============================================================================

fn check_obj_keys<'a>(
    val: &'a Value,
    path: &str,
    allowed: &[&str],
    non_null: &[&str],
) -> Result<&'a Map<String, Value>, String> {
    let m = val
        .as_object()
        .ok_or_else(|| format!("{path} must be a JSON object"))?;
    for k in m.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("unknown field '{k}' in {path}"));
        }
    }
    for &k in non_null {
        if m.get(k).is_some_and(Value::is_null) {
            return Err(format!("{path}.{k} must not be null"));
        }
    }
    Ok(m)
}

fn check_non_null_fields(val: &Value, path: &str, non_null: &[&str]) -> Result<(), String> {
    let m = val
        .as_object()
        .ok_or_else(|| format!("{path} must be a JSON object"))?;
    for &k in non_null {
        if m.get(k).is_some_and(Value::is_null) {
            return Err(format!("{path}.{k} must not be null"));
        }
    }
    Ok(())
}

fn check_coverage_non_null(val: &Value, path: &str) -> Result<(), String> {
    const KEYS: &[&str] = &[
        "expected_count",
        "completed_unique_count",
        "total_attempts_received",
        "retry_count",
        "retried_ids",
        "missing_ids",
        "duplicate_ids",
        "unexpected_ids",
    ];
    check_non_null_fields(val, path, KEYS)
}

fn validate_strict_objects(map: &Map<String, Value>) -> Result<(), String> {
    if let Some(cr) = map.get("control_report") {
        check_non_null_fields(
            cr,
            "control_report",
            &[
                "catalog_version",
                "catalog_hash",
                "summary",
                "advisory_disclosures",
                "evaluations",
            ],
        )?;
        if let Some(evals) = cr.get("evaluations").and_then(Value::as_array) {
            for (i, ev) in evals.iter().enumerate() {
                let p = format!("control_report.evaluations[{i}]");
                check_non_null_fields(ev, &p, &["missing_evidence", "outcome"])?;
                if let Some(out) = ev.get("outcome") {
                    let op = format!("{p}.outcome");
                    let om = out
                        .as_object()
                        .ok_or_else(|| format!("{op} must be an object"))?;
                    match om.get("state").and_then(Value::as_str) {
                        Some("passed") => {
                            check_obj_keys(out, &op, &["state"], &["state"])?;
                        }
                        Some("failed" | "warning" | "not_applicable" | "not_evaluated") => {
                            check_obj_keys(out, &op, &["state", "reason"], &["state", "reason"])?;
                            if om
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .is_empty()
                            {
                                return Err(format!("{op}.reason must be non-empty"));
                            }
                        }
                        _ => return Err(format!("{op}.state is invalid or missing")),
                    }
                }
            }
        }
    }
    if let Some(pc) = map.get("policy_coverage") {
        check_non_null_fields(pc, "policy_coverage", &["run", "by_block"])?;
        if let Some(run) = pc.get("run") {
            check_coverage_non_null(run, "policy_coverage.run")?;
        }
        if let Some(bb) = pc.get("by_block").and_then(Value::as_object) {
            for (bid, blk) in bb {
                check_coverage_non_null(blk, &format!("policy_coverage.by_block.{bid}"))?;
            }
        }
    }
    if let Some(sc) = map.get("scenario_coverage") {
        check_coverage_non_null(sc, "scenario_coverage")?;
    }
    if let Some(dr) = map.get("diagnostic_rollup") {
        check_non_null_fields(
            dr,
            "diagnostic_rollup",
            &[
                "info_count",
                "warning_count",
                "error_count",
                "critical_count",
                "categories",
            ],
        )?;
        if let Some(cats) = dr.get("categories").and_then(Value::as_object) {
            for (cname, cval) in cats {
                check_non_null_fields(
                    cval,
                    &format!("diagnostic_rollup.categories.{cname}"),
                    &[
                        "warning_count",
                        "error_count",
                        "critical_count",
                        "affected_blocks",
                        "affected_policy_scenario_pairs",
                    ],
                )?;
            }
        }
    }
    if let Some(ad) = map.get("assumption_dispositions")
        && let Some(tcs) = ad.get("table_coverage").and_then(Value::as_array)
    {
        for (i, tc) in tcs.iter().enumerate() {
            if let Some(st) = tc.get("coverage") {
                let sp = format!("assumption_dispositions.table_coverage[{i}].coverage");
                let sm = st
                    .as_object()
                    .ok_or_else(|| format!("{sp} must be an object"))?;
                match sm.get("status").and_then(Value::as_str) {
                    Some("exact_coverage") => {
                        check_obj_keys(st, &sp, &["status"], &["status"])?;
                    }
                    Some("approved_interpolation") => {
                        let ks = &["status", "method", "interior_range"];
                        check_obj_keys(st, &sp, ks, ks)?;
                    }
                    Some("approved_tail_clamp") => {
                        let ks = &["status", "axis", "table_max", "required_max", "rule"];
                        check_obj_keys(st, &sp, ks, ks)?;
                    }
                    Some("coverage_gap") => {
                        check_obj_keys(st, &sp, &["status", "detail"], &["status", "detail"])?;
                    }
                    _ => return Err(format!("{sp}.status is invalid or missing")),
                }
            }
        }
    }
    if let Some(nv) = map.get("numerical_verification")
        && let Some(drs) = nv.get("draw_reports").and_then(Value::as_array)
    {
        for (i, dr) in drs.iter().enumerate() {
            if let Some(out) = dr.get("outcome") {
                let op = format!("numerical_verification.draw_reports[{i}].outcome");
                let om = out
                    .as_object()
                    .ok_or_else(|| format!("{op} must be an object"))?;
                match om.get("status").and_then(Value::as_str) {
                    Some("equivalent") => {
                        check_obj_keys(out, &op, &["status"], &["status"])?;
                    }
                    Some("not_equivalent" | "inconclusive" | "failed_non_finite") => {
                        check_obj_keys(out, &op, &["status", "reason"], &["status", "reason"])?;
                    }
                    _ => return Err(format!("{op}.status is invalid or missing")),
                }
            }
        }
    }
    if let Some(mv) = map.get("metamorphic_verification")
        && let Some(crs) = mv.get("case_results").and_then(Value::as_array)
    {
        for (i, cr) in crs.iter().enumerate() {
            if let Some(app) = cr.get("applicability") {
                let ap = format!("metamorphic_verification.case_results[{i}].applicability");
                let am = app
                    .as_object()
                    .ok_or_else(|| format!("{ap} must be an object"))?;
                match am.get("status").and_then(Value::as_str) {
                    Some("applicable") => {
                        check_obj_keys(app, &ap, &["status"], &["status"])?;
                    }
                    Some("excluded") => {
                        let ks = &["status", "reason", "explanation"];
                        check_obj_keys(app, &ap, ks, ks)?;
                    }
                    _ => return Err(format!("{ap}.status is invalid or missing")),
                }
            }
        }
    }
    if let Some(rc) = map.get("run_comparison")
        && let Some(deltas) = rc.get("deltas").and_then(Value::as_array)
    {
        for (i, d) in deltas.iter().enumerate() {
            if let Some(pc) = d.get("pct_change") {
                let pp = format!("run_comparison.deltas[{i}].pct_change");
                let pm = pc
                    .as_object()
                    .ok_or_else(|| format!("{pp} must be an object"))?;
                match pm.get("kind").and_then(Value::as_str) {
                    Some("undefined_zero_base") => {
                        check_obj_keys(pc, &pp, &["kind"], &["kind"])?;
                    }
                    Some("defined") => {
                        check_obj_keys(pc, &pp, &["kind", "ratio"], &["kind", "ratio"])?;
                    }
                    _ => return Err(format!("{pp}.kind is invalid or missing")),
                }
            }
        }
    }
    Ok(())
}

// ============================================================================
// Verification Helpers & Public Entrypoint
// ============================================================================

fn parse_req<T: DeserializeOwned>(map: &Map<String, Value>, field: &str) -> Result<T, String> {
    let val = map
        .get(field)
        .ok_or_else(|| format!("missing required field '{field}'"))?;
    if val.is_null() {
        return Err(format!("required field '{field}' must not be null"));
    }
    T::deserialize(StrictValueDeserializer(val))
        .map_err(|e| format!("invalid field '{field}': {e}"))
}

fn parse_opt<T: DeserializeOwned>(
    map: &Map<String, Value>,
    field: &str,
) -> Result<Option<T>, String> {
    let Some(val) = map.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Err(format!("assurance field '{field}' must not be null"));
    }
    T::deserialize(StrictValueDeserializer(val))
        .map(Some)
        .map_err(|e| format!("invalid field '{field}': {e}"))
}

fn is_evaluated(evals: &BTreeMap<&str, &ControlEvaluationRecord>, cid: &str) -> bool {
    evals.get(cid).is_some_and(|ev| {
        !matches!(
            ev.outcome,
            ControlOutcome::NotApplicable { .. } | ControlOutcome::NotEvaluated { .. }
        )
    })
}

const STANDALONE_REPORT_FIELDS: &[&str] = &[
    "reference_verification",
    "execution_equivalence",
    "property_verification",
    "metamorphic_verification",
    "replay_verification",
    "run_comparison",
    "reserve_movement_bridge",
    "assurance_summary",
    "operations_governance",
];

const ALWAYS_APPLICABLE_PROJECTION_CONTROLS: &[&str] = &[
    "CFG-01", "CFG-02", "QLT-01", "QLT-02", "QLT-02W", "ASM-01", "ASM-02", "ASM-03", "NUM-01",
    "NUM-02", "NUM-03", "POP-01", "POP-02", "POP-03", "AV-01", "AV-02", "AV-03", "RSV-01",
    "RSV-02", "RSV-03", "AST-01", "AST-02", "AST-03", "ACC-01", "ACC-02", "ACC-03", "REP-01",
    "REP-02", "CTL-03",
];

fn check_bool(
    evals: &BTreeMap<&str, &ControlEvaluationRecord>,
    name: &str,
    cid: &str,
    ok: bool,
) -> Result<(), String> {
    let ev = evals
        .get(cid)
        .ok_or_else(|| format!("control_report missing required control '{cid}' for {name}"))?;
    match (&ev.outcome, ok) {
        (ControlOutcome::Passed, true) | (ControlOutcome::Failed { .. }, false) => Ok(()),
        _ => Err(format!(
            "{name} expects {cid}={} but control_report records {:?}",
            if ok { "passed" } else { "failed" },
            ev.outcome
        )),
    }
}

fn forbid_not_applicable(
    evals: &BTreeMap<&str, &ControlEvaluationRecord>,
    cid: &str,
    reason: &str,
) -> Result<(), String> {
    if let Some(ev) = evals.get(cid)
        && matches!(ev.outcome, ControlOutcome::NotApplicable { .. })
    {
        return Err(format!(
            "control '{cid}' cannot be not_applicable ({reason})"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct BiasCheckOpts {
    check_mean_bias: bool,
    exact_abs_agg: bool,
    is_single_scenario_bias: bool,
}

fn check_scope_abs_residuals(
    name: &str,
    sums: impl Iterator<Item = f64>,
    cb: &CohortBiasSummary,
) -> Result<(), String> {
    let mut total = 0.0f64;
    let mut count = 0usize;
    for s in sums {
        if !s.is_finite() || s < 0.0 {
            return Err(format!(
                "{name}.block_scopes.abs_residual_sum must be finite and non-negative"
            ));
        }
        total += s;
        count += 1;
    }
    if count > 0 {
        if total + 1e-6 * (1.0 + total) < cb.max_abs_error {
            return Err(format!(
                "{name}.block_scopes.abs_residual_sum ({total}) < cohort_bias.max_abs_error ({})",
                cb.max_abs_error
            ));
        }
        if total + 1e-6 * (1.0 + total) < cb.abs_aggregate_diff {
            return Err(format!(
                "{name}.block_scopes.abs_residual_sum ({total}) < cohort_bias.abs_aggregate_diff ({})",
                cb.abs_aggregate_diff
            ));
        }
    }
    Ok(())
}

fn validate_cohort_bias(
    cb: &CohortBiasSummary,
    name: &str,
    max_bias_exceptions: Option<usize>,
    opts: BiasCheckOpts,
    materiality: Option<&MaterialityRule>,
) -> Result<(), String> {
    let counts = cb
        .positive_count
        .checked_add(cb.negative_count)
        .and_then(|v| v.checked_add(cb.zero_count))
        .ok_or_else(|| format!("{name}.cohort_bias count overflow"))?;
    if counts != cb.sample_size {
        return Err(format!(
            "{name}.cohort_bias sign counts ({counts}) != sample_size ({})",
            cb.sample_size
        ));
    }
    if cb.individual_failures > cb.sample_size {
        return Err(format!(
            "{name}.cohort_bias individual_failures ({}) > sample_size ({})",
            cb.individual_failures, cb.sample_size
        ));
    }
    if let Some(max_exc) = max_bias_exceptions
        && cb.individual_failures > max_exc
    {
        return Err(format!(
            "{name}.cohort_bias individual_failures ({}) > backing bias exception count ({max_exc})",
            cb.individual_failures
        ));
    }
    if !cb.breach_reasons.is_empty() && !cb.materiality_breached {
        return Err(format!(
            "{name}.cohort_bias has breach_reasons while materiality_breached=false"
        ));
    }
    for (fname, val) in [
        ("max_abs_error", cb.max_abs_error),
        ("p50_abs_error", cb.p50_abs_error),
        ("p95_abs_error", cb.p95_abs_error),
        ("p99_abs_error", cb.p99_abs_error),
        ("signed_aggregate_diff", cb.signed_aggregate_diff),
        ("abs_aggregate_diff", cb.abs_aggregate_diff),
        ("signed_aggregate_rel", cb.signed_aggregate_rel),
        ("mean_signed_bias", cb.mean_signed_bias),
    ] {
        if !val.is_finite() {
            return Err(format!("{name}.cohort_bias.{fname} must be finite"));
        }
    }
    if cb.max_abs_error < 0.0
        || cb.p50_abs_error < 0.0
        || cb.p95_abs_error < 0.0
        || cb.p99_abs_error < 0.0
        || cb.abs_aggregate_diff < 0.0
        || cb.signed_aggregate_rel < 0.0
    {
        return Err(format!(
            "{name}.cohort_bias error/aggregate magnitudes must be non-negative"
        ));
    }
    if cb.p50_abs_error > cb.p95_abs_error
        || cb.p95_abs_error > cb.p99_abs_error
        || cb.p99_abs_error > cb.max_abs_error
    {
        return Err(format!(
            "{name}.cohort_bias percentiles violate p50 <= p95 <= p99 <= max_abs_error"
        ));
    }
    if cb.sample_size == 0 {
        if cb.max_abs_error != 0.0
            || cb.p50_abs_error != 0.0
            || cb.p95_abs_error != 0.0
            || cb.p99_abs_error != 0.0
            || cb.abs_aggregate_diff != 0.0
            || cb.signed_aggregate_diff != 0.0
            || cb.signed_aggregate_rel != 0.0
            || cb.mean_signed_bias != 0.0
            || cb.worst_record_id.is_some()
            || cb.materiality_breached
        {
            return Err(format!(
                "{name}.cohort_bias with sample_size=0 must have zero errors, no worst_record_id, and materiality_breached=false"
            ));
        }
        return Ok(());
    }
    let nonzero = cb.positive_count + cb.negative_count;
    if cb.positive_count == 0 && cb.negative_count == 0 {
        if cb.max_abs_error != 0.0
            || cb.abs_aggregate_diff != 0.0
            || cb.signed_aggregate_diff != 0.0
            || cb.signed_aggregate_rel != 0.0
            || cb.mean_signed_bias != 0.0
            || cb.individual_failures != 0
        {
            return Err(format!(
                "{name}.cohort_bias with zero non-zero errors must have zero diffs and zero individual_failures"
            ));
        }
    } else {
        if cb.max_abs_error <= 0.0 {
            return Err(format!(
                "{name}.cohort_bias with non-zero error counts must have max_abs_error > 0"
            ));
        }
        if cb.positive_count > 0 && cb.negative_count == 0 {
            if cb.signed_aggregate_diff <= 0.0 {
                return Err(format!(
                    "{name}.cohort_bias has only positive errors but signed_aggregate_diff ({}) <= 0",
                    cb.signed_aggregate_diff
                ));
            }
            if cb.signed_aggregate_diff + 1e-9 * (1.0 + cb.max_abs_error) < cb.max_abs_error
                || cb.abs_aggregate_diff + 1e-9 * (1.0 + cb.max_abs_error) < cb.max_abs_error
            {
                return Err(format!(
                    "{name}.cohort_bias with only positive errors has aggregate ({}/{}) < max_abs_error ({})",
                    cb.signed_aggregate_diff, cb.abs_aggregate_diff, cb.max_abs_error
                ));
            }
        }
        if cb.negative_count > 0 && cb.positive_count == 0 {
            if cb.signed_aggregate_diff >= 0.0 {
                return Err(format!(
                    "{name}.cohort_bias has only negative errors but signed_aggregate_diff ({}) >= 0",
                    cb.signed_aggregate_diff
                ));
            }
            if -cb.signed_aggregate_diff + 1e-9 * (1.0 + cb.max_abs_error) < cb.max_abs_error
                || cb.abs_aggregate_diff + 1e-9 * (1.0 + cb.max_abs_error) < cb.max_abs_error
            {
                return Err(format!(
                    "{name}.cohort_bias with only negative errors has aggregate ({}/{}) magnitude < max_abs_error ({})",
                    cb.signed_aggregate_diff, cb.abs_aggregate_diff, cb.max_abs_error
                ));
            }
        }
    }
    if cb.abs_aggregate_diff + 1e-9 * (1.0 + cb.abs_aggregate_diff) < cb.signed_aggregate_diff.abs()
    {
        return Err(format!(
            "{name}.cohort_bias abs_aggregate_diff ({}) < |signed_aggregate_diff| ({})",
            cb.abs_aggregate_diff,
            cb.signed_aggregate_diff.abs()
        ));
    }
    if opts.exact_abs_agg
        && (cb.abs_aggregate_diff - cb.signed_aggregate_diff.abs()).abs()
            > 1e-9 * (1.0 + cb.abs_aggregate_diff)
    {
        return Err(format!(
            "{name}.cohort_bias abs_aggregate_diff ({}) != |signed_aggregate_diff| ({})",
            cb.abs_aggregate_diff,
            cb.signed_aggregate_diff.abs()
        ));
    }
    if cb.abs_aggregate_diff
        > cb.max_abs_error * (nonzero as f64) + 1e-6 * (1.0 + cb.abs_aggregate_diff)
    {
        return Err(format!(
            "{name}.cohort_bias abs_aggregate_diff ({}) exceeds max_abs_error * nonzero_count",
            cb.abs_aggregate_diff
        ));
    }
    if cb.signed_aggregate_diff
        > cb.max_abs_error * (cb.positive_count as f64)
            + 1e-6 * (1.0 + cb.signed_aggregate_diff.abs())
    {
        return Err(format!(
            "{name}.cohort_bias signed_aggregate_diff ({}) exceeds max_abs_error * positive_count",
            cb.signed_aggregate_diff
        ));
    }
    if cb.signed_aggregate_diff
        < -(cb.max_abs_error * (cb.negative_count as f64))
            - 1e-6 * (1.0 + cb.signed_aggregate_diff.abs())
    {
        return Err(format!(
            "{name}.cohort_bias signed_aggregate_diff ({}) below -max_abs_error * negative_count",
            cb.signed_aggregate_diff
        ));
    }
    if !opts.is_single_scenario_bias
        && cb.percentiles_omitted
        && (cb.p50_abs_error != 0.0 || cb.p95_abs_error != 0.0 || cb.p99_abs_error != 0.0)
    {
        return Err(format!(
            "{name}.cohort_bias sets percentiles_omitted=true with non-zero percentiles"
        ));
    }
    if cb.signed_aggregate_rel_omitted && cb.signed_aggregate_rel != 0.0 {
        return Err(format!(
            "{name}.cohort_bias sets signed_aggregate_rel_omitted=true with non-zero signed_aggregate_rel"
        ));
    }
    if let Some(ref_sum) = cb.reference_abs_sum {
        if !ref_sum.is_finite() || ref_sum < 0.0 {
            return Err(format!(
                "{name}.cohort_bias.reference_abs_sum must be finite and non-negative"
            ));
        }
        if !cb.signed_aggregate_rel_omitted && cb.sample_size > 0 && ref_sum > 0.0 {
            let exp_rel = cb.abs_aggregate_diff / ref_sum;
            if (cb.signed_aggregate_rel - exp_rel).abs()
                > 1e-9 * (1.0 + exp_rel.max(cb.signed_aggregate_rel))
            {
                return Err(format!(
                    "{name}.cohort_bias signed_aggregate_rel ({}) != abs_aggregate_diff / reference_abs_sum ({exp_rel})",
                    cb.signed_aggregate_rel
                ));
            }
        }
    }
    if let Some(ref ws) = cb.worst_scenario {
        for (fname, val) in [
            ("max_abs_error", ws.max_abs_error),
            ("max_abs_aggregate_diff", ws.max_abs_aggregate_diff),
            (
                "sum_scenario_abs_aggregate_diff",
                ws.sum_scenario_abs_aggregate_diff,
            ),
        ] {
            if !val.is_finite() || val < 0.0 {
                return Err(format!(
                    "{name}.cohort_bias.worst_scenario.{fname} must be finite and non-negative"
                ));
            }
        }
        if (ws.max_abs_error - cb.max_abs_error).abs() > 1e-12 * (1.0 + cb.max_abs_error) {
            return Err(format!(
                "{name}.cohort_bias.worst_scenario.max_abs_error ({}) != cohort_bias.max_abs_error ({})",
                ws.max_abs_error, cb.max_abs_error
            ));
        }
        let slack = 1e-9 * (1.0 + ws.sum_scenario_abs_aggregate_diff);
        if ws.max_abs_aggregate_diff > ws.sum_scenario_abs_aggregate_diff + slack
            || cb.abs_aggregate_diff > ws.sum_scenario_abs_aggregate_diff + slack
        {
            return Err(format!(
                "{name}.cohort_bias.worst_scenario aggregate bounds violated (pooled={}, max_sc={}, sum_sc={})",
                cb.abs_aggregate_diff,
                ws.max_abs_aggregate_diff,
                ws.sum_scenario_abs_aggregate_diff
            ));
        }
        if ws.percentiles_omitted {
            if ws.p50_abs_error.is_some()
                || ws.p95_abs_error.is_some()
                || ws.p99_abs_error.is_some()
            {
                return Err(format!(
                    "{name}.cohort_bias.worst_scenario sets percentiles_omitted=true with present percentiles"
                ));
            }
        } else {
            let (Some(p50), Some(p95), Some(p99)) =
                (ws.p50_abs_error, ws.p95_abs_error, ws.p99_abs_error)
            else {
                return Err(format!(
                    "{name}.cohort_bias.worst_scenario omits percentile fields while percentiles_omitted=false"
                ));
            };
            if !p50.is_finite()
                || !p95.is_finite()
                || !p99.is_finite()
                || p50 < 0.0
                || p50 > p95
                || p95 > p99
                || p99 > ws.max_abs_error
            {
                return Err(format!(
                    "{name}.cohort_bias.worst_scenario percentiles violate 0 <= p50 <= p95 <= p99 <= max_abs_error"
                ));
            }
        }
    }
    if opts.is_single_scenario_bias {
        if cb.percentiles_omitted {
            if cb.p50_abs_error != 0.0 || cb.p95_abs_error != 0.0 || cb.p99_abs_error != 0.0 {
                return Err(format!(
                    "{name}.cohort_bias sets percentiles_omitted=true with non-zero percentiles"
                ));
            }
        } else {
            let n = cb.sample_size;
            for (label, pct, val) in [
                ("p50", 50.0, cb.p50_abs_error),
                ("p95", 95.0, cb.p95_abs_error),
                ("p99", 99.0, cb.p99_abs_error),
            ] {
                let k = (((pct / 100.0) * (n as f64)).ceil() as usize).clamp(1, n);
                if k <= cb.zero_count && val != 0.0 {
                    return Err(format!(
                        "{name}.cohort_bias {label}_abs_error ({val}) must be 0 when rank {k} <= zero_count ({})",
                        cb.zero_count
                    ));
                }
                if k > cb.zero_count && val <= 0.0 {
                    return Err(format!(
                        "{name}.cohort_bias {label}_abs_error ({val}) must be > 0 when rank {k} > zero_count ({})",
                        cb.zero_count
                    ));
                }
                if k == n && (val - cb.max_abs_error).abs() > 1e-12 * (1.0 + cb.max_abs_error) {
                    return Err(format!(
                        "{name}.cohort_bias {label}_abs_error ({val}) != max_abs_error ({})",
                        cb.max_abs_error
                    ));
                }
            }
            if cb.positive_count == 0 || cb.negative_count == 0 {
                let k50 = (((50.0 / 100.0) * (n as f64)).ceil() as usize).clamp(1, n);
                let lower_p50 = cb.max_abs_error + ((n - k50) as f64) * cb.p50_abs_error;
                if cb.abs_aggregate_diff + 1e-6 * (1.0 + lower_p50) < lower_p50 {
                    return Err(format!(
                        "{name}.cohort_bias same-sign abs_aggregate_diff ({}) < max_abs_error + (n-k50)*p50 ({lower_p50})",
                        cb.abs_aggregate_diff
                    ));
                }
            }
        }
    }
    if opts.check_mean_bias {
        let expected_mean = cb.signed_aggregate_diff / (cb.sample_size as f64);
        if (cb.mean_signed_bias - expected_mean).abs()
            > 1e-9 * (1.0 + expected_mean.abs().max(cb.mean_signed_bias.abs()))
        {
            return Err(format!(
                "{name}.cohort_bias mean_signed_bias ({}) != signed_aggregate_diff / sample_size ({expected_mean})",
                cb.mean_signed_bias
            ));
        }
    }
    if let Some(rule) = materiality
        && !cb.materiality_breached
    {
        if let Some(limit) = rule.max_signed_aggregate_diff
            && cb.abs_aggregate_diff > limit
        {
            return Err(format!(
                "{name}.cohort_bias abs_aggregate_diff ({}) exceeds policy max_signed_aggregate_diff ({limit}) while materiality_breached=false",
                cb.abs_aggregate_diff
            ));
        }
        if let Some(limit) = rule.max_signed_aggregate_rel {
            if cb.signed_aggregate_rel_omitted && cb.abs_aggregate_diff > 0.0 {
                return Err(format!(
                    "{name}.cohort_bias omits signed_aggregate_rel while max_signed_aggregate_rel ({limit}) is configured and materiality_breached=false"
                ));
            }
            if !cb.signed_aggregate_rel_omitted && cb.signed_aggregate_rel > limit {
                return Err(format!(
                    "{name}.cohort_bias signed_aggregate_rel ({}) exceeds policy max_signed_aggregate_rel ({limit}) while materiality_breached=false",
                    cb.signed_aggregate_rel
                ));
            }
        }
        if let Some(limit) = rule.max_mean_signed_bias
            && cb.mean_signed_bias.abs() > limit
        {
            return Err(format!(
                "{name}.cohort_bias |mean_signed_bias| ({}) exceeds policy max_mean_signed_bias ({limit}) while materiality_breached=false",
                cb.mean_signed_bias.abs()
            ));
        }
        if let Some(limit) = rule.max_directional_fraction {
            let nonzero = cb.positive_count + cb.negative_count;
            if nonzero > 0 && cb.sample_size >= 2 {
                let dominant = cb.positive_count.max(cb.negative_count) as f64 / nonzero as f64;
                if dominant > limit {
                    return Err(format!(
                        "{name}.cohort_bias directional_fraction ({dominant}) exceeds policy max_directional_fraction ({limit}) while materiality_breached=false"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn check_policy_hash(
    manifest_np: Option<&NumericalPolicy>,
    name: &str,
    got_hash: &str,
) -> Result<(), String> {
    if let Some(np) = manifest_np
        && got_hash != np.policy_hash
    {
        return Err(format!(
            "{name}.numerical_policy_hash '{got_hash}' != manifest numerical_policy.policy_hash '{}'",
            np.policy_hash
        ));
    }
    Ok(())
}

fn policy_materiality<'a>(
    manifest_np: Option<&'a NumericalPolicy>,
    metric_id: &str,
) -> Option<&'a MaterialityRule> {
    manifest_np?.metric(metric_id).ok()?.materiality.as_ref()
}

fn validate_exception_ledger<K: Ord + Copy, E: PartialEq>(
    name: &str,
    total_exception_count: usize,
    exceptions_truncated: bool,
    exception_counts_by_kind: &BTreeMap<K, usize>,
    exceptions: &[E],
    first_differing_event: Option<&E>,
    kind_of: fn(&E) -> K,
) -> Result<(), String> {
    let mut sum = 0usize;
    for &cnt in exception_counts_by_kind.values() {
        sum = sum
            .checked_add(cnt)
            .ok_or_else(|| format!("{name}.exception_counts_by_kind overflow"))?;
    }
    if sum != total_exception_count {
        return Err(format!(
            "{name}.exception_counts_by_kind sum ({sum}) != total_exception_count ({total_exception_count})"
        ));
    }
    if total_exception_count == 0 {
        if !exceptions.is_empty() || exceptions_truncated || first_differing_event.is_some() {
            return Err(format!(
                "{name} records zero total_exception_count but non-empty exception metadata"
            ));
        }
        return Ok(());
    }
    if exceptions.is_empty() || exceptions.len() > total_exception_count {
        return Err(format!(
            "{name} has inconsistent retained exceptions len ({}) for total ({total_exception_count})",
            exceptions.len()
        ));
    }
    if exceptions_truncated && total_exception_count <= exceptions.len() {
        return Err(format!(
            "{name} marks exceptions_truncated=true but total ({total_exception_count}) <= retained ({})",
            exceptions.len()
        ));
    }
    if !exceptions_truncated && exceptions.len() != total_exception_count {
        return Err(format!(
            "{name} is not truncated but retained {} != total {total_exception_count}",
            exceptions.len()
        ));
    }
    if first_differing_event != exceptions.first() {
        return Err(format!(
            "{name}.first_differing_event does not match exceptions.first()"
        ));
    }
    let mut recomputed: BTreeMap<K, usize> = BTreeMap::new();
    for e in exceptions {
        *recomputed.entry(kind_of(e)).or_insert(0) += 1;
    }
    for (&k, &retained_cnt) in &recomputed {
        let reported_cnt = exception_counts_by_kind.get(&k).copied().unwrap_or(0);
        if reported_cnt < retained_cnt {
            return Err(format!(
                "{name}.exception_counts_by_kind undercounts retained exceptions ({reported_cnt} < {retained_cnt})"
            ));
        }
    }
    if !exceptions_truncated {
        let filtered_orig: BTreeMap<K, usize> = exception_counts_by_kind
            .iter()
            .filter(|&(_, &c)| c > 0)
            .map(|(&k, &c)| (k, c))
            .collect();
        if recomputed != filtered_orig {
            return Err(format!(
                "{name}.exception_counts_by_kind does not match retained exceptions"
            ));
        }
    }
    Ok(())
}

fn check_scope_exception_sum(
    name: &str,
    scope_counts: impl Iterator<Item = usize>,
    total_exception_count: usize,
) -> Result<(), String> {
    let mut sum = 0usize;
    for c in scope_counts {
        sum = sum
            .checked_add(c)
            .ok_or_else(|| format!("{name} scope exception_count overflow"))?;
    }
    if sum > total_exception_count {
        return Err(format!(
            "{name} scope exception_count sum ({sum}) > total_exception_count ({total_exception_count})"
        ));
    }
    Ok(())
}

fn check_reconciliation_triples(
    name: &str,
    evals: &BTreeMap<&str, &ControlEvaluationRecord>,
    ids: [&str; 3],
    reported: [bool; 3],
    expected: [bool; 3],
) -> Result<(), String> {
    if reported != expected {
        return Err(format!(
            "{name} pass flags {reported:?} contradict backing evidence {expected:?}"
        ));
    }
    for (cid, ok) in ids.into_iter().zip(reported) {
        check_bool(evals, name, cid, ok)?;
    }
    Ok(())
}

macro_rules! check_triple_report {
    ($map:expr, $evals:expr, $field:literal, $ty:ty, [$c1:literal, $c2:literal, $c3:literal], [$f1:ident, $f2:ident, $f3:ident]) => {
        if let Some(r) = parse_opt::<$ty>($map, $field)? {
            for (cid, ok) in [($c1, r.$f1), ($c2, r.$f2), ($c3, r.$f3)] {
                check_bool($evals, $field, cid, ok)?;
            }
        } else if [$c1, $c2, $c3]
            .into_iter()
            .any(|cid| is_evaluated($evals, cid))
        {
            return Err(format!(
                "{} is missing while control_report evaluates {}/{}/{}",
                $field, $c1, $c2, $c3
            ));
        }
    };
}

/// Strictly verify a serialized `RunManifest` JSON payload against `expected_run_id`.
pub fn verify_manifest_assurance(raw: &str, expected_run_id: &str) -> ManifestAssuranceVerdict {
    verify_manifest_assurance_inner(raw, expected_run_id)
        .unwrap_or_else(ManifestAssuranceVerdict::fail)
}

fn verify_manifest_assurance_inner(
    raw: &str,
    expected_run_id: &str,
) -> Result<ManifestAssuranceVerdict, String> {
    let expected_uuid = Uuid::parse_str(expected_run_id)
        .map_err(|_| format!("expected_run_id '{expected_run_id}' is not a valid UUID"))?;
    let expected_norm = expected_uuid.to_string();

    StrictJsonScanner::scan(raw)?;
    let root_val = serde_json::from_str::<Value>(raw).map_err(|e| format!("parse JSON: {e}"))?;
    let Value::Object(ref map) = root_val else {
        return Err("manifest JSON root must be an object".to_string());
    };
    for &f in ASSURANCE_ROOT_FIELDS {
        if map.get(f).is_some_and(Value::is_null) {
            return Err(format!("assurance field '{f}' must not be null"));
        }
    }
    validate_strict_objects(map)?;
    RunManifest::deserialize(StrictValueDeserializer(&root_val))
        .map_err(|e| format!("strict RunManifest validation failed: {e}"))?;

    let run_id: String = parse_req(map, "run_id")?;
    let parsed_id = Uuid::parse_str(&run_id)
        .map_err(|_| format!("manifest.run_id '{run_id}' is not a UUID"))?;
    if parsed_id != expected_uuid || !run_id.eq_ignore_ascii_case(&expected_norm) {
        return Err(format!(
            "manifest.run_id '{run_id}' does not match expected_run_id '{expected_run_id}'"
        ));
    }

    let status: String = parse_req(map, "status")?;
    if !matches!(status.as_str(), "completed" | "failed") {
        return Err(format!(
            "manifest.status '{status}' must be 'completed' or 'failed'"
        ));
    }
    let total_policies: usize = parse_req(map, "total_policies")?;
    let successful_policies: usize = parse_req(map, "successful_policies")?;
    let failed_policies: usize = parse_req(map, "failed_policies")?;
    let total_transactions: usize = parse_req(map, "total_transactions")?;
    let blocks_processed: usize = parse_req(map, "blocks_processed")?;
    if successful_policies.checked_add(failed_policies) != Some(total_policies) {
        return Err(format!(
            "successful ({successful_policies}) + failed ({failed_policies}) != total ({total_policies})"
        ));
    }

    let result_quality: ResultQuality = parse_req(map, "result_quality")?;
    let publication_status: PublicationStatus = parse_req(map, "publication_status")?;
    if status == "failed" && publication_status.allows_production_release() {
        return Err(format!(
            "manifest.status 'failed' cannot have publication_status '{publication_status}'"
        ));
    }
    if result_quality.is_complete() && failed_policies > 0 {
        return Err(format!(
            "result_quality '{result_quality}' cannot have failed_policies={failed_policies} > 0"
        ));
    }

    let control_report: ControlEvaluationReport = parse_req(map, "control_report")?;
    let threshold_breaches: Vec<ThresholdBreach> =
        parse_opt(map, "threshold_breaches")?.unwrap_or_default();
    for tb in &threshold_breaches {
        if tb.category.trim().is_empty() || !tb.rate.is_finite() || !tb.threshold.is_finite() {
            return Err(
                "threshold_breaches entry has blank category or non-finite rate/threshold"
                    .to_string(),
            );
        }
    }
    let _: BTreeMap<String, usize> = parse_opt(map, "degradation_counts")?.unwrap_or_default();
    let has_reinsurance = map.contains_key("reinsurance");
    if has_reinsurance {
        let _: ReinsuranceManifestProvenance = parse_req(map, "reinsurance")?;
    }
    if map.contains_key("decrement_mode") {
        let _: DecrementMode = parse_req(map, "decrement_mode")?;
    }

    let diagnostic_rollup: Option<DiagnosticRollup> = parse_opt(map, "diagnostic_rollup")?;
    let policy_coverage: Option<PolicyCoverageSummary> = parse_opt(map, "policy_coverage")?;
    let scenario_coverage: Option<CoverageSummary<u32>> = parse_opt(map, "scenario_coverage")?;
    let research_exception: Option<ResearchExceptionConfig> = parse_opt(map, "research_exception")?;
    let completeness_disclosure: Option<DistributionCompletenessDisclosure> =
        parse_opt(map, "completeness_disclosure")?;

    control_report.validate_internal()?;
    control_report.validate_against_catalog(&ControlCatalog::current())?;
    let evals: BTreeMap<&str, &ControlEvaluationRecord> = control_report
        .evaluations
        .iter()
        .map(|ev| (ev.control_id.as_str(), ev))
        .collect();

    let has_standalone_report = STANDALONE_REPORT_FIELDS
        .iter()
        .any(|f| map.contains_key(*f));
    let is_projection_manifest = policy_coverage.is_some()
        || scenario_coverage.is_some()
        || diagnostic_rollup.is_some()
        || total_policies > 0
        || !has_standalone_report;

    if is_projection_manifest {
        for &cid in ALWAYS_APPLICABLE_PROJECTION_CONTROLS {
            forbid_not_applicable(&evals, cid, "applicable on projection manifests")?;
        }
        if total_policies > 0 {
            forbid_not_applicable(&evals, "VAL-01", "total_policies > 0")?;
        }
        let has_non_empty_obj = |k: &str| {
            map.get(k)
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty())
        };
        let rcv_has_units = map
            .get("reserve_coverage_verification")
            .and_then(|v| v.as_object())
            .is_some_and(|m| {
                m.get("expected_units_checked")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    > 0
                    || m.get("produced_observations_checked")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        > 0
            });
        if map.contains_key("valuation_verification")
            || (total_policies > 0
                && (has_non_empty_obj("aggregate_stochastic_reserve")
                    || has_non_empty_obj("scenario_based_reserves")
                    || rcv_has_units))
        {
            forbid_not_applicable(&evals, "VAL-02", "reserve valuation evidence present")?;
            forbid_not_applicable(&evals, "VAL-03", "reserve valuation evidence present")?;
        }
    }

    // Require backing evidence whenever core gate controls are evaluated.
    if is_evaluated(&evals, "QLT-01") && (policy_coverage.is_none() || scenario_coverage.is_none())
    {
        return Err(
            "policy_coverage and scenario_coverage are required when QLT-01 is evaluated"
                .to_string(),
        );
    }
    if is_evaluated(&evals, "QLT-02") && diagnostic_rollup.is_none() {
        return Err("diagnostic_rollup is required when QLT-02 is evaluated".to_string());
    }
    if is_evaluated(&evals, "QLT-03") && scenario_coverage.is_none() {
        return Err("scenario_coverage is required when QLT-03 is evaluated".to_string());
    }

    if let Some(ref dr) = diagnostic_rollup {
        dr.validate_terminal()?;
    }
    if let Some(ref pc) = policy_coverage {
        pc.validate_terminal()?;
        if pc.run.expected_count > 0 && (blocks_processed == 0 || pc.by_block.is_empty()) {
            return Err(
                "policy_coverage.by_block and blocks_processed must be non-empty when policies > 0"
                    .to_string(),
            );
        }
        if pc.run.expected_count == 0 && blocks_processed > 0 {
            return Err(
                "blocks_processed must be 0 when policy_coverage.run.expected_count == 0"
                    .to_string(),
            );
        }
    }
    if let Some(ref sc) = scenario_coverage {
        sc.validate_terminal("scenario_coverage")?;
    }

    if let (Some(pc), Some(sc)) = (&policy_coverage, &scenario_coverage) {
        if pc.run.expected_count.checked_mul(sc.expected_count) != Some(total_policies) {
            return Err(format!(
                "total_policies ({total_policies}) != policy_coverage ({}) * scenario_coverage ({})",
                pc.run.expected_count, sc.expected_count
            ));
        }
        if !pc.by_block.is_empty()
            && pc.by_block.len().checked_mul(sc.expected_count) != Some(blocks_processed)
        {
            return Err(format!(
                "blocks_processed ({blocks_processed}) != by_block ({}) * scenario_coverage ({})",
                pc.by_block.len(),
                sc.expected_count
            ));
        }
    }

    let policy_ok = policy_coverage.as_ref().map(|pc| {
        pc.run.is_exact_bijection()
            && pc
                .by_block
                .values()
                .all(CoverageSummary::is_exact_bijection)
    });
    let scenario_ok = scenario_coverage
        .as_ref()
        .map(CoverageSummary::is_exact_bijection);
    if let (Some(pok), Some(sok)) = (policy_ok, scenario_ok) {
        check_bool(
            &evals,
            "policy_coverage/scenario_coverage",
            "QLT-01",
            pok && sok,
        )?;
    }

    if let Some(ref dr) = diagnostic_rollup {
        check_bool(
            &evals,
            "diagnostic_rollup/threshold_breaches",
            "QLT-02",
            !dr.has_errors() && threshold_breaches.is_empty(),
        )?;
        if let Some(qlt02w) = evals.get("QLT-02W") {
            match (&qlt02w.outcome, dr.has_warnings()) {
                (ControlOutcome::Warning { .. }, true) | (ControlOutcome::Passed, false) => {}
                _ => {
                    return Err(format!(
                        "QLT-02W outcome {:?} contradicts diagnostic_rollup warnings={}",
                        qlt02w.outcome,
                        dr.has_warnings()
                    ));
                }
            }
        }
        if let (Some(pok), Some(sok)) = (policy_ok, scenario_ok) {
            let derived = dr.derive_result_quality(
                threshold_breaches.len(),
                pok && sok && completeness_disclosure.is_none(),
            );
            if result_quality != ResultQuality::Failed && result_quality != derived {
                return Err(format!(
                    "result_quality '{result_quality}' contradicts derived '{derived}'"
                ));
            }
        }
    }

    if let Some(ref exc) = research_exception {
        exc.validate()?;
    }
    if let Some(ref cd) = completeness_disclosure {
        cd.research_exception.validate()?;
        if !cd.research_exception.allow_incomplete_distributions
            || research_exception.as_ref() != Some(&cd.research_exception)
        {
            return Err(
                "completeness_disclosure.research_exception missing, disabled, or mismatched"
                    .to_string(),
            );
        }
        let omitted_unique: BTreeSet<u32> = cd.omitted_scenario_ids.iter().copied().collect();
        if cd.included_scenarios == 0
            || cd.included_scenarios >= cd.expected_scenarios
            || omitted_unique.len() != cd.omitted_scenario_ids.len()
            || cd
                .included_scenarios
                .checked_add(cd.omitted_scenario_ids.len())
                != Some(cd.expected_scenarios)
            || scenario_coverage
                .as_ref()
                .is_some_and(|sc| cd.expected_scenarios != sc.expected_count)
            || !cd.effective_uniform_weight.is_finite()
            || (cd.effective_uniform_weight - (1.0 / cd.included_scenarios as f64)).abs() > 1e-9
        {
            return Err(
                "completeness_disclosure counts, omitted IDs, or weight are inconsistent"
                    .to_string(),
            );
        }
    }

    if let Some(ref sc) = scenario_coverage
        && let Some(sok) = scenario_ok
        && let Some(qlt03) = evals.get("QLT-03")
    {
        if sc.expected_count > 1 {
            forbid_not_applicable(&evals, "QLT-03", "multi-scenario run")?;
        }
        if !matches!(qlt03.outcome, ControlOutcome::NotApplicable { .. }) {
            let has_scenario_errors = failed_policies > 0
                || diagnostic_rollup
                    .as_ref()
                    .is_some_and(DiagnosticRollup::has_errors);
            let expected_ok = sok && completeness_disclosure.is_none() && !has_scenario_errors;
            match (&qlt03.outcome, expected_ok) {
                (ControlOutcome::Passed, true) | (ControlOutcome::Failed { .. }, false) => {}
                _ => {
                    return Err(format!(
                        "QLT-03 outcome {:?} contradicts scenario completeness={expected_ok}",
                        qlt03.outcome
                    ));
                }
            }
        }
    }

    let expected_pub =
        derive_publication_status(result_quality, &control_report, research_exception.as_ref());
    if publication_status != expected_pub {
        return Err(format!(
            "publication_status '{publication_status}' contradicts derived '{expected_pub}'"
        ));
    }

    let ctl03 = evals
        .get("CTL-03")
        .ok_or_else(|| "control_report missing required control 'CTL-03'".to_string())?;
    let other_failed: Vec<&str> = control_report
        .evaluations
        .iter()
        .filter(|ev| {
            ev.control_id != "CTL-03"
                && ev.severity == ControlSeverity::Required
                && matches!(ev.outcome, ControlOutcome::Failed { .. })
        })
        .map(|ev| ev.control_id.as_str())
        .collect();
    let should_pass = other_failed.is_empty()
        || research_exception.as_ref().is_some_and(|e| {
            e.validate().is_ok() && other_failed.iter().all(|c| e.covers_control(c))
        });
    match (&ctl03.outcome, should_pass) {
        (ControlOutcome::Passed, true) | (ControlOutcome::Failed { .. }, false) => {}
        _ => {
            return Err(format!(
                "CTL-03 outcome {:?} contradicts should_pass={should_pass} (uncovered={other_failed:?})",
                ctl03.outcome
            ));
        }
    }

    if has_reinsurance
        && ["REI-01", "REI-02", "REI-03"].into_iter().any(|c| {
            matches!(
                evals.get(c).map(|e| &e.outcome),
                Some(ControlOutcome::NotApplicable { .. })
            )
        })
    {
        return Err(
            "reinsurance provenance present while REI-01..03 is not_applicable".to_string(),
        );
    }

    if let Some(disp) = parse_opt::<AssumptionDispositionReport>(map, "assumption_dispositions")? {
        for (cid, ok) in [
            ("ASM-01", disp.verify_single_dispositions().is_ok()),
            (
                "ASM-02",
                disp.coverage_gaps().is_empty()
                    && disp.reconciled_post_march
                    && disp.runtime_substitutions.is_empty(),
            ),
            ("ASM-03", disp.unsupported_records().is_empty()),
        ] {
            check_bool(&evals, "assumption_dispositions", cid, ok)?;
        }
    } else if ["ASM-01", "ASM-02", "ASM-03"]
        .into_iter()
        .any(|c| is_evaluated(&evals, c))
    {
        return Err("assumption_dispositions missing while ASM-01..03 is evaluated".to_string());
    }

    let mut all_resolved_bases: BTreeSet<String> = BTreeSet::new();
    let mut resolved_bases_by_product: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(rules) = parse_opt::<BTreeMap<String, BTreeMap<String, ResolvedValuationRule>>>(
        map,
        "resolved_valuation_rules",
    )? {
        if total_policies > 0 {
            let mut rule_count = 0usize;
            let mut ok = !rules.is_empty();
            for (product_key, by_basis) in &rules {
                if product_key.trim().is_empty() || by_basis.is_empty() {
                    ok = false;
                    break;
                }
                for (basis_key, r) in by_basis {
                    rule_count += 1;
                    all_resolved_bases.insert(basis_key.clone());
                    resolved_bases_by_product
                        .entry(product_key.clone())
                        .or_default()
                        .insert(basis_key.clone());
                    resolved_bases_by_product
                        .entry(r.product_id.clone())
                        .or_default()
                        .insert(basis_key.clone());
                    if basis_key.trim().is_empty()
                        || r.rule_id.trim().is_empty()
                        || r.method.trim().is_empty()
                        || r.edition.trim().is_empty()
                        || r.assumption_set.trim().is_empty()
                        || r.policy_count == 0
                    {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    break;
                }
            }
            check_bool(
                &evals,
                "resolved_valuation_rules",
                "VAL-01",
                ok && rule_count > 0,
            )?;
        }
    } else if total_policies > 0
        && matches!(
            evals.get("VAL-01").map(|e| &e.outcome),
            Some(ControlOutcome::Passed)
        )
    {
        return Err("resolved_valuation_rules missing while VAL-01=passed".to_string());
    }

    if let Some(vv) = parse_opt::<ValuationVerificationReport>(map, "valuation_verification")? {
        let val02_ok = vv.violations.iter().all(|s| s.starts_with("VAL-03"));
        let has_audit = !vv.cross_form_checks.is_empty()
            || !vv.tail_audits.is_empty()
            || !vv.inapplicable_comparisons.is_empty();
        check_bool(&evals, "valuation_verification", "VAL-02", val02_ok)?;
        check_bool(
            &evals,
            "valuation_verification",
            "VAL-03",
            vv.violations.iter().all(|s| !s.starts_with("VAL-03")) && has_audit,
        )?;
    } else if is_evaluated(&evals, "VAL-02") || is_evaluated(&evals, "VAL-03") {
        return Err("valuation_verification missing while VAL-02..03 is evaluated".to_string());
    }

    let manifest_np = parse_opt::<NumericalPolicy>(map, "numerical_policy")?;
    if let Some(ref np) = manifest_np {
        check_bool(
            &evals,
            "numerical_policy",
            "NUM-01",
            np.verify_hash().is_ok() && np.relaxed_metrics.is_empty(),
        )?;
    } else if is_evaluated(&evals, "NUM-01") {
        return Err("numerical_policy missing while NUM-01 is evaluated".to_string());
    }
    let is_single_scenario = scenario_coverage
        .as_ref()
        .is_some_and(|sc| sc.expected_count == 1);

    if let Some(nv) = parse_opt::<NumericalVerificationReport>(map, "numerical_verification")? {
        if let Some(ref np) = manifest_np
            && (nv.policy_hash != np.policy_hash || nv.policy_version != np.policy_version)
        {
            return Err(
                "numerical_verification policy_hash/policy_version != manifest numerical_policy"
                    .to_string(),
            );
        }
        for s in &nv.series_reports {
            if let Some(ref np) = manifest_np
                && (s.policy_hash != np.policy_hash || s.policy_version != np.policy_version)
            {
                return Err(format!(
                    "numerical_verification.series_reports[{}] policy_hash/policy_version != manifest numerical_policy",
                    s.metric_id
                ));
            }
            let mat = if let Some(ref np) = manifest_np {
                np.metric(&s.metric_id)
                    .map_err(|_| {
                        format!(
                            "numerical_verification.series_reports references unknown metric_id '{}'",
                            s.metric_id
                        )
                    })?
                    .materiality
                    .as_ref()
            } else {
                None
            };
            let opts = BiasCheckOpts {
                check_mean_bias: true,
                exact_abs_agg: true,
                is_single_scenario_bias: true,
            };
            validate_cohort_bias(
                &s.portfolio_summary,
                &format!(
                    "numerical_verification.series_reports[{}].portfolio",
                    s.metric_id
                ),
                Some(s.individual_failures),
                opts,
                mat,
            )?;
            for (cid, cb) in &s.cohort_summaries {
                validate_cohort_bias(
                    cb,
                    &format!(
                        "numerical_verification.series_reports[{}].cohort[{cid}]",
                        s.metric_id
                    ),
                    Some(s.individual_failures),
                    opts,
                    mat,
                )?;
            }
            let expected_passed = s.missing_ids.is_empty()
                && s.unexpected_ids.is_empty()
                && s.nonfinite_ids.is_empty()
                && s.individual_failures == 0
                && !s.portfolio_summary.materiality_breached
                && s.cohort_summaries.values().all(|c| !c.materiality_breached);
            if s.passed != expected_passed {
                return Err(format!(
                    "numerical_verification.series_reports[{}].passed ({}) contradicts backing evidence ({expected_passed})",
                    s.metric_id, s.passed
                ));
            }
        }
        let num02_ok = nv.violations.iter().all(|v| v.starts_with("NUM-03"))
            && nv.nonfinite_values_detected == 0
            && nv.series_reports.iter().all(|s| {
                s.missing_ids.is_empty()
                    && s.unexpected_ids.is_empty()
                    && s.nonfinite_ids.is_empty()
                    && s.individual_failures == 0
            })
            && nv
                .draw_reports
                .iter()
                .all(|d| matches!(d.outcome, StatisticalEquivalenceOutcome::Equivalent));
        let num03_ok = nv.violations.iter().all(|v| !v.starts_with("NUM-03"))
            && nv.series_reports.iter().all(|s| {
                !s.portfolio_summary.materiality_breached
                    && s.cohort_summaries.values().all(|c| !c.materiality_breached)
            });
        check_bool(&evals, "numerical_verification", "NUM-02", num02_ok)?;
        check_bool(&evals, "numerical_verification", "NUM-03", num03_ok)?;
    } else if is_evaluated(&evals, "NUM-02") || is_evaluated(&evals, "NUM-03") {
        return Err("numerical_verification missing while NUM-02..03 is evaluated".to_string());
    }

    if let Some(eq) = parse_opt::<ExecutionEquivalenceReport>(map, "execution_equivalence")? {
        validate_cohort_bias(
            &eq.cohort_bias,
            "execution_equivalence",
            None,
            BiasCheckOpts {
                check_mean_bias: true,
                exact_abs_agg: true,
                is_single_scenario_bias: true,
            },
            None,
        )?;
        let exp1 = eq.integrity_errors.is_empty() && !eq.comparisons.is_empty();
        let exp2 =
            !eq.comparisons.is_empty() && eq.comparisons.iter().all(|c| c.coverage.exact_bijection);
        let exp3 = exp1
            && exp2
            && eq
                .comparisons
                .iter()
                .all(|c| c.passed && !c.fallback_refused)
            && !eq.cohort_bias.materiality_breached;
        check_reconciliation_triples(
            "execution_equivalence",
            &evals,
            ["EQV-01", "EQV-02", "EQV-03"],
            [eq.eqv01_passed, eq.eqv02_passed, eq.eqv03_passed],
            [exp1, exp2, exp3],
        )?;
    } else {
        if is_evaluated(&evals, "EQV-01") || is_evaluated(&evals, "EQV-03") {
            return Err(
                "execution_equivalence missing while EQV-01/EQV-03 is evaluated".to_string(),
            );
        }
        if let Some(ref sc) = scenario_coverage
            && let Some(sok) = scenario_ok
            && let Some(eqv02) = evals.get("EQV-02")
        {
            if sc.expected_count > 1 {
                forbid_not_applicable(&evals, "EQV-02", "multi-scenario run")?;
            }
            if !matches!(eqv02.outcome, ControlOutcome::NotApplicable { .. }) {
                match (&eqv02.outcome, sok) {
                    (ControlOutcome::Passed, true) | (ControlOutcome::Failed { .. }, false) => {}
                    _ => {
                        return Err(format!(
                            "EQV-02 outcome {:?} contradicts scenario_coverage={sok}",
                            eqv02.outcome
                        ));
                    }
                }
            }
        } else if is_evaluated(&evals, "EQV-02") {
            return Err(
                "scenario_coverage or execution_equivalence required when EQV-02 is evaluated"
                    .to_string(),
            );
        }
    }

    let completed_policies = policy_coverage
        .as_ref()
        .map_or(0, |pc| pc.run.completed_unique_count);
    let mut pop_policy_month_count: Option<usize> = None;
    let mut pop_block_pms: Option<BTreeMap<(usize, String), usize>> = None;
    let mut pop_max_month_by_block: Option<BTreeMap<(usize, String), u32>> = None;
    let mut pop_max_month_by_scen: BTreeMap<usize, u32> = BTreeMap::new();
    if let Some(r) = parse_opt::<PopulationVerificationReport>(map, "population_verification")? {
        pop_policy_month_count = Some(r.portfolio.policy_month_count);
        let pop_evaluated = ["POP-01", "POP-02", "POP-03"]
            .into_iter()
            .any(|cid| is_evaluated(&evals, cid));
        if completed_policies > 0 && pop_evaluated && r.portfolio.policy_month_count == 0 {
            return Err(format!(
                "population_verification.portfolio.policy_month_count is 0 while policy_coverage.run.completed_unique_count ({completed_policies}) > 0"
            ));
        }
        check_policy_hash(
            manifest_np.as_ref(),
            "population_verification",
            &r.numerical_policy_hash,
        )?;
        let pop_bias_exc = r
            .exception_counts_by_kind
            .get(&PopulationExceptionKind::UnbalancedConservation)
            .copied()
            .unwrap_or(0);
        let pop_mat = manifest_np.as_ref().and_then(|np| {
            np.metric(super::population::INFORCE_EXPOSURE_METRIC_ID)
                .ok()?
                .materiality
                .as_ref()
        });
        validate_cohort_bias(
            &r.cohort_bias,
            "population_verification",
            Some(pop_bias_exc),
            BiasCheckOpts {
                check_mean_bias: true,
                exact_abs_agg: true,
                is_single_scenario_bias: is_single_scenario,
            },
            pop_mat,
        )?;
        if pop_bias_exc > 0 && r.pop01_passed {
            return Err(
                "population_verification records unbalanced_conservation while pop01_passed=true"
                    .to_string(),
            );
        }
        let pop_skips = [
            PopulationExceptionKind::NonFiniteValue,
            PopulationExceptionKind::NegativeExposure,
            PopulationExceptionKind::OutOfBoundsProbability,
        ]
        .into_iter()
        .map(|k| r.exception_counts_by_kind.get(&k).copied().unwrap_or(0))
        .sum::<usize>();
        if r.cohort_bias.sample_size > r.portfolio.policy_month_count
            || r.cohort_bias.sample_size.saturating_add(pop_skips) < r.portfolio.policy_month_count
        {
            return Err(format!(
                "population_verification.cohort_bias.sample_size ({}) inconsistent with portfolio.policy_month_count ({}) and skips ({pop_skips})",
                r.cohort_bias.sample_size, r.portfolio.policy_month_count
            ));
        }
        if pop_skips == 0 && r.portfolio.policy_month_count > 0 {
            if !r.portfolio.expected_eom_sum.is_finite()
                || !r.portfolio.observed_eom_sum.is_finite()
            {
                return Err(
                    "population_verification.portfolio expected/observed sums must be finite"
                        .to_string(),
                );
            }
            let diff = r.portfolio.observed_eom_sum - r.portfolio.expected_eom_sum;
            let tol = 1e-6
                * (1.0 + r.portfolio.expected_eom_sum.abs() + r.portfolio.observed_eom_sum.abs());
            if (diff - r.cohort_bias.signed_aggregate_diff).abs() > tol {
                return Err(format!(
                    "population_verification.portfolio (observed - expected) ({diff}) != cohort_bias.signed_aggregate_diff ({})",
                    r.cohort_bias.signed_aggregate_diff
                ));
            }
        }
        for (sname, expected_kind, scopes) in [
            ("scenarios", PopulationScopeKind::Scenario, &r.scenarios),
            ("blocks", PopulationScopeKind::Block, &r.blocks),
            (
                "block_months",
                PopulationScopeKind::BlockMonth,
                &r.block_months,
            ),
        ] {
            if !scopes.is_empty() {
                let mut total = 0usize;
                let mut seen_ids = BTreeSet::new();
                for s in scopes {
                    if s.scope_kind != expected_kind {
                        return Err(format!(
                            "population_verification.{sname} contains invalid scope_kind for '{}'",
                            s.scope_id
                        ));
                    }
                    if !seen_ids.insert(s.scope_id.as_str()) {
                        return Err(format!(
                            "population_verification.{sname} contains duplicate scope_id '{}'",
                            s.scope_id
                        ));
                    }
                    total = total.checked_add(s.policy_month_count).ok_or_else(|| {
                        format!("population_verification.{sname} policy_month_count overflow")
                    })?;
                }
                if total != r.portfolio.policy_month_count {
                    return Err(format!(
                        "population_verification.{sname} policy_month_count sum ({total}) != portfolio.policy_month_count ({})",
                        r.portfolio.policy_month_count
                    ));
                }
            }
        }
        if completed_policies > 0 && pop_evaluated && r.scenarios.is_empty() {
            return Err(format!(
                "population_verification.scenarios is empty while policy_coverage.run.completed_unique_count ({completed_policies}) > 0"
            ));
        }
        if completed_policies > 0 && pop_evaluated && r.blocks.is_empty() {
            return Err(format!(
                "population_verification.blocks is empty while policy_coverage.run.completed_unique_count ({completed_policies}) > 0"
            ));
        }
        if completed_policies > 0 && pop_evaluated && r.block_months.is_empty() {
            return Err(format!(
                "population_verification.block_months is empty while policy_coverage.run.completed_unique_count ({completed_policies}) > 0"
            ));
        }
        let mut pop_scenarios: BTreeMap<usize, usize> = BTreeMap::new();
        if !r.scenarios.is_empty() {
            let is_single_source = map
                .get("replay_provenance")
                .and_then(|v| v.get("nested_dependencies"))
                .and_then(|v| v.get("outer_source_kind"))
                .and_then(Value::as_str)
                == Some("single");
            for s in &r.scenarios {
                let scen = s.scope_id.parse::<usize>().ok().filter(|id| s.scope_id == id.to_string()).ok_or_else(|| {
                    format!(
                        "population_verification.scenarios scope_id '{}' must be a canonical non-negative integer",
                        s.scope_id
                    )
                })?;
                if is_single_source && scen != 0 {
                    return Err(format!(
                        "population_verification.scenarios contains non-zero scenario_id {scen} for single deterministic run"
                    ));
                }
                if let Some(ref cd) = completeness_disclosure
                    && u32::try_from(scen).is_ok_and(|id| cd.omitted_scenario_ids.contains(&id))
                {
                    return Err(format!(
                        "population_verification.scenarios includes omitted scenario_id {scen}"
                    ));
                }
                pop_scenarios.insert(scen, s.policy_month_count);
            }
            if let Some(ref sc) = scenario_coverage
                && completed_policies > 0
                && pop_evaluated
            {
                if r.scenarios.len() > sc.completed_unique_count {
                    return Err(format!(
                        "population_verification.scenarios length ({}) > scenario_coverage.completed_unique_count ({})",
                        r.scenarios.len(),
                        sc.completed_unique_count
                    ));
                }
                if sc.is_exact_bijection() && r.scenarios.len() != sc.completed_unique_count {
                    return Err(format!(
                        "population_verification.scenarios length ({}) != scenario_coverage.completed_unique_count ({})",
                        r.scenarios.len(),
                        sc.completed_unique_count
                    ));
                }
            }
        }
        if !r.blocks.is_empty() {
            let mut blk_map: BTreeMap<(usize, String), usize> = BTreeMap::new();
            let mut blocks_by_scen: BTreeMap<usize, usize> = BTreeMap::new();
            let mut pop_block_ids = BTreeSet::new();
            for s in &r.blocks {
                let (scen_s, bid) = s.scope_id.split_once(':').ok_or_else(|| {
                    format!(
                        "population_verification.blocks scope_id '{}' must be '<scenario_id>:<block_id>'",
                        s.scope_id
                    )
                })?;
                let scen = scen_s
                    .parse::<usize>()
                    .ok()
                    .filter(|id| scen_s == id.to_string())
                    .ok_or_else(|| {
                        format!(
                            "population_verification.blocks scope_id '{}' must be '<scenario_id>:<block_id>'",
                            s.scope_id
                        )
                    })?;
                if bid.is_empty() {
                    return Err(format!(
                        "population_verification.blocks scope_id '{}' must be '<scenario_id>:<block_id>'",
                        s.scope_id
                    ));
                }
                if let Some(ref pc) = policy_coverage
                    && !pc.by_block.is_empty()
                    && !pc.by_block.contains_key(bid)
                {
                    return Err(format!(
                        "population_verification.blocks references unknown block_id '{bid}' not in policy_coverage.by_block"
                    ));
                }
                pop_block_ids.insert(bid);
                let entry = blocks_by_scen.entry(scen).or_insert(0);
                *entry = entry.checked_add(s.policy_month_count).ok_or_else(|| {
                    "population_verification.blocks per-scenario policy_month_count overflow"
                        .to_string()
                })?;
                blk_map.insert((scen, bid.to_string()), s.policy_month_count);
            }
            if completed_policies > 0
                && pop_evaluated
                && let Some(ref pc) = policy_coverage
            {
                for (bid, cov) in &pc.by_block {
                    if cov.completed_unique_count > 0 && !pop_block_ids.contains(bid.as_str()) {
                        return Err(format!(
                            "population_verification.blocks missing covered block_id '{bid}'"
                        ));
                    }
                }
            }
            if !pop_scenarios.is_empty() && blocks_by_scen != pop_scenarios {
                return Err(
                    "population_verification.blocks per-scenario policy_month_count map does not match population_verification.scenarios"
                        .to_string(),
                );
            }
            pop_block_pms = Some(blk_map);
        }
        if !r.block_months.is_empty() {
            let pop_dup_pm = r
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::DuplicatePolicyMonth)
                .copied()
                .unwrap_or(0);
            let pop_missing_interior = r
                .exception_counts_by_kind
                .get(&PopulationExceptionKind::MissingInteriorMonth)
                .copied()
                .unwrap_or(0);
            let mut bm_by_block: BTreeMap<(usize, String), usize> = BTreeMap::new();
            let mut bm_months: BTreeMap<(usize, String), BTreeMap<u32, (usize, bool)>> =
                BTreeMap::new();
            for s in &r.block_months {
                let (scen_s, rest) = s.scope_id.split_once(':').ok_or_else(|| {
                    format!(
                        "population_verification.block_months scope_id '{}' must be '<scenario_id>:<block_id>:<month>'",
                        s.scope_id
                    )
                })?;
                let (bid, month_s) = rest.rsplit_once(':').ok_or_else(|| {
                    format!(
                        "population_verification.block_months scope_id '{}' must be '<scenario_id>:<block_id>:<month>'",
                        s.scope_id
                    )
                })?;
                let scen = scen_s
                    .parse::<usize>()
                    .ok()
                    .filter(|id| scen_s == id.to_string())
                    .ok_or_else(|| {
                        format!(
                            "population_verification.block_months scope_id '{}' must be '<scenario_id>:<block_id>:<month>'",
                            s.scope_id
                        )
                    })?;
                let month = month_s
                    .parse::<u32>()
                    .ok()
                    .filter(|m| month_s == m.to_string())
                    .ok_or_else(|| {
                        format!(
                            "population_verification.block_months scope_id '{}' must be '<scenario_id>:<block_id>:<month>'",
                            s.scope_id
                        )
                    })?;
                if bid.is_empty() {
                    return Err(format!(
                        "population_verification.block_months scope_id '{}' must be '<scenario_id>:<block_id>:<month>'",
                        s.scope_id
                    ));
                }
                if month == 0 {
                    return Err(format!(
                        "population_verification.block_months contains inception month 0 for '{}'",
                        s.scope_id
                    ));
                }
                if s.policy_month_count == 0 {
                    return Err(format!(
                        "population_verification.block_months '{}' has zero policy_month_count",
                        s.scope_id
                    ));
                }
                if let Some(ref pc) = policy_coverage
                    && let Some(blk_cov) = pc.by_block.get(bid)
                    && s.policy_month_count
                        > blk_cov.completed_unique_count.saturating_add(pop_dup_pm)
                {
                    return Err(format!(
                        "population_verification.block_months '{}' policy_month_count ({}) exceeds policy_coverage.by_block['{bid}'].completed_unique_count ({})",
                        s.scope_id, s.policy_month_count, blk_cov.completed_unique_count
                    ));
                }
                let key = (scen, bid.to_string());
                let entry = bm_by_block.entry(key.clone()).or_insert(0);
                *entry = entry.checked_add(s.policy_month_count).ok_or_else(|| {
                    "population_verification.block_months per-(scenario,block) policy_month_count overflow"
                        .to_string()
                })?;
                let no_inflows = s.entries_sum == 0.0 && s.reinstatements_sum == 0.0;
                bm_months
                    .entry(key)
                    .or_default()
                    .insert(month, (s.policy_month_count, no_inflows));
            }
            if let Some(ref pop_blocks) = pop_block_pms
                && bm_by_block != *pop_blocks
            {
                return Err(
                    "population_verification.block_months per-(scenario,block) policy_month_count map does not match population_verification.blocks"
                        .to_string(),
                );
            }
            for ((scen, bid), months) in &bm_months {
                if pop_missing_interior == 0
                    && !months.keys().copied().eq(1..=(months.len() as u32))
                {
                    return Err(format!(
                        "population_verification.block_months for ({scen}, '{bid}') does not form contiguous marched months 1..={}",
                        months.len()
                    ));
                }
                if pop_dup_pm == 0
                    && pop_missing_interior == 0
                    && months.values().all(|&(_, no_inflows)| no_inflows)
                {
                    let mut prev: Option<(u32, usize)> = None;
                    for (&m, &(c, _)) in months {
                        if let Some((prev_m, prev_c)) = prev
                            && c > prev_c
                        {
                            return Err(format!(
                                "population_verification.block_months for ({scen}, '{bid}') policy_month_count increases from month {prev_m} ({prev_c}) to month {m} ({c}) without entries or reinstatements"
                            ));
                        }
                        prev = Some((m, c));
                    }
                }
            }
            pop_max_month_by_block = Some(
                bm_months
                    .iter()
                    .filter_map(|(k, ms)| ms.keys().next_back().map(|&m| (k.clone(), m)))
                    .collect(),
            );
            for ((scen, _), ms) in &bm_months {
                if let Some(&max_m) = ms.keys().next_back() {
                    pop_max_month_by_scen
                        .entry(*scen)
                        .and_modify(|cur| *cur = (*cur).max(max_m))
                        .or_insert(max_m);
                }
            }
        }
        if r.portfolio.exception_count > r.total_exception_count {
            return Err(
                "population_verification.portfolio.exception_count > total_exception_count"
                    .to_string(),
            );
        }
        if r.total_exception_count == 0 {
            let dirty = r.portfolio.exception_count > 0
                || r.portfolio.unauthorized_residual_abs_sum != 0.0
                || r.scenarios
                    .iter()
                    .chain(r.blocks.iter())
                    .chain(r.block_months.iter())
                    .any(|s| s.exception_count > 0 || s.unauthorized_residual_abs_sum != 0.0);
            if dirty {
                return Err(
                    "population_verification records zero total_exception_count but non-zero scope exception/residual"
                        .to_string(),
                );
            }
        }
        validate_exception_ledger(
            "population_verification",
            r.total_exception_count,
            r.exceptions_truncated,
            &r.exception_counts_by_kind,
            &r.exceptions,
            r.first_differing_event.as_ref(),
            |e| e.kind,
        )?;
        let (mut has1, mut has2, mut has3) = (false, false, false);
        for e in &r.exceptions {
            match e.control_id.as_str() {
                "POP-01" => has1 = true,
                "POP-02" => has2 = true,
                "POP-03" => has3 = true,
                other => {
                    return Err(format!(
                        "population_verification exception has invalid control_id '{other}'"
                    ));
                }
            }
        }
        if (has1 && r.pop01_passed)
            || (has2 && r.pop02_passed)
            || ((has3 || r.cohort_bias.materiality_breached) && r.pop03_passed)
            || (r.total_exception_count > 0 && r.pop01_passed && r.pop02_passed && r.pop03_passed)
        {
            return Err(
                "population_verification pass flags contradict backing exceptions/cohort_bias"
                    .to_string(),
            );
        }
        if !r.exceptions_truncated
            && (r.pop01_passed, r.pop02_passed, r.pop03_passed)
                != (!has1, !has2, !has3 && !r.cohort_bias.materiality_breached)
        {
            return Err(
                "population_verification pass flags do not match untruncated exception ledger"
                    .to_string(),
            );
        }
        for (cid, ok) in [
            ("POP-01", r.pop01_passed),
            ("POP-02", r.pop02_passed),
            ("POP-03", r.pop03_passed),
        ] {
            check_bool(&evals, "population_verification", cid, ok)?;
        }
    } else if ["POP-01", "POP-02", "POP-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("population_verification missing while POP-01..03 is evaluated".to_string());
    }

    if let Some(r) =
        parse_opt::<ReferencePortfolioVerificationReport>(map, "reference_verification")?
    {
        validate_cohort_bias(
            &r.cohort_bias,
            "reference_verification",
            None,
            BiasCheckOpts {
                check_mean_bias: true,
                exact_abs_agg: true,
                is_single_scenario_bias: true,
            },
            None,
        )?;
        let exp1 = r.integrity_errors.is_empty();
        let exp2 = r.cases_failed == 0 && r.cases_evaluated == r.cases_total && r.cases_total > 0;
        if r.ref01_passed != exp1
            || r.ref02_passed != exp2
            || (r.ref03_passed
                && (!r.integrity_errors.is_empty() || r.cohort_bias.materiality_breached))
        {
            return Err(
                "reference_verification pass flags contradict backing counts/integrity/cohort_bias"
                    .to_string(),
            );
        }
        for (cid, ok) in [
            ("REF-01", r.ref01_passed),
            ("REF-02", r.ref02_passed),
            ("REF-03", r.ref03_passed),
        ] {
            check_bool(&evals, "reference_verification", cid, ok)?;
        }
    } else if ["REF-01", "REF-02", "REF-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("reference_verification missing while REF-01..03 is evaluated".to_string());
    }

    if let Some(r) =
        parse_opt::<ContractValueVerificationReport>(map, "contract_value_verification")?
    {
        let av_evaluated = ["AV-01", "AV-02", "AV-03"]
            .into_iter()
            .any(|cid| is_evaluated(&evals, cid));
        if completed_policies > 0 && av_evaluated {
            if r.policy_month_count == 0 {
                return Err(format!(
                    "contract_value_verification.policy_month_count is 0 while policy_coverage.run.completed_unique_count ({completed_policies}) > 0"
                ));
            }
            if r.block_scopes.is_empty() {
                return Err(format!(
                    "contract_value_verification.block_scopes is empty while policy_coverage.run.completed_unique_count ({completed_policies}) > 0"
                ));
            }
        }
        check_policy_hash(
            manifest_np.as_ref(),
            "contract_value_verification",
            &r.numerical_policy_hash,
        )?;
        let av_bias_exc = r
            .exception_counts_by_kind
            .get(&ContractValueExceptionKind::RollForwardMismatch)
            .copied()
            .unwrap_or(0);
        validate_cohort_bias(
            &r.cohort_bias,
            "contract_value_verification",
            Some(av_bias_exc),
            BiasCheckOpts {
                check_mean_bias: true,
                exact_abs_agg: true,
                is_single_scenario_bias: is_single_scenario,
            },
            policy_materiality(
                manifest_np.as_ref(),
                super::contract_value::ACCOUNT_VALUE_METRIC_ID,
            ),
        )?;
        // Strictly require `account_observations_checked` present and non-null in raw JSON
        // (ContractValueScopeSummary keeps `#[serde(default)]` for lenient historical inspect).
        if let Some(scopes) = map
            .get("contract_value_verification")
            .and_then(|v| v.get("block_scopes"))
            .and_then(Value::as_array)
        {
            for (i, scope_val) in scopes.iter().enumerate() {
                let present = scope_val
                    .as_object()
                    .and_then(|o| o.get("account_observations_checked"))
                    .is_some_and(|v| !v.is_null());
                if !present {
                    return Err(format!(
                        "contract_value_verification.block_scopes[{i}] missing required account_observations_checked"
                    ));
                }
            }
        }
        let mut av_pm_sum = 0usize;
        let mut av_acct_obs_sum = 0usize;
        let mut av_block_pms: BTreeMap<(usize, String), usize> = BTreeMap::new();
        let mut av_block_ids: BTreeSet<&str> = BTreeSet::new();
        for s in &r.block_scopes {
            if av_block_pms
                .insert((s.scenario_id, s.block_id.clone()), s.policy_month_count)
                .is_some()
            {
                return Err(format!(
                    "contract_value_verification.block_scopes contains duplicate scope ({}, '{}')",
                    s.scenario_id, s.block_id
                ));
            }
            if let Some(ref pc) = policy_coverage
                && !pc.by_block.is_empty()
                && !pc.by_block.contains_key(&s.block_id)
            {
                return Err(format!(
                    "contract_value_verification.block_scopes references unknown block_id '{}' not in policy_coverage.by_block",
                    s.block_id
                ));
            }
            av_block_ids.insert(s.block_id.as_str());
            av_pm_sum = av_pm_sum.checked_add(s.policy_month_count).ok_or_else(|| {
                "contract_value_verification.block_scopes policy_month_count overflow".to_string()
            })?;
            av_acct_obs_sum = av_acct_obs_sum
                .checked_add(s.account_observations_checked)
                .ok_or_else(|| {
                    "contract_value_verification.block_scopes account_observations_checked overflow"
                        .to_string()
                })?;
            if s.account_observations_checked > s.policy_month_count.saturating_mul(2) {
                return Err(format!(
                    "contract_value_verification.block_scopes '{}' account_observations_checked ({}) > 2 * policy_month_count ({})",
                    s.block_id,
                    s.account_observations_checked,
                    s.policy_month_count.saturating_mul(2)
                ));
            }
            if !s.closing_account_value_sum.is_finite()
                || !s.closing_policy_loans_sum.is_finite()
                || !s.closing_side_fund_sum.is_finite()
                || !s.abs_residual_sum.is_finite()
            {
                return Err(
                    "contract_value_verification.block_scopes contains non-finite sums".to_string(),
                );
            }
            if s.policy_month_count == 0
                && (s.closing_account_value_sum != 0.0
                    || s.closing_policy_loans_sum != 0.0
                    || s.closing_side_fund_sum != 0.0
                    || s.abs_residual_sum != 0.0)
            {
                return Err(
                    "contract_value_verification.block_scopes has policy_month_count=0 with non-zero balances/residuals"
                        .to_string(),
                );
            }
            if r.applicable_policies_checked == 0 && s.account_observations_checked != 0 {
                return Err(
                    "contract_value_verification has applicable_policies_checked=0 with non-zero account_observations_checked"
                        .to_string(),
                );
            }
            if r.applicable_policies_checked == 0
                && (s.closing_account_value_sum != 0.0
                    || s.closing_policy_loans_sum != 0.0
                    || s.closing_side_fund_sum != 0.0
                    || s.abs_residual_sum != 0.0)
            {
                return Err(
                    "contract_value_verification has applicable_policies_checked=0 with non-zero block_scopes sums"
                        .to_string(),
                );
            }
            let min_block_obs = (if s.closing_account_value_sum != 0.0 {
                s.policy_month_count
            } else {
                0
            })
            .checked_add(if s.closing_side_fund_sum != 0.0 {
                s.policy_month_count
            } else {
                0
            })
            .ok_or_else(|| {
                "contract_value_verification account observation lower bound overflow".to_string()
            })?;
            if s.account_observations_checked < min_block_obs {
                return Err(format!(
                    "contract_value_verification.block_scopes '{}' account_observations_checked ({}) < minimum implied by non-zero balances ({min_block_obs})",
                    s.block_id, s.account_observations_checked
                ));
            }
            if (s.closing_account_value_sum != 0.0 || s.closing_side_fund_sum != 0.0)
                && r.cohort_bias.sample_size == 0
            {
                return Err(
                    "contract_value_verification has empty cohort_bias (sample_size=0) despite non-zero account/side-fund balances"
                        .to_string(),
                );
            }
        }
        if av_pm_sum != r.policy_month_count {
            return Err(format!(
                "contract_value_verification.block_scopes policy_month_count sum ({av_pm_sum}) != policy_month_count ({})",
                r.policy_month_count
            ));
        }
        if completed_policies > 0
            && av_evaluated
            && let Some(ref pc) = policy_coverage
        {
            for (bid, cov) in &pc.by_block {
                if cov.completed_unique_count > 0 && !av_block_ids.contains(bid.as_str()) {
                    return Err(format!(
                        "contract_value_verification.block_scopes missing covered block_id '{bid}'"
                    ));
                }
            }
        }
        if r.applicable_policies_checked > 0 && r.policy_month_count == 0 {
            return Err(
                "contract_value_verification has applicable_policies_checked > 0 with policy_month_count=0"
                    .to_string(),
            );
        }
        if r.cohort_bias.sample_size > 0
            && (r.policy_month_count == 0 || r.applicable_policies_checked == 0)
        {
            return Err(
                "contract_value_verification has cohort_bias.sample_size > 0 with zero policy_month_count or applicable_policies_checked"
                    .to_string(),
            );
        }
        if r.applicable_policies_checked > total_policies {
            return Err(format!(
                "contract_value_verification.applicable_policies_checked ({}) > total_policies ({total_policies})",
                r.applicable_policies_checked
            ));
        }
        let av_nonfinite = r
            .exception_counts_by_kind
            .get(&ContractValueExceptionKind::NonFiniteValue)
            .copied()
            .unwrap_or(0);
        let has_av_balances = r
            .block_scopes
            .iter()
            .any(|s| s.closing_account_value_sum != 0.0 || s.closing_side_fund_sum != 0.0);
        if let Some(pop_pm) = pop_policy_month_count
            && r.policy_month_count != pop_pm
        {
            return Err(format!(
                "contract_value_verification.policy_month_count ({}) != population_verification.portfolio.policy_month_count ({pop_pm})",
                r.policy_month_count
            ));
        }
        if let Some(ref pop_blocks) = pop_block_pms
            && av_block_pms != *pop_blocks
        {
            return Err(
                "contract_value_verification.block_scopes scenario/block policy_month_count map does not match population_verification.blocks"
                    .to_string(),
            );
        }
        // Each policy-month emits at most 2 accounts (account_value + side_fund for ISWL,
        // 1 for UL/VA/FA/RILA; see insurance-core/src/alm/contract_value.rs:817,837).
        if r.cohort_bias.sample_size > r.policy_month_count.saturating_mul(2) {
            return Err(format!(
                "contract_value_verification.cohort_bias.sample_size ({}) > 2 * policy_month_count ({})",
                r.cohort_bias.sample_size,
                r.policy_month_count.saturating_mul(2)
            ));
        }
        if r.cohort_bias.sample_size > av_acct_obs_sum
            || r.cohort_bias.sample_size.saturating_add(av_nonfinite) < av_acct_obs_sum
        {
            return Err(format!(
                "contract_value_verification.cohort_bias.sample_size ({}) + nonfinite ({av_nonfinite}) inconsistent with account_observations_checked ({av_acct_obs_sum})",
                r.cohort_bias.sample_size
            ));
        }
        if r.total_exception_count == 0 {
            let total_abs_res: f64 = r.block_scopes.iter().map(|s| s.abs_residual_sum).sum();
            let nonzero = r.cohort_bias.positive_count + r.cohort_bias.negative_count;
            let max_account_res = r.cohort_bias.max_abs_error * (nonzero as f64);
            let (abs_tol, rel_tol) = manifest_np
                .as_ref()
                .and_then(|np| {
                    np.metric(super::contract_value::ACCOUNT_VALUE_METRIC_ID)
                        .ok()
                })
                .and_then(|m| m.deterministic.as_ref())
                .map_or((1e-6, 1e-9), |d| (d.abs_tol, d.rel_tol));
            let total_av_and_sf: f64 = r
                .block_scopes
                .iter()
                .map(|s| s.closing_account_value_sum.abs() + s.closing_side_fund_sum.abs())
                .sum();
            let total_loans: f64 = r
                .block_scopes
                .iter()
                .map(|s| s.closing_policy_loans_sum.abs())
                .sum();
            // Cap loan contribution to total_av_and_sf so unbounded loans never inflate slack
            // while legitimate PAR_WL policies with loans > AV still pass cleanly.
            let scale_base = if has_av_balances {
                total_av_and_sf + total_loans.min(total_av_and_sf)
            } else {
                total_av_and_sf
            };
            let reconciled_pm = pop_policy_month_count
                .map_or(r.policy_month_count, |p| r.policy_month_count.min(p));
            let slack = abs_tol * (1.0 + (reconciled_pm as f64) * 2.0 + max_account_res)
                + rel_tol * scale_base;
            if total_abs_res > max_account_res + slack {
                return Err(format!(
                    "contract_value_verification.block_scopes abs_residual_sum ({total_abs_res}) exceeds cohort_bias max_abs_error * nonzero_count ({max_account_res}) + tolerance slack ({slack})"
                ));
            }
        }
        check_scope_exception_sum(
            "contract_value_verification",
            r.block_scopes.iter().map(|s| s.exception_count),
            r.total_exception_count,
        )?;
        check_scope_abs_residuals(
            "contract_value_verification",
            r.block_scopes.iter().map(|s| s.abs_residual_sum),
            &r.cohort_bias,
        )?;
        validate_exception_ledger(
            "contract_value_verification",
            r.total_exception_count,
            r.exceptions_truncated,
            &r.exception_counts_by_kind,
            &r.exceptions,
            r.first_differing_event.as_ref(),
            |e| e.kind,
        )?;
        let has = |cid: &str| {
            r.exception_counts_by_kind
                .iter()
                .any(|(k, &n)| n > 0 && k.control_id() == cid)
        };
        check_reconciliation_triples(
            "contract_value_verification",
            &evals,
            ["AV-01", "AV-02", "AV-03"],
            [r.av01_passed, r.av02_passed, r.av03_passed],
            [
                !has("AV-01"),
                !has("AV-02"),
                !has("AV-03") && !r.cohort_bias.materiality_breached,
            ],
        )?;
    } else if ["AV-01", "AV-02", "AV-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("contract_value_verification missing while AV-01..03 is evaluated".to_string());
    }

    if let Some(r) = parse_opt::<ReinsuranceVerificationReport>(map, "reinsurance_verification")? {
        check_policy_hash(
            manifest_np.as_ref(),
            "reinsurance_verification",
            &r.numerical_policy_hash,
        )?;
        let rei_bias_exc = r
            .exception_counts_by_kind
            .get(&ReinsuranceExceptionKind::ExpectedCededShareMismatch)
            .copied()
            .unwrap_or(0)
            + r.exception_counts_by_kind
                .get(&ReinsuranceExceptionKind::GrossCededNetMismatch)
                .copied()
                .unwrap_or(0);
        validate_cohort_bias(
            &r.cohort_bias,
            "reinsurance_verification",
            Some(rei_bias_exc),
            BiasCheckOpts {
                check_mean_bias: true,
                exact_abs_agg: true,
                is_single_scenario_bias: is_single_scenario,
            },
            policy_materiality(
                manifest_np.as_ref(),
                super::reinsurance_reconciliation::REINSURANCE_CASH_FLOW_METRIC_ID,
            ),
        )?;
        let mut rei_obs_sum = 0usize;
        let mut seen_rei_scopes = BTreeSet::new();
        for s in &r.block_scopes {
            if !seen_rei_scopes.insert((s.scenario_id, s.block_id.as_str())) {
                return Err(format!(
                    "reinsurance_verification.block_scopes contains duplicate scope ({}, '{}')",
                    s.scenario_id, s.block_id
                ));
            }
            if let Some(ref pop_blocks) = pop_block_pms
                && !pop_blocks.contains_key(&(s.scenario_id, s.block_id.clone()))
            {
                return Err(format!(
                    "reinsurance_verification.block_scopes references unknown (scenario_id, block_id) ({}, '{}') not in population_verification.blocks",
                    s.scenario_id, s.block_id
                ));
            }
            rei_obs_sum = rei_obs_sum
                .checked_add(s.observation_count)
                .ok_or_else(|| {
                    "reinsurance_verification.block_scopes observation_count overflow".to_string()
                })?;
            if !s.ceded_cash_flow_abs_sum.is_finite()
                || s.ceded_cash_flow_abs_sum < 0.0
                || !s.net_ceded_cash_flow_sum.is_finite()
            {
                return Err(
                    "reinsurance_verification.block_scopes contains invalid cash flow sums"
                        .to_string(),
                );
            }
        }
        if rei_obs_sum != r.observations_checked {
            return Err(format!(
                "reinsurance_verification.block_scopes observation_count sum ({rei_obs_sum}) != observations_checked ({})",
                r.observations_checked
            ));
        }
        if r.observations_checked == 0 && r.cohort_bias.sample_size != 0 {
            return Err(
                "reinsurance_verification has observations_checked=0 with non-zero cohort_bias.sample_size"
                    .to_string(),
            );
        }
        check_scope_exception_sum(
            "reinsurance_verification",
            r.block_scopes.iter().map(|s| s.exception_count),
            r.total_exception_count,
        )?;
        check_scope_abs_residuals(
            "reinsurance_verification",
            r.block_scopes.iter().map(|s| s.abs_residual_sum),
            &r.cohort_bias,
        )?;
        validate_exception_ledger(
            "reinsurance_verification",
            r.total_exception_count,
            r.exceptions_truncated,
            &r.exception_counts_by_kind,
            &r.exceptions,
            r.first_differing_event.as_ref(),
            |e| e.kind,
        )?;
        let has = |cid: &str| {
            r.exception_counts_by_kind
                .iter()
                .any(|(k, &n)| n > 0 && k.control_id() == cid)
        };
        check_reconciliation_triples(
            "reinsurance_verification",
            &evals,
            ["REI-01", "REI-02", "REI-03"],
            [r.rei01_passed, r.rei02_passed, r.rei03_passed],
            [
                !has("REI-01") && !r.cohort_bias.materiality_breached,
                !has("REI-02"),
                !has("REI-03"),
            ],
        )?;
    } else if ["REI-01", "REI-02", "REI-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("reinsurance_verification missing while REI-01..03 is evaluated".to_string());
    }

    let mut rsv_months_to_check: Option<BTreeMap<(usize, String, String), BTreeSet<u32>>> = None;
    if let Some(r) =
        parse_opt::<ReserveCoverageVerificationReport>(map, "reserve_coverage_verification")?
    {
        check_policy_hash(
            manifest_np.as_ref(),
            "reserve_coverage_verification",
            &r.numerical_policy_hash,
        )?;
        let rsv_bias_exc = r
            .exception_counts_by_kind
            .get(&ReserveCoverageExceptionKind::BlockBridgeMismatch)
            .copied()
            .unwrap_or(0)
            + r.exception_counts_by_kind
                .get(&ReserveCoverageExceptionKind::PortfolioBridgeMismatch)
                .copied()
                .unwrap_or(0);
        validate_cohort_bias(
            &r.cohort_bias,
            "reserve_coverage_verification",
            Some(rsv_bias_exc),
            BiasCheckOpts {
                check_mean_bias: true,
                exact_abs_agg: true,
                is_single_scenario_bias: is_single_scenario,
            },
            policy_materiality(
                manifest_np.as_ref(),
                super::reserve_coverage::RESERVE_COVERAGE_STAT_METRIC_ID,
            ),
        )?;
        let rsv_skips = r
            .exception_counts_by_kind
            .get(&ReserveCoverageExceptionKind::BlockBridgeMismatch)
            .copied()
            .unwrap_or(0)
            + r.exception_counts_by_kind
                .get(&ReserveCoverageExceptionKind::NonFiniteReserve)
                .copied()
                .unwrap_or(0);
        if r.cohort_bias.sample_size.saturating_add(rsv_skips) < r.block_bridges_checked {
            return Err(format!(
                "reserve_coverage_verification.cohort_bias.sample_size ({}) + skips ({rsv_skips}) < block_bridges_checked ({})",
                r.cohort_bias.sample_size, r.block_bridges_checked
            ));
        }
        let mut seen_rsv_scopes = BTreeSet::new();
        let mut rsv_months_by_group: BTreeMap<(usize, String, String), BTreeSet<u32>> =
            BTreeMap::new();
        for s in &r.basis_scopes {
            if s.basis.trim().is_empty() {
                return Err(format!(
                    "reserve_coverage_verification.basis_scopes contains empty basis for ({}, '{}', {})",
                    s.scenario_id, s.block_id, s.month
                ));
            }
            if !all_resolved_bases.is_empty() {
                if let Some(prod_bases) = resolved_bases_by_product.get(&s.block_id) {
                    if !prod_bases.contains(&s.basis) {
                        return Err(format!(
                            "reserve_coverage_verification.basis_scopes basis '{}' is not in resolved_valuation_rules for '{}'",
                            s.basis, s.block_id
                        ));
                    }
                } else if !all_resolved_bases.contains(&s.basis) {
                    return Err(format!(
                        "reserve_coverage_verification.basis_scopes basis '{}' is not in resolved_valuation_rules",
                        s.basis
                    ));
                }
            }
            if !seen_rsv_scopes.insert((
                s.scenario_id,
                s.block_id.as_str(),
                s.month,
                s.basis.as_str(),
            )) {
                return Err(format!(
                    "reserve_coverage_verification.basis_scopes contains duplicate scope ({}, '{}', {}, '{}')",
                    s.scenario_id, s.block_id, s.month, s.basis
                ));
            }
            if let Some(ref pop_blocks) = pop_block_pms
                && !pop_blocks.contains_key(&(s.scenario_id, s.block_id.clone()))
            {
                return Err(format!(
                    "reserve_coverage_verification.basis_scopes references unknown (scenario_id, block_id) ({}, '{}') not in population_verification.blocks",
                    s.scenario_id, s.block_id
                ));
            }
            rsv_months_by_group
                .entry((s.scenario_id, s.block_id.clone(), s.basis.clone()))
                .or_default()
                .insert(s.month);
        }
        if r.total_exception_count == 0 {
            if r.basis_scopes.len() != r.block_bridges_checked {
                return Err(format!(
                    "reserve_coverage_verification.basis_scopes length ({}) != block_bridges_checked ({})",
                    r.basis_scopes.len(),
                    r.block_bridges_checked
                ));
            }
            for ((scen, bid, basis), months) in &rsv_months_by_group {
                if !months.contains(&0) {
                    return Err(format!(
                        "reserve_coverage_verification.basis_scopes for ({scen}, '{bid}', '{basis}') missing inception month 0"
                    ));
                }
            }
            rsv_months_to_check = Some(rsv_months_by_group);
        }
        if rsv_skips == 0 {
            for s in &r.basis_scopes {
                if !s.abs_bridge_diff.is_finite()
                    || s.abs_bridge_diff < 0.0
                    || s.abs_bridge_diff
                        > r.cohort_bias.max_abs_error + 1e-6 * (1.0 + s.abs_bridge_diff)
                {
                    return Err(format!(
                        "reserve_coverage_verification.basis_scopes abs_bridge_diff ({}) invalid or exceeds cohort_bias.max_abs_error ({})",
                        s.abs_bridge_diff, r.cohort_bias.max_abs_error
                    ));
                }
            }
        }
        check_scope_exception_sum(
            "reserve_coverage_verification",
            r.basis_scopes.iter().map(|s| s.exception_count),
            r.total_exception_count,
        )?;
        validate_exception_ledger(
            "reserve_coverage_verification",
            r.total_exception_count,
            r.exceptions_truncated,
            &r.exception_counts_by_kind,
            &r.exceptions,
            r.first_differing_event.as_ref(),
            |e| e.kind,
        )?;
        let has = |cid: &str| {
            r.exception_counts_by_kind
                .iter()
                .any(|(k, &n)| n > 0 && k.control_id() == cid)
        };
        check_reconciliation_triples(
            "reserve_coverage_verification",
            &evals,
            ["RSV-01", "RSV-02", "RSV-03"],
            [r.rsv01_passed, r.rsv02_passed, r.rsv03_passed],
            [
                !has("RSV-01"),
                !has("RSV-02"),
                !has("RSV-03") && !r.cohort_bias.materiality_breached,
            ],
        )?;
    } else if ["RSV-01", "RSV-02", "RSV-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err(
            "reserve_coverage_verification missing while RSV-01..03 is evaluated".to_string(),
        );
    }

    let mut ast_scen_horizon: BTreeMap<usize, u32> = BTreeMap::new();
    if let Some(r) = parse_opt::<AssetVerificationReport>(map, "asset_verification")? {
        check_policy_hash(
            manifest_np.as_ref(),
            "asset_verification",
            &r.numerical_policy_hash,
        )?;
        let ast_bias_exc = [
            AssetReconciliationExceptionKind::BookCarryingMismatch,
            AssetReconciliationExceptionKind::CashBridgeMismatch,
            AssetReconciliationExceptionKind::BlockBookTieOutMismatch,
        ]
        .into_iter()
        .map(|k| r.exception_counts_by_kind.get(&k).copied().unwrap_or(0))
        .sum();
        validate_cohort_bias(
            &r.cohort_bias,
            "asset_verification",
            Some(ast_bias_exc),
            BiasCheckOpts {
                check_mean_bias: true,
                exact_abs_agg: true,
                is_single_scenario_bias: is_single_scenario,
            },
            policy_materiality(
                manifest_np.as_ref(),
                super::asset_reconciliation::ASSET_CASH_FLOW_METRIC_ID,
            ),
        )?;
        let ast_skips = r
            .exception_counts_by_kind
            .get(&AssetReconciliationExceptionKind::NonFiniteAssetValue)
            .copied()
            .unwrap_or(0);
        let expected_bias = r
            .block_months_checked
            .checked_mul(2)
            .and_then(|v| v.checked_add(r.holdings_checked))
            .ok_or_else(|| "asset_verification bias sample count overflow".to_string())?;
        if r.cohort_bias.sample_size > expected_bias
            || r.cohort_bias
                .sample_size
                .saturating_add(ast_skips.saturating_mul(2))
                < expected_bias
        {
            return Err(format!(
                "asset_verification.cohort_bias.sample_size ({}) inconsistent with expected_bias ({expected_bias}) and skips ({ast_skips})",
                r.cohort_bias.sample_size
            ));
        }
        let ast_dup_bc = r
            .exception_counts_by_kind
            .get(&AssetReconciliationExceptionKind::DuplicateBlockCashObservation)
            .copied()
            .unwrap_or(0);
        let ast_missing_interior = r
            .exception_counts_by_kind
            .get(&AssetReconciliationExceptionKind::MissingInteriorBlockMonth)
            .copied()
            .unwrap_or(0);
        if r.block_scopes.len() > r.block_months_checked
            || r.block_scopes.len().saturating_add(ast_dup_bc) < r.block_months_checked
        {
            return Err(format!(
                "asset_verification.block_scopes length ({}) inconsistent with block_months_checked ({}) and duplicates ({ast_dup_bc})",
                r.block_scopes.len(),
                r.block_months_checked
            ));
        }
        let mut seen_ast_scopes = BTreeSet::new();
        let mut ast_scen_months: BTreeSet<(usize, u32)> = BTreeSet::new();
        let mut ast_months_by_block: BTreeMap<(usize, String), BTreeSet<u32>> = BTreeMap::new();
        let mut ast_holdings_sum = 0usize;
        for s in &r.block_scopes {
            if s.month == 0 {
                return Err(format!(
                    "asset_verification.block_scopes contains invalid month 0 for ({}, '{}')",
                    s.scenario_id, s.block_id
                ));
            }
            if !seen_ast_scopes.insert((s.scenario_id, s.block_id.as_str(), s.month)) {
                return Err(format!(
                    "asset_verification.block_scopes contains duplicate scope ({}, '{}', {})",
                    s.scenario_id, s.block_id, s.month
                ));
            }
            if let Some(ref pop_blocks) = pop_block_pms
                && !pop_blocks.contains_key(&(s.scenario_id, s.block_id.clone()))
            {
                return Err(format!(
                    "asset_verification.block_scopes references unknown (scenario_id, block_id) ({}, '{}') not in population_verification.blocks",
                    s.scenario_id, s.block_id
                ));
            }
            ast_scen_months.insert((s.scenario_id, s.month));
            ast_months_by_block
                .entry((s.scenario_id, s.block_id.clone()))
                .or_default()
                .insert(s.month);
            ast_holdings_sum = ast_holdings_sum
                .checked_add(s.holdings_count)
                .ok_or_else(|| {
                    "asset_verification.block_scopes holdings_count overflow".to_string()
                })?;
        }
        if r.total_exception_count == 0 {
            if ast_scen_months.len() != r.portfolio_months_checked {
                return Err(format!(
                    "asset_verification.block_scopes distinct (scenario_id, month) count ({}) != portfolio_months_checked ({})",
                    ast_scen_months.len(),
                    r.portfolio_months_checked
                ));
            }
            if ast_holdings_sum != r.holdings_checked {
                return Err(format!(
                    "asset_verification.block_scopes holdings_count sum ({ast_holdings_sum}) != holdings_checked ({})",
                    r.holdings_checked
                ));
            }
            if !r.block_scopes.is_empty() && ast_missing_interior == 0 {
                if let Some(ref pop_blocks) = pop_block_pms {
                    for (scen, bid) in pop_blocks.keys() {
                        if !ast_months_by_block.contains_key(&(*scen, bid.clone())) {
                            return Err(format!(
                                "asset_verification.block_scopes missing covered (scenario_id, block_id) ({scen}, '{bid}')"
                            ));
                        }
                    }
                }
                for &(scen, _) in &ast_scen_months {
                    *ast_scen_horizon.entry(scen).or_insert(0) += 1;
                }
                for ((scen, bid), months) in &ast_months_by_block {
                    let horizon = months.len() as u32;
                    if !months.iter().copied().eq(1..=horizon) {
                        return Err(format!(
                            "asset_verification.block_scopes for ({scen}, '{bid}') does not form contiguous marched months 1..={horizon}"
                        ));
                    }
                    let expected_h = ast_scen_horizon[scen];
                    if horizon != expected_h {
                        return Err(format!(
                            "asset_verification.block_scopes for ({scen}, '{bid}') horizon ({horizon}) != scenario horizon ({expected_h})"
                        ));
                    }
                    if let Some(ref pop_max) = pop_max_month_by_block
                        && let Some(&pm_max) = pop_max.get(&(*scen, bid.clone()))
                        && horizon < pm_max
                    {
                        return Err(format!(
                            "asset_verification.block_scopes for ({scen}, '{bid}') horizon ({horizon}) < population marched horizon ({pm_max})"
                        ));
                    }
                }
            }
        }
        if ast_skips == 0 {
            for s in &r.block_scopes {
                for (fname, val) in [
                    ("cash_bridge_diff", s.cash_bridge_diff),
                    ("book_tie_out_diff", s.book_tie_out_diff),
                    ("market_tie_out_diff", s.market_tie_out_diff),
                    ("realized_gains_diff", s.realized_gains_diff),
                ] {
                    if !val.is_finite() || val < 0.0 {
                        return Err(format!(
                            "asset_verification.block_scopes.{fname} ({val}) must be finite and non-negative"
                        ));
                    }
                }
                if s.cash_bridge_diff
                    > r.cohort_bias.max_abs_error + 1e-6 * (1.0 + s.cash_bridge_diff)
                    || s.book_tie_out_diff
                        > r.cohort_bias.max_abs_error + 1e-6 * (1.0 + s.book_tie_out_diff)
                {
                    return Err(format!(
                        "asset_verification.block_scopes cash/book diff ({}/{}) exceeds cohort_bias.max_abs_error ({})",
                        s.cash_bridge_diff, s.book_tie_out_diff, r.cohort_bias.max_abs_error
                    ));
                }
            }
        }
        check_scope_exception_sum(
            "asset_verification",
            r.block_scopes.iter().map(|s| s.exception_count),
            r.total_exception_count,
        )?;
        validate_exception_ledger(
            "asset_verification",
            r.total_exception_count,
            r.exceptions_truncated,
            &r.exception_counts_by_kind,
            &r.exceptions,
            r.first_differing_event.as_ref(),
            |e| e.kind,
        )?;
        let has = |cid: &str| {
            r.exception_counts_by_kind
                .iter()
                .any(|(k, &n)| n > 0 && k.control_id() == cid)
        };
        check_reconciliation_triples(
            "asset_verification",
            &evals,
            ["AST-01", "AST-02", "AST-03"],
            [r.ast01_passed, r.ast02_passed, r.ast03_passed],
            [
                !has("AST-01"),
                !has("AST-02"),
                !has("AST-03") && !r.cohort_bias.materiality_breached,
            ],
        )?;
    } else if ["AST-01", "AST-02", "AST-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("asset_verification missing while AST-01..03 is evaluated".to_string());
    }

    if let Some(rsv_groups) = rsv_months_to_check {
        for ((scen, bid, basis), months) in &rsv_groups {
            let horizon = ast_scen_horizon
                .get(scen)
                .copied()
                .or_else(|| pop_max_month_by_scen.get(scen).copied());
            if let Some(h) = horizon
                && let Some(&max_m) = months.iter().next_back()
                && max_m > h
            {
                return Err(format!(
                    "reserve_coverage_verification.basis_scopes for ({scen}, '{bid}', '{basis}') contains out-of-horizon month {max_m} > {h}"
                ));
            }
        }
    }

    if let Some(r) = parse_opt::<AccountingVerificationReport>(map, "accounting_verification")? {
        if let Some(ref cb) = r.cohort_bias {
            let acc_bias_exc = r
                .exception_counts_by_kind
                .get(&AccountingExceptionKind::RoundingLimitExceeded)
                .copied()
                .unwrap_or(0);
            validate_cohort_bias(
                cb,
                "accounting_verification",
                Some(acc_bias_exc),
                BiasCheckOpts {
                    check_mean_bias: true,
                    exact_abs_agg: true,
                    is_single_scenario_bias: is_single_scenario,
                },
                None,
            )?;
        }
        let total_events = r
            .expected_postable_events
            .checked_add(r.expected_non_posting_events)
            .ok_or_else(|| "accounting_verification expected event count overflow".to_string())?;
        let acc_skips = r
            .exception_counts_by_kind
            .get(&AccountingExceptionKind::NonFiniteAccountingValue)
            .copied()
            .unwrap_or(0);
        let cb_n = r.cohort_bias.as_ref().map_or(0, |c| c.sample_size);
        if cb_n > total_events || cb_n.saturating_add(acc_skips) < total_events {
            return Err(format!(
                "accounting_verification.cohort_bias.sample_size ({cb_n}) inconsistent with total expected events ({total_events}) and skips ({acc_skips})"
            ));
        }
        let mut seen_acc_bases = BTreeSet::new();
        for b in &r.basis_checks {
            if !seen_acc_bases.insert(b.basis) {
                return Err(format!(
                    "accounting_verification.basis_checks contains duplicate basis '{:?}'",
                    b.basis
                ));
            }
        }
        validate_exception_ledger(
            "accounting_verification",
            r.total_exception_count,
            r.exceptions_truncated,
            &r.exception_counts_by_kind,
            &r.exceptions,
            r.first_differing_event.as_ref(),
            |e| e.kind,
        )?;
        let has = |cid: &str| {
            r.exception_counts_by_kind
                .iter()
                .any(|(k, &n)| n > 0 && k.control_id() == cid)
        };
        check_reconciliation_triples(
            "accounting_verification",
            &evals,
            ["ACC-01", "ACC-02", "ACC-03"],
            [r.acc01_passed, r.acc02_passed, r.acc03_passed],
            [
                !has("ACC-01"),
                !has("ACC-02")
                    && r.unbalanced_journals == 0
                    && !r
                        .cohort_bias
                        .as_ref()
                        .is_some_and(|c| c.materiality_breached),
                !has("ACC-03") && r.basis_checks.iter().all(|b| b.passed),
            ],
        )?;
    } else if ["ACC-01", "ACC-02", "ACC-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("accounting_verification missing while ACC-01..03 is evaluated".to_string());
    }

    if let Some(r) = parse_opt::<PropertyVerificationReport>(map, "property_verification")? {
        if (r.total_failures == 0) != r.failures.is_empty()
            || r.prop02_passed
                != (r.total_failures == 0 && !r.any_vacuous && r.total_cases_executed > 0)
        {
            return Err("property_verification pass flags contradict failures/vacuity".to_string());
        }
        for (cid, ok) in [
            ("PROP-01", r.prop01_passed),
            ("PROP-02", r.prop02_passed),
            ("PROP-03", r.prop03_passed),
        ] {
            check_bool(&evals, "property_verification", cid, ok)?;
        }
    } else if ["PROP-01", "PROP-02", "PROP-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("property_verification missing while PROP-01..03 is evaluated".to_string());
    }

    if let Some(r) = parse_opt::<MetamorphicVerificationReport>(map, "metamorphic_verification")? {
        let exp3 = !r.vacuous && r.failed_count == 0 && r.meta01_passed && r.meta02_passed;
        if r.meta03_passed != exp3 || (r.failed_count == 0 && r.first_divergence.is_some()) {
            return Err(
                "metamorphic_verification pass flags contradict failures/vacuity/divergence"
                    .to_string(),
            );
        }
        for (cid, ok) in [
            ("META-01", r.meta01_passed),
            ("META-02", r.meta02_passed),
            ("META-03", r.meta03_passed),
        ] {
            check_bool(&evals, "metamorphic_verification", cid, ok)?;
        }
    } else if ["META-01", "META-02", "META-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("metamorphic_verification missing while META-01..03 is evaluated".to_string());
    }

    if let Some(r) = parse_opt::<RunComparisonReport>(map, "run_comparison")? {
        if r.cmp02_passed != (r.nonfinite_count == 0) {
            return Err("run_comparison.cmp02_passed contradicts nonfinite_count".to_string());
        }
        for (cid, ok) in [
            ("CMP-01", r.cmp01_passed),
            ("CMP-02", r.cmp02_passed),
            ("CMP-03", r.cmp03_passed),
        ] {
            check_bool(&evals, "run_comparison", cid, ok)?;
        }
    } else if ["CMP-01", "CMP-02", "CMP-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("run_comparison missing while CMP-01..03 is evaluated".to_string());
    }

    if let Some(r) = parse_opt::<ReserveMovementBridgeReport>(map, "reserve_movement_bridge")? {
        if r.mov01_passed
            && r.mov02_passed
            && r.mov03_passed
            && (r.nonfinite_count > 0 || r.breaching_scope_count > 0)
        {
            return Err(
                "reserve_movement_bridge pass flags contradict nonfinite/breaching scopes"
                    .to_string(),
            );
        }
        for (cid, ok) in [
            ("MOV-01", r.mov01_passed),
            ("MOV-02", r.mov02_passed),
            ("MOV-03", r.mov03_passed),
        ] {
            check_bool(&evals, "reserve_movement_bridge", cid, ok)?;
        }
    } else if ["MOV-01", "MOV-02", "MOV-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("reserve_movement_bridge missing while MOV-01..03 is evaluated".to_string());
    }

    if let Some(r) = parse_opt::<AssuranceEvidenceSummary>(map, "assurance_summary")? {
        if r.aud01_passed && r.aud02_passed && r.aud03_passed && r.has_unavailable_required_store {
            return Err(
                "assurance_summary pass flags contradict has_unavailable_required_store"
                    .to_string(),
            );
        }
        for (cid, ok) in [
            ("AUD-01", r.aud01_passed),
            ("AUD-02", r.aud02_passed),
            ("AUD-03", r.aud03_passed),
        ] {
            check_bool(&evals, "assurance_summary", cid, ok)?;
        }
    } else if ["AUD-01", "AUD-02", "AUD-03"]
        .into_iter()
        .any(|cid| is_evaluated(&evals, cid))
    {
        return Err("assurance_summary missing while AUD-01..03 is evaluated".to_string());
    }

    check_triple_report!(
        map,
        &evals,
        "operations_governance",
        OperationsGovernanceReport,
        ["OPS-01", "OPS-02", "OPS-03"],
        [ops01_passed, ops02_passed, ops03_passed]
    );

    if let Some(prov) = parse_opt::<ReplayProvenance>(map, "replay_provenance")? {
        check_policy_hash(
            manifest_np.as_ref(),
            "replay_provenance.execution_settings",
            &prov.execution_settings.numerical_policy_hash,
        )?;
        if prov.execution_settings.control_catalog_version != control_report.catalog_version
            || prov.execution_settings.control_catalog_hash != control_report.catalog_hash
        {
            return Err(
                "replay_provenance.execution_settings catalog version/hash != control_report"
                    .to_string(),
            );
        }
        check_bool(
            &evals,
            "replay_provenance",
            "REP-01",
            prov.artifact_count > 0 && !prov.bundle_digest.is_empty(),
        )?;
        check_bool(
            &evals,
            "replay_provenance",
            "REP-02",
            !prov.output_summary.aggregate_checksum.is_empty(),
        )?;
    } else if ["REP-01", "REP-02"].into_iter().any(|c| {
        matches!(
            evals.get(c).map(|e| &e.outcome),
            Some(ControlOutcome::Passed)
        )
    }) {
        return Err("replay_provenance missing while REP-01/REP-02=passed".to_string());
    }

    if let Some(rep) = parse_opt::<ReplayVerificationReport>(map, "replay_verification")? {
        if rep.rep03_passed
            && (!rep.anomalies.is_empty()
                || !rep.divergences.is_empty()
                || rep.first_missing_or_changed.is_some()
                || rep.first_divergence.is_some())
        {
            return Err(
                "replay_verification.rep03_passed contradicts anomalies/divergences".to_string(),
            );
        }
        check_bool(&evals, "replay_verification", "REP-03", rep.rep03_passed)?;
    } else if is_evaluated(&evals, "REP-03") {
        return Err("replay_verification missing while REP-03 is evaluated".to_string());
    }

    Ok(ManifestAssuranceVerdict {
        ok: true,
        reason: None,
        run_id: Some(run_id),
        status: Some(status),
        result_quality: Some(result_quality),
        publication_status: Some(publication_status),
        total_policies: Some(total_policies),
        successful_policies: Some(successful_policies),
        failed_policies: Some(failed_policies),
        total_transactions: Some(total_transactions),
        blocks_processed: Some(blocks_processed),
        threshold_breach_count: Some(threshold_breaches.len()),
        policy_coverage_complete: policy_ok,
        policy_coverage_expected: policy_coverage.as_ref().map(|p| p.run.expected_count),
        policy_coverage_by_block_count: policy_coverage.as_ref().map(|p| p.by_block.len()),
        scenario_coverage_complete: scenario_ok,
        scenario_coverage_expected: scenario_coverage.as_ref().map(|s| s.expected_count),
        has_completeness_disclosure: Some(completeness_disclosure.is_some()),
        catalog_version: Some(control_report.catalog_version.clone()),
        catalog_hash: Some(control_report.catalog_hash.clone()),
        control_report: Some(control_report),
        diagnostic_rollup,
        research_exception,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::controls::{ControlCheckInput, EvidenceBag};
    use chrono::Utc;

    const RID: &str = "11111111-2222-4333-8444-555555555555";

    fn cov(n: usize) -> CoverageSummary<String> {
        CoverageSummary {
            expected_count: n,
            completed_unique_count: n,
            total_attempts_received: n,
            retry_count: 0,
            retried_ids: vec![],
            missing_ids: vec![],
            duplicate_ids: vec![],
            unexpected_ids: vec![],
        }
    }

    fn base_report(overrides: &[(&str, ControlCheckInput)]) -> ControlEvaluationReport {
        let catalog = ControlCatalog::current();
        let mut ev = EvidenceBag::new();
        let mut inputs = BTreeMap::new();
        for def in &catalog.controls {
            for k in &def.required_evidence {
                ev.insert(k.clone());
            }
            let id = def.control_id.as_str();
            let inp = if ALWAYS_APPLICABLE_PROJECTION_CONTROLS.contains(&id) || id == "VAL-01" {
                ControlCheckInput::Evaluate(ControlOutcome::Passed)
            } else {
                ControlCheckInput::Exclude {
                    reason: "not attached in unit test".into(),
                }
            };
            inputs.insert(def.control_id.clone(), inp);
        }
        for (k, v) in overrides {
            inputs.insert((*k).to_string(), v.clone());
        }
        catalog.evaluate(&inputs, &ev)
    }

    fn zero_bias() -> Value {
        serde_json::json!({
            "cohort_id": "all", "sample_size": 0,
            "max_abs_error": 0.0, "p50_abs_error": 0.0, "p95_abs_error": 0.0, "p99_abs_error": 0.0,
            "signed_aggregate_diff": 0.0, "abs_aggregate_diff": 0.0, "signed_aggregate_rel": 0.0,
            "mean_signed_bias": 0.0, "positive_count": 0, "negative_count": 0, "zero_count": 0,
            "individual_failures": 0, "materiality_breached": false
        })
    }

    fn pop_scope(kind: &str, id: &str) -> Value {
        serde_json::json!({
            "scope_kind": kind, "scope_id": id, "policy_month_count": 0,
            "bom_inforce_sum": 0.0, "entries_sum": 0.0, "reinstatements_sum": 0.0,
            "deaths_sum": 0.0, "lapses_sum": 0.0, "maturities_sum": 0.0,
            "other_exits_sum": 0.0, "adjustment_sum": 0.0, "expected_eom_sum": 0.0,
            "observed_eom_sum": 0.0, "bom_active_contracts_sum": 0, "terminated_contracts_sum": 0,
            "eom_active_contracts_sum": 0, "unauthorized_residual_abs_sum": 0.0, "exception_count": 0
        })
    }

    fn pop_block_months(
        scen: usize,
        bid: &str,
        total_pm: usize,
        max_per_month: usize,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        let mut rem = total_pm;
        let mut month = 1u32;
        while rem > 0 {
            let take = rem.min(max_per_month.max(1));
            let mut bm = pop_scope("block_month", &format!("{scen}:{bid}:{month}"));
            bm["policy_month_count"] = serde_json::json!(take);
            out.push(bm);
            rem -= take;
            month += 1;
        }
        out
    }

    fn valid_json() -> Value {
        let mut m = RunManifest::new_completed(
            RID.to_string(),
            chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            "data".to_string(),
        );
        m.total_policies = 2;
        m.successful_policies = 2;
        m.blocks_processed = 1;
        m.total_transactions = 10;
        let np = NumericalPolicy::default_policy();
        let nh = np.policy_hash.clone();
        let cat = ControlCatalog::current();
        let mut v = serde_json::to_value(&m).unwrap();
        let o = v.as_object_mut().unwrap();
        o.insert("result_quality".into(), serde_json::json!("completed"));
        o.insert("publication_status".into(), serde_json::json!("eligible"));
        o.insert(
            "diagnostic_rollup".into(),
            serde_json::to_value(DiagnosticRollup::default()).unwrap(),
        );
        o.insert(
            "policy_coverage".into(),
            serde_json::to_value(PolicyCoverageSummary {
                run: cov(2),
                by_block: BTreeMap::from([("blk_a".into(), cov(2))]),
            })
            .unwrap(),
        );
        o.insert(
            "scenario_coverage".into(),
            serde_json::to_value(CoverageSummary::<u32> {
                expected_count: 1,
                completed_unique_count: 1,
                total_attempts_received: 1,
                retry_count: 0,
                retried_ids: vec![],
                missing_ids: vec![],
                duplicate_ids: vec![],
                unexpected_ids: vec![],
            })
            .unwrap(),
        );
        o.insert(
            "control_report".into(),
            serde_json::to_value(base_report(&[])).unwrap(),
        );
        o.insert(
            "assumption_dispositions".into(),
            serde_json::json!({
                "records": [{
                    "product_id": "ul_standard",
                    "basis_role": "outer_loop",
                    "effective_date": "2026-01-01",
                    "scenario_scope": "deterministic",
                    "input_key": "mortality",
                    "effective": { "source": "bundle", "value_or_ref": "std", "units": "rate" },
                    "precedence_tier": "product_default_bundle",
                    "winning_source": "bundle",
                    "disposition": "applied"
                }],
                "table_coverage": [],
                "reconciled_post_march": true
            }),
        );
        o.insert(
            "resolved_valuation_rules".into(),
            serde_json::json!({
                "ul_standard": {
                    "statutory": {
                        "rule_id": "r1", "product_id": "ul_standard", "basis": "statutory",
                        "method": "account_value", "edition": "2026.1", "assumption_set": "std",
                        "business_scope": "all_inforce", "policy_count": 2
                    }
                }
            }),
        );
        o.insert(
            "numerical_policy".into(),
            serde_json::to_value(&np).unwrap(),
        );
        o.insert("numerical_verification".into(), serde_json::json!({
            "policy_version": np.policy_version, "policy_hash": nh, "nonfinite_values_detected": 0
        }));
        let mut default_pop = pop_scope("portfolio", "all");
        default_pop["policy_month_count"] = serde_json::json!(2);
        let mut default_pop_scen = pop_scope("scenario", "0");
        default_pop_scen["policy_month_count"] = serde_json::json!(2);
        let mut default_pop_blk = pop_scope("block", "0:blk_a");
        default_pop_blk["policy_month_count"] = serde_json::json!(2);
        let mut default_pop_bm = pop_scope("block_month", "0:blk_a:1");
        default_pop_bm["policy_month_count"] = serde_json::json!(2);
        let mut default_pop_cb = zero_bias();
        default_pop_cb["sample_size"] = serde_json::json!(2);
        default_pop_cb["zero_count"] = serde_json::json!(2);
        o.insert(
            "population_verification".into(),
            serde_json::json!({
                "numerical_policy_hash": nh, "portfolio": default_pop,
                "scenarios": [default_pop_scen], "blocks": [default_pop_blk],
                "block_months": [default_pop_bm],
                "cohort_bias": default_pop_cb, "contractual_settlement_count": 0,
                "total_exception_count": 0, "exceptions_truncated": false,
                "pop01_passed": true, "pop02_passed": true, "pop03_passed": true
            }),
        );
        let mut default_av_cb = zero_bias();
        default_av_cb["sample_size"] = serde_json::json!(2);
        default_av_cb["zero_count"] = serde_json::json!(2);
        o.insert(
            "contract_value_verification".into(),
            serde_json::json!({
                "numerical_policy_hash": nh, "applicable_policies_checked": 2, "policy_month_count": 2,
                "block_scopes": [{
                    "scenario_id": 0, "block_id": "blk_a", "policy_month_count": 2,
                    "account_observations_checked": 2,
                    "closing_account_value_sum": 100.0, "closing_policy_loans_sum": 0.0,
                    "closing_side_fund_sum": 0.0, "abs_residual_sum": 0.0, "exception_count": 0
                }],
                "cohort_bias": default_av_cb, "total_exception_count": 0, "exceptions_truncated": false,
                "av01_passed": true, "av02_passed": true, "av03_passed": true
            }),
        );
        o.insert("reserve_coverage_verification".into(), serde_json::json!({
            "numerical_policy_hash": nh, "expected_units_checked": 0,
            "produced_observations_checked": 0, "block_bridges_checked": 0,
            "cohort_bias": zero_bias(), "total_exception_count": 0, "exceptions_truncated": false,
            "rsv01_passed": true, "rsv02_passed": true, "rsv03_passed": true
        }));
        o.insert(
            "asset_verification".into(),
            serde_json::json!({
                "numerical_policy_hash": nh, "holdings_checked": 0, "block_months_checked": 0,
                "portfolio_months_checked": 0, "cohort_bias": zero_bias(),
                "total_exception_count": 0, "exceptions_truncated": false,
                "ast01_passed": true, "ast02_passed": true, "ast03_passed": true
            }),
        );
        o.insert("accounting_verification".into(), serde_json::json!({
            "acc01_passed": true, "acc02_passed": true, "acc03_passed": true,
            "minor_unit_scale": 100, "expected_postable_events": 0, "expected_non_posting_events": 0,
            "matched_journal_groups": 0, "unbalanced_journals": 0, "rollforwards_checked": 0,
            "working_store_state": "unavailable", "permanent_rollup_state": "unavailable",
            "eliminations_disclosed": 0, "basis_checks": [], "total_exception_count": 0,
            "exceptions_truncated": false, "exception_counts_by_kind": {}, "exceptions": []
        }));
        o.insert("replay_provenance".into(), serde_json::json!({
            "format_version": "1", "bundle_rel_path": "runs/x.replay/bundle.json",
            "bundle_digest": "abc", "artifact_count": 1, "blob_count": 1,
            "market_input_count": 0, "computational_artifact_count": 1, "random_stream_count": 0,
            "execution_settings": {
                "run_mode": "single", "parallel": false, "asset_model": "simple",
                "gpu_attached": false, "control_catalog_version": cat.catalog_version,
                "control_catalog_hash": cat.catalog_hash,
                "numerical_policy_version": np.policy_version, "numerical_policy_hash": nh,
                "control_evidence_digest": nh
            },
            "nested_dependencies": {
                "outer_scenario_count": 1, "outer_source_kind": "single",
                "inner_mode": "none", "inner_scenario_count": 0,
                "common_random_numbers": false, "seed_derivation_formula": "none",
                "reserve_model_tier": "exact"
            },
            "output_summary": {
                "total_policies": 2, "successful_policies": 2, "failed_policies": 0,
                "total_transactions": 10, "blocks_processed": 1, "aggregate_checksum": "deadbeef"
            }
        }));
        v
    }

    fn check(v: &Value) -> ManifestAssuranceVerdict {
        verify_manifest_assurance(&serde_json::to_string(v).unwrap(), RID)
    }

    #[test]
    fn valid_and_coherent_blocked_and_research_only_pass() {
        let ok = check(&valid_json());
        assert!(ok.ok, "{:?}", ok.reason);
        assert_eq!(ok.publication_status, Some(PublicationStatus::Eligible));

        let mut blocked = valid_json();
        blocked["publication_status"] = serde_json::json!("blocked");
        blocked["control_report"] = serde_json::to_value(base_report(&[
            (
                "CFG-01",
                ControlCheckInput::Evaluate(ControlOutcome::Failed {
                    reason: "test block".into(),
                }),
            ),
            (
                "CTL-03",
                ControlCheckInput::Evaluate(ControlOutcome::Failed {
                    reason: "test block".into(),
                }),
            ),
        ]))
        .unwrap();
        let bv = check(&blocked);
        assert!(bv.ok, "{:?}", bv.reason);
        assert_eq!(bv.publication_status, Some(PublicationStatus::Blocked));

        let exc = ResearchExceptionConfig {
            actor: "actuary".into(),
            reason: "sandbox".into(),
            scope: "CFG-01".into(),
            approved_at: Utc::now(),
            allow_incomplete_distributions: false,
            allow_unsupported_assumptions: false,
            allow_relaxed_numerical_policy: false,
        };
        let mut ro = valid_json();
        ro["publication_status"] = serde_json::json!("research_only");
        ro["research_exception"] = serde_json::to_value(&exc).unwrap();
        ro["control_report"] = serde_json::to_value(base_report(&[
            (
                "CFG-01",
                ControlCheckInput::Evaluate(ControlOutcome::Failed {
                    reason: "override".into(),
                }),
            ),
            (
                "CTL-03",
                ControlCheckInput::Evaluate(ControlOutcome::Passed),
            ),
        ]))
        .unwrap();
        let rv = check(&ro);
        assert!(rv.ok, "{:?}", rv.reason);
        assert_eq!(rv.publication_status, Some(PublicationStatus::ResearchOnly));
    }

    #[test]
    fn rejects_json_type_alias_null_and_outcome_unknown_fields() {
        let raw = serde_json::to_string(&valid_json()).unwrap();
        assert!(!verify_manifest_assurance(&format!("{raw} {{}}"), RID).ok);
        assert!(
            !verify_manifest_assurance(
                &raw.replacen(
                    r#""publication_status":"eligible""#,
                    r#""publication_status":"eligible","publication_status":"blocked""#,
                    1
                ),
                RID
            )
            .ok
        );
        assert!(
            !verify_manifest_assurance(
                &raw.replacen(
                    r#""publication_status":"eligible""#,
                    r#""publication_status":"eligible","publication_ſtatus":"blocked""#,
                    1
                ),
                RID
            )
            .ok
        );
        assert!(
            !verify_manifest_assurance(
                &raw.replacen(
                    r#""catalog_hash":"#,
                    r#""catalog_ha\u017fh":"x","catalog_hash":"#,
                    1
                ),
                RID
            )
            .ok
        );

        let mut retry = valid_json();
        retry["policy_coverage"]["run"]["total_attempts_received"] = serde_json::json!(3);
        retry["policy_coverage"]["run"]["retry_count"] = serde_json::json!(1);
        retry["policy_coverage"]["run"]["retried_ids"] = serde_json::json!(["1"]);
        retry["policy_coverage"]["by_block"]["blk_a"]["total_attempts_received"] =
            serde_json::json!(3);
        retry["policy_coverage"]["by_block"]["blk_a"]["retry_count"] = serde_json::json!(1);
        retry["policy_coverage"]["by_block"]["blk_a"]["retried_ids"] = serde_json::json!([1]);
        assert!(!check(&retry).ok);

        let mut sc = valid_json();
        sc["scenario_coverage"]["retried_ids"] = serde_json::json!(["0"]);
        assert!(!check(&sc).ok);

        let mut nul = valid_json();
        nul["diagnostic_rollup"] = Value::Null;
        assert!(!check(&nul).ok);

        let mut bad_out = valid_json();
        bad_out["control_report"]["evaluations"][0]["outcome"]["extra"] = serde_json::json!(1);
        assert!(!check(&bad_out).ok);
    }

    #[test]
    fn rejects_missing_evidence_status_and_failed_policy_contradictions() {
        let mut no_pc = valid_json();
        no_pc.as_object_mut().unwrap().remove("policy_coverage");
        assert!(!check(&no_pc).ok);

        let mut no_acc = valid_json();
        no_acc
            .as_object_mut()
            .unwrap()
            .remove("accounting_verification");
        no_acc["control_report"] = serde_json::to_value(base_report(&[(
            "ACC-01",
            ControlCheckInput::Evaluate(ControlOutcome::Passed),
        )]))
        .unwrap();
        let v = check(&no_acc);
        assert!(
            !v.ok
                && v.reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("accounting_verification"),
            "{:?}",
            v.reason
        );

        let mut failed_st = valid_json();
        failed_st["status"] = serde_json::json!("failed");
        assert!(!check(&failed_st).ok);

        let mut fp = valid_json();
        fp["successful_policies"] = serde_json::json!(1);
        fp["failed_policies"] = serde_json::json!(1);
        assert!(!check(&fp).ok);

        assert!(
            !verify_manifest_assurance(
                &serde_json::to_string(&valid_json()).unwrap(),
                "99999999-2222-4333-8444-555555555555"
            )
            .ok
        );
        assert!(
            !verify_manifest_assurance(&serde_json::to_string(&valid_json()).unwrap(), "bad-uuid")
                .ok
        );
    }

    #[test]
    fn rejects_stage4_catalog_subreport_val01_and_block_bypass() {
        // 1. Catalog substitution bypassing required controls.
        let mut cat_sub = valid_json();
        let qlt01 = cat_sub["control_report"]["evaluations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["control_id"] == "QLT-01")
            .unwrap()
            .clone();
        cat_sub["control_report"] = serde_json::json!({
            "catalog_version": "bogus",
            "catalog_hash": "deadbeef",
            "summary": {
                "total_due": 1, "passed_count": 1, "failed_count": 0, "warning_count": 0,
                "not_applicable_count": 0, "not_evaluated_count": 0,
                "failed_required_count": 0, "not_evaluated_required_count": 0,
                "applicable_count": 1, "executed_applicable_count": 1,
                "passed_of_total_ratio": 1.0, "executed_of_applicable_ratio": 1.0
            },
            "advisory_disclosures": [],
            "evaluations": [qlt01]
        });
        let v1 = check(&cat_sub);
        assert!(
            !v1.ok
                && v1
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("does not match catalog"),
            "{:?}",
            v1.reason
        );

        // 2. Unknown fields inside verification sub-reports & internally-tagged status.
        let mut junk_acc = valid_json();
        junk_acc["control_report"] = serde_json::to_value(base_report(&[(
            "ACC-01",
            ControlCheckInput::Evaluate(ControlOutcome::Passed),
        )]))
        .unwrap();
        junk_acc["accounting_verification"] = serde_json::json!({
            "acc01_passed": true, "acc02_passed": true, "acc03_passed": true,
            "minor_unit_scale": 100, "expected_postable_events": 0, "expected_non_posting_events": 0,
            "matched_journal_groups": 0, "unbalanced_journals": 0, "rollforwards_checked": 0,
            "working_store_state": "unavailable", "permanent_rollup_state": "unavailable",
            "eliminations_disclosed": 0, "basis_checks": [], "total_exception_count": 0,
            "exceptions_truncated": false, "exception_counts_by_kind": {}, "exceptions": [],
            "junk": 1
        });
        assert!(!check(&junk_acc).ok);

        let mut junk_asm = valid_json();
        junk_asm["assumption_dispositions"] = serde_json::json!({
            "records": [], "table_coverage": [], "reconciled_post_march": true, "junk": 1
        });
        assert!(!check(&junk_asm).ok);

        let mut junk_tc_status = valid_json();
        junk_tc_status["assumption_dispositions"] = serde_json::json!({
            "records": [],
            "table_coverage": [{
                "product_id": "ul_standard",
                "basis_role": "outer_loop",
                "input_key": "mortality",
                "table_or_curve_id": "t",
                "required_domain": "0..100",
                "available_domain": "0..100",
                "coverage": { "status": "exact_coverage", "junk": 1 }
            }],
            "reconciled_post_march": true
        });
        assert!(!check(&junk_tc_status).ok);

        // 3. Empty nested valuation ledger {"fake":{}} with VAL-01=passed.
        let mut empty_val = valid_json();
        empty_val["control_report"] = serde_json::to_value(base_report(&[(
            "VAL-01",
            ControlCheckInput::Evaluate(ControlOutcome::Passed),
        )]))
        .unwrap();
        empty_val["resolved_valuation_rules"] = serde_json::json!({ "fake": {} });
        let v3 = check(&empty_val);
        assert!(
            !v3.ok && v3.reason.as_deref().unwrap_or("").contains("VAL-01"),
            "{:?}",
            v3.reason
        );

        // 4. Empty policy_coverage.by_block + blocks_processed=0 on 2-policy run.
        let mut no_blk = valid_json();
        no_blk["policy_coverage"]["by_block"] = serde_json::json!({});
        no_blk["blocks_processed"] = serde_json::json!(0);
        let v4 = check(&no_blk);
        assert!(
            !v4.ok && v4.reason.as_deref().unwrap_or("").contains("by_block"),
            "{:?}",
            v4.reason
        );
    }

    #[test]
    fn rejects_warning_downgrade_applicability_bypass_and_root_unknown_key() {
        // Round 2 Finding 1: AV-01/AV-03 failed booleans downgraded to warning.
        let mut warn_down = valid_json();
        warn_down["contract_value_verification"]["av01_passed"] = serde_json::json!(false);
        warn_down["contract_value_verification"]["av03_passed"] = serde_json::json!(false);
        warn_down["publication_status"] = serde_json::json!("eligible_with_disclosures");
        warn_down["control_report"] = serde_json::to_value(base_report(&[
            (
                "AV-01",
                ControlCheckInput::Evaluate(ControlOutcome::Warning {
                    reason: "downgraded".into(),
                }),
            ),
            (
                "AV-03",
                ControlCheckInput::Evaluate(ControlOutcome::Warning {
                    reason: "downgraded".into(),
                }),
            ),
        ]))
        .unwrap();
        assert!(!check(&warn_down).ok);

        // Round 2 Finding 2: AV-01..03 marked not_applicable with report deleted.
        let mut na_bypass = valid_json();
        na_bypass
            .as_object_mut()
            .unwrap()
            .remove("contract_value_verification");
        na_bypass["control_report"] = serde_json::to_value(base_report(&[
            (
                "AV-01",
                ControlCheckInput::Exclude {
                    reason: "excluded".into(),
                },
            ),
            (
                "AV-02",
                ControlCheckInput::Exclude {
                    reason: "excluded".into(),
                },
            ),
            (
                "AV-03",
                ControlCheckInput::Exclude {
                    reason: "excluded".into(),
                },
            ),
        ]))
        .unwrap();
        let v_na = check(&na_bypass);
        assert!(
            !v_na.ok
                && v_na
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("not_applicable"),
            "{:?}",
            v_na.reason
        );

        // Root unknown key rejected.
        let mut root_junk = valid_json();
        root_junk["junk"] = serde_json::json!(1);
        assert!(!check(&root_junk).ok);
    }

    #[test]
    fn rejects_contradictory_subreport_backing_evidence() {
        // Round 3 Critical: AV roll_forward_mismatch exception while av01_passed=true.
        let exc = serde_json::json!({
            "scenario_id": 0, "block_id": "blk_a", "month": 1, "policy_id": "1",
            "balance_id": "account_value", "kind": "roll_forward_mismatch",
            "expected": 100.0, "actual": 99.0, "abs_diff": 1.0, "reason": "mismatch"
        });
        let mut av_contra = valid_json();
        av_contra["contract_value_verification"]["total_exception_count"] = serde_json::json!(1);
        av_contra["contract_value_verification"]["exception_counts_by_kind"] =
            serde_json::json!({ "roll_forward_mismatch": 1 });
        av_contra["contract_value_verification"]["exceptions"] = serde_json::json!([exc.clone()]);
        av_contra["contract_value_verification"]["first_differing_event"] = exc;
        let v = check(&av_contra);
        assert!(
            !v.ok
                && v.reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("contract_value_verification"),
            "{:?}",
            v.reason
        );

        fn set_av_scope(v: &mut Value, pm: usize, av_sum: f64, res_sum: f64) {
            let pop = &mut v["population_verification"];
            pop["portfolio"]["policy_month_count"] = serde_json::json!(pm);
            pop["scenarios"][0]["policy_month_count"] = serde_json::json!(pm);
            pop["blocks"][0]["policy_month_count"] = serde_json::json!(pm);
            pop["block_months"] = serde_json::json!(pop_block_months(0, "blk_a", pm, 2));
            pop["cohort_bias"] = zero_bias();
            pop["cohort_bias"]["sample_size"] = serde_json::json!(pm);
            pop["cohort_bias"]["zero_count"] = serde_json::json!(pm);
            let av = &mut v["contract_value_verification"];
            av["applicable_policies_checked"] = serde_json::json!(1);
            av["policy_month_count"] = serde_json::json!(pm);
            av["cohort_bias"] = zero_bias();
            av["block_scopes"] = serde_json::json!([{
                "scenario_id": 0, "block_id": "blk_a", "policy_month_count": pm,
                "account_observations_checked": pm,
                "closing_account_value_sum": av_sum, "closing_policy_loans_sum": 0.0,
                "closing_side_fund_sum": 0.0, "abs_residual_sum": res_sum, "exception_count": 0
            }]);
        }

        // Sibling: AV cohort_bias materiality_breached=true while av03_passed=true.
        let mut av_bias = valid_json();
        set_av_scope(&mut av_bias, 1, 10.0, 1.0);
        av_bias["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(1);
        av_bias["contract_value_verification"]["cohort_bias"]["positive_count"] =
            serde_json::json!(1);
        av_bias["contract_value_verification"]["cohort_bias"]["max_abs_error"] =
            serde_json::json!(1.0);
        av_bias["contract_value_verification"]["cohort_bias"]["signed_aggregate_diff"] =
            serde_json::json!(1.0);
        av_bias["contract_value_verification"]["cohort_bias"]["abs_aggregate_diff"] =
            serde_json::json!(1.0);
        av_bias["contract_value_verification"]["cohort_bias"]["mean_signed_bias"] =
            serde_json::json!(1.0);
        av_bias["contract_value_verification"]["cohort_bias"]["percentiles_omitted"] =
            serde_json::json!(true);
        av_bias["contract_value_verification"]["cohort_bias"]["materiality_breached"] =
            serde_json::json!(true);
        assert!(!check(&av_bias).ok);

        // Round 4 Critical: individual_failures=5 with total_exception_count=0 and av01_passed=true.
        let mut av_ind = valid_json();
        set_av_scope(&mut av_ind, 6, 100.0, 5.0);
        let cb = &mut av_ind["contract_value_verification"]["cohort_bias"];
        cb["sample_size"] = serde_json::json!(6);
        cb["positive_count"] = serde_json::json!(5);
        cb["zero_count"] = serde_json::json!(1);
        cb["individual_failures"] = serde_json::json!(5);
        cb["max_abs_error"] = serde_json::json!(1.0);
        cb["signed_aggregate_diff"] = serde_json::json!(5.0);
        cb["abs_aggregate_diff"] = serde_json::json!(5.0);
        cb["mean_signed_bias"] = serde_json::json!(5.0 / 6.0);
        cb["percentiles_omitted"] = serde_json::json!(true);
        let vi = check(&av_ind);
        assert!(
            !vi.ok
                && vi
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("individual_failures"),
            "{:?}",
            vi.reason
        );

        // Round 5 Critical: signed_aggregate_rel breach with abs_aggregate_diff below limit.
        let mut av_rel = valid_json();
        set_av_scope(&mut av_rel, 100, 100.0, 0.0001);
        let cb = &mut av_rel["contract_value_verification"]["cohort_bias"];
        cb["sample_size"] = serde_json::json!(100);
        cb["positive_count"] = serde_json::json!(1);
        cb["zero_count"] = serde_json::json!(99);
        cb["max_abs_error"] = serde_json::json!(0.0001);
        cb["signed_aggregate_diff"] = serde_json::json!(0.0001);
        cb["abs_aggregate_diff"] = serde_json::json!(0.0001);
        cb["mean_signed_bias"] = serde_json::json!(0.0001 / 100.0);
        cb["signed_aggregate_rel"] = serde_json::json!(0.0076);
        cb["percentiles_omitted"] = serde_json::json!(true);
        cb["materiality_breached"] = serde_json::json!(false);
        let vr = check(&av_rel);
        assert!(
            !vr.ok
                && vr
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("max_signed_aggregate_rel"),
            "{:?}",
            vr.reason
        );

        // Round 5 Critical: inconsistent mean_signed_bias rejected.
        let mut av_mean_bad = valid_json();
        set_av_scope(&mut av_mean_bad, 10, 100.0, 0.0001);
        let cb = &mut av_mean_bad["contract_value_verification"]["cohort_bias"];
        cb["sample_size"] = serde_json::json!(10);
        cb["positive_count"] = serde_json::json!(1);
        cb["zero_count"] = serde_json::json!(9);
        cb["max_abs_error"] = serde_json::json!(0.0001);
        cb["signed_aggregate_diff"] = serde_json::json!(0.0001);
        cb["abs_aggregate_diff"] = serde_json::json!(0.0001);
        cb["mean_signed_bias"] = serde_json::json!(0.225);
        cb["percentiles_omitted"] = serde_json::json!(true);
        cb["materiality_breached"] = serde_json::json!(false);
        let vm = check(&av_mean_bad);
        assert!(
            !vm.ok
                && vm
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("mean_signed_bias"),
            "{:?}",
            vm.reason
        );

        // Round 5 Critical: consistent mean_signed_bias exceeding max_mean_signed_bias (1e-6).
        let mut av_mean_lim = valid_json();
        set_av_scope(&mut av_mean_lim, 1, 100.0, 1e-4);
        let cb = &mut av_mean_lim["contract_value_verification"]["cohort_bias"];
        cb["sample_size"] = serde_json::json!(1);
        cb["positive_count"] = serde_json::json!(1);
        cb["max_abs_error"] = serde_json::json!(1e-4);
        cb["signed_aggregate_diff"] = serde_json::json!(1e-4);
        cb["abs_aggregate_diff"] = serde_json::json!(1e-4);
        cb["mean_signed_bias"] = serde_json::json!(1e-4);
        cb["percentiles_omitted"] = serde_json::json!(true);
        cb["materiality_breached"] = serde_json::json!(false);
        let vml = check(&av_mean_lim);
        assert!(
            !vml.ok
                && vml
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("max_mean_signed_bias"),
            "{:?}",
            vml.reason
        );

        // Round 5 Critical: max_directional_fraction breach.
        let dir_cb = CohortBiasSummary {
            cohort_id: "all".into(),
            sample_size: 10,
            max_abs_error: 1e-9,
            p50_abs_error: 0.0,
            p95_abs_error: 0.0,
            p99_abs_error: 0.0,
            signed_aggregate_diff: 1e-9,
            abs_aggregate_diff: 1e-9,
            signed_aggregate_rel: 0.0,
            mean_signed_bias: 1e-10,
            positive_count: 10,
            negative_count: 0,
            zero_count: 0,
            worst_record_id: None,
            individual_failures: 0,
            materiality_breached: false,
            breach_reasons: Vec::new(),
            percentiles_omitted: true,
            reference_abs_sum: None,
            signed_aggregate_rel_omitted: false,
            worst_scenario: None,
        };
        let dir_rule = MaterialityRule {
            max_signed_aggregate_diff: None,
            max_signed_aggregate_rel: None,
            max_mean_signed_bias: None,
            max_directional_fraction: Some(0.8),
        };
        let strict_opts = BiasCheckOpts {
            check_mean_bias: true,
            exact_abs_agg: true,
            is_single_scenario_bias: true,
        };
        let dir_err = validate_cohort_bias(&dir_cb, "test", Some(0), strict_opts, Some(&dir_rule))
            .unwrap_err();
        assert!(dir_err.contains("max_directional_fraction"), "{dir_err}");

        // Round 6 Critical: same-sign positive errors cannot sum below max_abs_error.
        let r6_cb = CohortBiasSummary {
            cohort_id: "all".into(),
            sample_size: 6,
            max_abs_error: 0.6908197413084949,
            p50_abs_error: 0.0,
            p95_abs_error: 0.0,
            p99_abs_error: 0.0,
            signed_aggregate_diff: 1e-10,
            abs_aggregate_diff: 1e-10,
            signed_aggregate_rel: 1e-10,
            mean_signed_bias: 1e-10 / 6.0,
            positive_count: 6,
            negative_count: 0,
            zero_count: 0,
            worst_record_id: None,
            individual_failures: 0,
            materiality_breached: false,
            breach_reasons: Vec::new(),
            percentiles_omitted: true,
            reference_abs_sum: None,
            signed_aggregate_rel_omitted: false,
            worst_scenario: None,
        };
        let r6_err = validate_cohort_bias(&r6_cb, "test", Some(0), strict_opts, None).unwrap_err();
        assert!(r6_err.contains("only positive errors"), "{r6_err}");

        // Same-sign negative errors cannot have aggregate magnitude below max_abs_error.
        let r6_neg = CohortBiasSummary {
            signed_aggregate_diff: -1e-10,
            abs_aggregate_diff: 1e-10,
            mean_signed_bias: -1e-10 / 6.0,
            max_abs_error: 0.5,
            positive_count: 0,
            negative_count: 6,
            ..r6_cb.clone()
        };
        let r6n_err =
            validate_cohort_bias(&r6_neg, "test", Some(0), strict_opts, None).unwrap_err();
        assert!(r6n_err.contains("only negative errors"), "{r6n_err}");

        // Non-omitted percentiles on all-positive single-scenario cohort cannot report p99=0.
        let pct_bad = CohortBiasSummary {
            max_abs_error: 0.5,
            signed_aggregate_diff: 1.0,
            abs_aggregate_diff: 1.0,
            mean_signed_bias: 1.0 / 6.0,
            percentiles_omitted: false,
            ..r6_cb
        };
        let pct_err =
            validate_cohort_bias(&pct_bad, "test", Some(0), strict_opts, None).unwrap_err();
        assert!(pct_err.contains("p50_abs_error"), "{pct_err}");

        // block_scopes.abs_residual_sum cannot be smaller than cohort_bias.max_abs_error.
        let mut av_res = valid_json();
        set_av_scope(&mut av_res, 1, 100.0, 0.0);
        let cb = &mut av_res["contract_value_verification"]["cohort_bias"];
        cb["sample_size"] = serde_json::json!(1);
        cb["positive_count"] = serde_json::json!(1);
        cb["max_abs_error"] = serde_json::json!(0.5);
        cb["signed_aggregate_diff"] = serde_json::json!(0.5);
        cb["abs_aggregate_diff"] = serde_json::json!(0.5);
        cb["mean_signed_bias"] = serde_json::json!(0.5);
        cb["percentiles_omitted"] = serde_json::json!(true);
        cb["materiality_breached"] = serde_json::json!(true);
        av_res["contract_value_verification"]["av03_passed"] = serde_json::json!(false);
        let res_err = check(&av_res);
        assert!(
            !res_err.ok
                && res_err
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("abs_residual_sum"),
            "{:?}",
            res_err.reason
        );

        // Round 5 High: AV-02 continuity_gap exceptions cannot back individual_failures=5.
        let mut av_reclass = valid_json();
        set_av_scope(&mut av_reclass, 6, 100.0, 5.0);
        let cg_exc = serde_json::json!({
            "scenario_id": 0, "block_id": "blk_a", "month": 1, "policy_id": "1",
            "balance_id": "account_value", "kind": "continuity_gap",
            "expected": 100.0, "actual": 99.0, "abs_diff": 1.0, "reason": "gap"
        });
        av_reclass["contract_value_verification"]["total_exception_count"] = serde_json::json!(5);
        av_reclass["contract_value_verification"]["exception_counts_by_kind"] =
            serde_json::json!({ "continuity_gap": 5 });
        av_reclass["contract_value_verification"]["exceptions"] = serde_json::json!([
            cg_exc.clone(),
            cg_exc.clone(),
            cg_exc.clone(),
            cg_exc.clone(),
            cg_exc.clone()
        ]);
        av_reclass["contract_value_verification"]["first_differing_event"] = cg_exc;
        av_reclass["contract_value_verification"]["av01_passed"] = serde_json::json!(true);
        av_reclass["contract_value_verification"]["av02_passed"] = serde_json::json!(false);
        let cb = &mut av_reclass["contract_value_verification"]["cohort_bias"];
        cb["sample_size"] = serde_json::json!(6);
        cb["positive_count"] = serde_json::json!(5);
        cb["zero_count"] = serde_json::json!(1);
        cb["individual_failures"] = serde_json::json!(5);
        cb["max_abs_error"] = serde_json::json!(1.0);
        cb["signed_aggregate_diff"] = serde_json::json!(5.0);
        cb["abs_aggregate_diff"] = serde_json::json!(5.0);
        cb["mean_signed_bias"] = serde_json::json!(5.0 / 6.0);
        cb["percentiles_omitted"] = serde_json::json!(true);
        cb["materiality_breached"] = serde_json::json!(true);
        av_reclass["contract_value_verification"]["av03_passed"] = serde_json::json!(false);
        let vrc = check(&av_reclass);
        assert!(
            !vrc.ok
                && vrc
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("backing bias exception count (0)"),
            "{:?}",
            vrc.reason
        );

        // Issue #864: reinsurance_reconciliation now passes sok/net_ok, so zero errors/exceptions
        // with individual_failures > 0 must be rejected.
        let rei_cb = CohortBiasSummary {
            cohort_id: "reinsurance".into(),
            sample_size: 2,
            max_abs_error: 0.0,
            p50_abs_error: 0.0,
            p95_abs_error: 0.0,
            p99_abs_error: 0.0,
            signed_aggregate_diff: 0.0,
            abs_aggregate_diff: 0.0,
            signed_aggregate_rel: 0.0,
            mean_signed_bias: 0.0,
            positive_count: 0,
            negative_count: 0,
            zero_count: 2,
            worst_record_id: None,
            individual_failures: 2,
            materiality_breached: false,
            breach_reasons: Vec::new(),
            percentiles_omitted: false,
            reference_abs_sum: None,
            signed_aggregate_rel_omitted: false,
            worst_scenario: None,
        };
        assert!(
            validate_cohort_bias(
                &rei_cb,
                "reinsurance_verification",
                Some(0),
                strict_opts,
                None
            )
            .is_err()
        );
        let rei_cb_nonzero = CohortBiasSummary {
            max_abs_error: 1.0,
            signed_aggregate_diff: 1.0,
            abs_aggregate_diff: 1.0,
            mean_signed_bias: 0.5,
            positive_count: 1,
            zero_count: 1,
            individual_failures: 1,
            percentiles_omitted: true,
            ..rei_cb
        };
        assert!(
            validate_cohort_bias(
                &rei_cb_nonzero,
                "reinsurance_verification",
                Some(0),
                strict_opts,
                None
            )
            .is_err()
        );

        // Round 4 High: truncated=true miscounting retained roll_forward_mismatch as continuity_gap.
        let mut av_trunc = valid_json();
        av_trunc["contract_value_verification"]["exceptions_truncated"] = serde_json::json!(true);
        av_trunc["contract_value_verification"]["total_exception_count"] = serde_json::json!(11);
        av_trunc["contract_value_verification"]["exception_counts_by_kind"] =
            serde_json::json!({ "continuity_gap": 11 });
        let t_exc = serde_json::json!({
            "scenario_id": 0, "block_id": "blk_a", "month": 1, "policy_id": "1",
            "balance_id": "account_value", "kind": "roll_forward_mismatch",
            "expected": 100.0, "actual": 99.0, "abs_diff": 1.0, "reason": "mismatch"
        });
        av_trunc["contract_value_verification"]["exceptions"] = serde_json::json!([t_exc.clone()]);
        av_trunc["contract_value_verification"]["first_differing_event"] = t_exc;
        let vt = check(&av_trunc);
        assert!(
            !vt.ok && vt.reason.as_deref().unwrap_or("").contains("undercounts"),
            "{:?}",
            vt.reason
        );

        // Sibling: block_scopes exception_count=3 with total_exception_count=0.
        let mut av_scope = valid_json();
        set_av_scope(&mut av_scope, 1, 0.0, 1.0);
        av_scope["contract_value_verification"]["block_scopes"][0]["exception_count"] =
            serde_json::json!(3);
        assert!(!check(&av_scope).ok);

        // Round 7 Critical: empty AV cohort_bias (sample_size=0) with retained account-value evidence.
        let mut av_empty_cb = valid_json();
        set_av_scope(&mut av_empty_cb, 6, 177.8498, 1.3529);
        av_empty_cb["contract_value_verification"]["applicable_policies_checked"] =
            serde_json::json!(2);
        let vr7 = check(&av_empty_cb);
        assert!(
            !vr7.ok
                && vr7
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("empty cohort_bias"),
            "{:?}",
            vr7.reason
        );

        // Round 8 Critical (a): sample_size=1, zero_count=1 with retained policy_month_count=6 and abs_residual_sum=1.3529.
        let mut av_r8a = valid_json();
        set_av_scope(&mut av_r8a, 6, 177.8498, 1.3529);
        av_r8a["contract_value_verification"]["applicable_policies_checked"] = serde_json::json!(2);
        let cb8a = &mut av_r8a["contract_value_verification"]["cohort_bias"];
        cb8a["sample_size"] = serde_json::json!(1);
        cb8a["zero_count"] = serde_json::json!(1);
        let vr8a = check(&av_r8a);
        assert!(
            !vr8a.ok
                && vr8a
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("account_observations_checked"),
            "{:?}",
            vr8a.reason
        );

        // Round 8 Critical (b): abs_residual_sum=0.0 isolates sample_size < account_observations_checked.
        let mut av_r8b = valid_json();
        set_av_scope(&mut av_r8b, 6, 177.8498, 0.0);
        av_r8b["contract_value_verification"]["applicable_policies_checked"] = serde_json::json!(2);
        let cb8b = &mut av_r8b["contract_value_verification"]["cohort_bias"];
        cb8b["sample_size"] = serde_json::json!(2);
        cb8b["zero_count"] = serde_json::json!(2);
        let vr8b = check(&av_r8b);
        assert!(
            !vr8b.ok
                && vr8b
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("account_observations_checked"),
            "{:?}",
            vr8b.reason
        );

        // Round 8 Critical (c): sample_size=6 with max_abs_error=1e-10 cannot back abs_residual_sum=1.3529.
        let mut av_r8c = valid_json();
        set_av_scope(&mut av_r8c, 6, 177.8498, 1.3529);
        av_r8c["contract_value_verification"]["applicable_policies_checked"] = serde_json::json!(2);
        let cb8c = &mut av_r8c["contract_value_verification"]["cohort_bias"];
        cb8c["sample_size"] = serde_json::json!(6);
        cb8c["zero_count"] = serde_json::json!(5);
        cb8c["positive_count"] = serde_json::json!(1);
        cb8c["max_abs_error"] = serde_json::json!(1e-10);
        cb8c["signed_aggregate_diff"] = serde_json::json!(1e-10);
        cb8c["abs_aggregate_diff"] = serde_json::json!(1e-10);
        cb8c["mean_signed_bias"] = serde_json::json!(1e-10 / 6.0);
        cb8c["percentiles_omitted"] = serde_json::json!(true);
        let vr8c = check(&av_r8c);
        assert!(
            !vr8c.ok
                && vr8c
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("abs_residual_sum"),
            "{:?}",
            vr8c.reason
        );

        // Round 9 Critical: nonzero closing_policy_loans_sum must not bypass completeness or residual checks.
        let mut av_r9a = av_r8a;
        av_r9a["contract_value_verification"]["block_scopes"][0]["closing_policy_loans_sum"] =
            serde_json::json!(1.0);
        let vr9a = check(&av_r9a);
        assert!(
            !vr9a.ok
                && vr9a
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("account_observations_checked"),
            "{:?}",
            vr9a.reason
        );

        let mut av_r9b = av_r8c;
        av_r9b["contract_value_verification"]["block_scopes"][0]["closing_policy_loans_sum"] =
            serde_json::json!(1.0);
        let vr9b = check(&av_r9b);
        assert!(
            !vr9b.ok
                && vr9b
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("abs_residual_sum"),
            "{:?}",
            vr9b.reason
        );

        // Stage 4 Round 10 / Stage 5 Blocker 1: AV policy_month_count inflated past POP.
        let mut av_r10a = valid_json();
        set_av_scope(&mut av_r10a, 6, 177.8498, 1.3529);
        av_r10a["contract_value_verification"]["applicable_policies_checked"] =
            serde_json::json!(2);
        av_r10a["contract_value_verification"]["policy_month_count"] =
            serde_json::json!(1_000_000_000);
        av_r10a["contract_value_verification"]["block_scopes"][0]["policy_month_count"] =
            serde_json::json!(1_000_000_000);
        av_r10a["contract_value_verification"]["block_scopes"][0]["account_observations_checked"] =
            serde_json::json!(1_000_000_000);
        av_r10a["contract_value_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(1_000_000_000);
        av_r10a["contract_value_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(1_000_000_000);
        let vr10a = check(&av_r10a);
        assert!(
            !vr10a.ok
                && vr10a
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("population_verification.portfolio.policy_month_count"),
            "{:?}",
            vr10a.reason
        );

        // Stage 4 Round 10 / Stage 5 Blocker 2: inflated loan balance rejected with zero exceptions.
        let mut av_r10b = valid_json();
        set_av_scope(&mut av_r10b, 6, 177.8498, 1.3529);
        av_r10b["contract_value_verification"]["applicable_policies_checked"] =
            serde_json::json!(2);
        av_r10b["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(6);
        av_r10b["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(6);
        av_r10b["contract_value_verification"]["block_scopes"][0]["closing_policy_loans_sum"] =
            serde_json::json!(1e12);
        let vr10b = check(&av_r10b);
        assert!(
            !vr10b.ok
                && vr10b
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("abs_residual_sum"),
            "{:?}",
            vr10b.reason
        );

        // Stage 4 Round 11 regression: legitimate PAR_WL loan balance exceeding AV passes.
        let mut par_wl_ok = valid_json();
        set_av_scope(&mut par_wl_ok, 30, 231_069.677856957, 6.394884621840902e-11);
        par_wl_ok["contract_value_verification"]["applicable_policies_checked"] =
            serde_json::json!(2);
        par_wl_ok["contract_value_verification"]["block_scopes"][0]["closing_policy_loans_sum"] =
            serde_json::json!(385_958.65980269696);
        let cb_pwl = &mut par_wl_ok["contract_value_verification"]["cohort_bias"];
        cb_pwl["sample_size"] = serde_json::json!(30);
        cb_pwl["positive_count"] = serde_json::json!(1);
        cb_pwl["zero_count"] = serde_json::json!(29);
        cb_pwl["max_abs_error"] = serde_json::json!(6.394884621840902e-11);
        cb_pwl["signed_aggregate_diff"] = serde_json::json!(6.394884621840902e-11);
        cb_pwl["abs_aggregate_diff"] = serde_json::json!(6.394884621840902e-11);
        cb_pwl["mean_signed_bias"] = serde_json::json!(6.394884621840902e-11 / 30.0);
        cb_pwl["percentiles_omitted"] = serde_json::json!(true);
        let vp_ok = check(&par_wl_ok);
        assert!(vp_ok.ok, "unexpected failure: {:?}", vp_ok.reason);

        // Stage 4 Round 11 non-blocking concern: unknown metric_id in series_reports rejected.
        let mut nv_unk = valid_json();
        let nh_unk = nv_unk["numerical_policy"]["policy_hash"].clone();
        let pv_unk = nv_unk["numerical_policy"]["policy_version"].clone();
        nv_unk["numerical_verification"]["series_reports"] = serde_json::json!([{
            "metric_id": "bogus_metric",
            "policy_version": pv_unk,
            "policy_hash": nh_unk,
            "individual_failures": 0,
            "cohort_summaries": {},
            "portfolio_summary": zero_bias(),
            "passed": true
        }]);
        let v_unk = check(&nv_unk);
        assert!(
            !v_unk.ok
                && v_unk
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("unknown metric_id 'bogus_metric'"),
            "{:?}",
            v_unk.reason
        );

        // Stage 5 Blocker 3: AV sample_size > 2 * policy_month_count rejected.
        let mut av_s5_cap = valid_json();
        set_av_scope(&mut av_s5_cap, 6, 177.8498, 0.0);
        av_s5_cap["contract_value_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(13);
        av_s5_cap["contract_value_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(13);
        let vs5c = check(&av_s5_cap);
        assert!(
            !vs5c.ok
                && vs5c
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("2 * policy_month_count"),
            "{:?}",
            vs5c.reason
        );

        // Stage 4 Round 12: partially applicable portfolio still enforces av_block_pm completeness.
        let mut av_r12 = valid_json();
        av_r12["blocks_processed"] = serde_json::json!(2);
        av_r12["replay_provenance"]["output_summary"]["blocks_processed"] = serde_json::json!(2);
        av_r12["policy_coverage"]["by_block"] =
            serde_json::to_value(BTreeMap::from([("blk_wl", cov(1)), ("blk_par", cov(1))]))
                .unwrap();
        av_r12["population_verification"]["portfolio"]["policy_month_count"] = serde_json::json!(6);
        av_r12["population_verification"]["scenarios"][0]["policy_month_count"] =
            serde_json::json!(6);
        let mut r12_wl = pop_scope("block", "0:blk_wl");
        r12_wl["policy_month_count"] = serde_json::json!(3);
        let mut r12_par = pop_scope("block", "0:blk_par");
        r12_par["policy_month_count"] = serde_json::json!(3);
        let mut r12_bms = pop_block_months(0, "blk_wl", 3, 1);
        r12_bms.extend(pop_block_months(0, "blk_par", 3, 1));
        av_r12["population_verification"]["blocks"] = serde_json::json!([r12_wl, r12_par]);
        av_r12["population_verification"]["block_months"] = serde_json::json!(r12_bms);
        av_r12["population_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(6);
        av_r12["population_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(6);
        let av12 = &mut av_r12["contract_value_verification"];
        av12["applicable_policies_checked"] = serde_json::json!(1);
        av12["policy_month_count"] = serde_json::json!(6);
        av12["block_scopes"] = serde_json::json!([
            {
                "scenario_id": 0, "block_id": "blk_wl", "policy_month_count": 3,
                "account_observations_checked": 0,
                "closing_account_value_sum": 0.0, "closing_policy_loans_sum": 0.0,
                "closing_side_fund_sum": 0.0, "abs_residual_sum": 0.0, "exception_count": 0
            },
            {
                "scenario_id": 0, "block_id": "blk_par", "policy_month_count": 3,
                "account_observations_checked": 3,
                "closing_account_value_sum": 100.0, "closing_policy_loans_sum": 0.0,
                "closing_side_fund_sum": 0.0, "abs_residual_sum": 0.0, "exception_count": 0
            }
        ]);
        av12["cohort_bias"]["sample_size"] = serde_json::json!(2);
        av12["cohort_bias"]["zero_count"] = serde_json::json!(2);
        let vr12_bad = check(&av_r12);
        assert!(
            !vr12_bad.ok
                && vr12_bad
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("account_observations_checked (3)"),
            "{:?}",
            vr12_bad.reason
        );
        av_r12["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(3);
        av_r12["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(3);
        let vr12_ok = check(&av_r12);
        assert!(vr12_ok.ok, "unexpected failure: {:?}", vr12_ok.reason);

        // Stage 4 Round 13: dual-account ISWL block requires 2 * policy_month_count observations.
        let mut av_r13 = valid_json();
        set_av_scope(&mut av_r13, 4, 100.0, 0.0);
        av_r13["contract_value_verification"]["block_scopes"][0]["account_observations_checked"] =
            serde_json::json!(8);
        av_r13["contract_value_verification"]["block_scopes"][0]["closing_side_fund_sum"] =
            serde_json::json!(100.0);
        av_r13["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(7);
        av_r13["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(7);
        let vr13_bad = check(&av_r13);
        assert!(
            !vr13_bad.ok
                && vr13_bad
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("account_observations_checked (8)"),
            "{:?}",
            vr13_bad.reason
        );
        av_r13["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(8);
        av_r13["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(8);
        let vr13_ok = check(&av_r13);
        assert!(vr13_ok.ok, "unexpected failure: {:?}", vr13_ok.reason);

        // Zero-balance ISWL: both closing balances are 0.0, exact account_observations_checked=2 required.
        let mut av_zero_iswl = valid_json();
        set_av_scope(&mut av_zero_iswl, 1, 0.0, 0.0);
        av_zero_iswl["contract_value_verification"]["block_scopes"][0]["account_observations_checked"] =
            serde_json::json!(2);
        av_zero_iswl["contract_value_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(2);
        av_zero_iswl["contract_value_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(2);
        assert!(
            check(&av_zero_iswl).ok,
            "unexpected failure: {:?}",
            check(&av_zero_iswl).reason
        );
        av_zero_iswl["contract_value_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(1);
        av_zero_iswl["contract_value_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(1);
        let vz_bad = check(&av_zero_iswl);
        assert!(
            !vz_bad.ok
                && vz_bad
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("account_observations_checked (2)"),
            "{:?}",
            vz_bad.reason
        );

        // Missing account_observations_checked field in raw JSON must be rejected.
        let mut av_missing_obs = valid_json();
        set_av_scope(&mut av_missing_obs, 1, 0.0, 0.0);
        av_missing_obs["contract_value_verification"]["block_scopes"][0]
            .as_object_mut()
            .unwrap()
            .remove("account_observations_checked");
        let v_miss = check(&av_missing_obs);
        assert!(
            !v_miss.ok
                && v_miss
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("missing required account_observations_checked"),
            "{:?}",
            v_miss.reason
        );

        // Negative-balance ISWL/GUL: signed side fund < 0 with floored AV=0 still requires all 6 observations.
        let mut av_neg = valid_json();
        set_av_scope(&mut av_neg, 3, 0.0, 0.0);
        av_neg["contract_value_verification"]["block_scopes"][0]["closing_side_fund_sum"] =
            serde_json::json!(-500.0);
        av_neg["contract_value_verification"]["block_scopes"][0]["account_observations_checked"] =
            serde_json::json!(6);
        av_neg["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(6);
        av_neg["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(6);
        assert!(
            check(&av_neg).ok,
            "unexpected failure: {:?}",
            check(&av_neg).reason
        );
        av_neg["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(3);
        av_neg["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(3);
        let v_neg_bad = check(&av_neg);
        assert!(
            !v_neg_bad.ok
                && v_neg_bad
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("account_observations_checked (6)"),
            "{:?}",
            v_neg_bad.reason
        );

        // Per-block non-zero balance undercount: both AV and side fund non-zero across 4 months require >= 8.
        let mut av_blk_under = valid_json();
        set_av_scope(&mut av_blk_under, 4, 100.0, 0.0);
        av_blk_under["contract_value_verification"]["block_scopes"][0]["closing_side_fund_sum"] =
            serde_json::json!(100.0);
        av_blk_under["contract_value_verification"]["block_scopes"][0]["account_observations_checked"] =
            serde_json::json!(4);
        av_blk_under["contract_value_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(4);
        av_blk_under["contract_value_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(4);
        let v_under = check(&av_blk_under);
        assert!(
            !v_under.ok
                && v_under
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("minimum implied by non-zero balances (8)"),
            "{:?}",
            v_under.reason
        );

        // Stage 5 Nit 1: numerical_verification.series_reports validated via validate_cohort_bias.
        let mut nv_series = valid_json();
        let nh = nv_series["numerical_policy"]["policy_hash"].clone();
        let pv = nv_series["numerical_policy"]["policy_version"].clone();
        nv_series["numerical_verification"]["series_reports"] = serde_json::json!([{
            "metric_id": "account_value",
            "policy_version": pv,
            "policy_hash": nh,
            "individual_failures": 0,
            "cohort_summaries": {},
            "portfolio_summary": {
                "cohort_id": "all", "sample_size": 1,
                "max_abs_error": 1.0, "p50_abs_error": 0.0, "p95_abs_error": 0.0, "p99_abs_error": 0.0,
                "signed_aggregate_diff": 1.0, "abs_aggregate_diff": 1.0, "signed_aggregate_rel": 0.0,
                "mean_signed_bias": 1.0, "positive_count": 1, "negative_count": 0, "zero_count": 0,
                "individual_failures": 0, "materiality_breached": false, "percentiles_omitted": true
            },
            "passed": true
        }]);
        let vnv = check(&nv_series);
        assert!(
            !vnv.ok
                && vnv
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("series_reports[account_value].portfolio"),
            "{:?}",
            vnv.reason
        );

        // Stage 5 Nit 2: intra-list duplicate ID in CoverageSummary::validate_terminal rejected.
        let mut dup_miss = valid_json();
        dup_miss["policy_coverage"]["run"]["completed_unique_count"] = serde_json::json!(0);
        dup_miss["policy_coverage"]["run"]["missing_ids"] = serde_json::json!(["p1", "p1"]);
        let vdm = check(&dup_miss);
        assert!(
            !vdm.ok
                && vdm
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("repeated in missing_ids and missing_ids"),
            "{:?}",
            vdm.reason
        );

        // Round 7 siblings: empty cohort_bias with non-zero scope/event counts.
        let mut pop_empty_cb = valid_json();
        pop_empty_cb["population_verification"]["portfolio"]["policy_month_count"] =
            serde_json::json!(6);
        pop_empty_cb["population_verification"]["cohort_bias"] = zero_bias();
        let vp7 = check(&pop_empty_cb);
        assert!(
            !vp7.ok
                && vp7
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("portfolio.policy_month_count"),
            "{:?}",
            vp7.reason
        );

        // Stage 5 Blocker: hollow POP and AV reports with completed_unique_count=2.
        let mut hollow_both = valid_json();
        hollow_both["population_verification"]["portfolio"]["policy_month_count"] =
            serde_json::json!(0);
        hollow_both["population_verification"]["scenarios"] = serde_json::json!([]);
        hollow_both["population_verification"]["blocks"] = serde_json::json!([]);
        hollow_both["population_verification"]["block_months"] = serde_json::json!([]);
        hollow_both["population_verification"]["cohort_bias"] = zero_bias();
        hollow_both["contract_value_verification"]["applicable_policies_checked"] =
            serde_json::json!(0);
        hollow_both["contract_value_verification"]["policy_month_count"] = serde_json::json!(0);
        hollow_both["contract_value_verification"]["block_scopes"] = serde_json::json!([]);
        hollow_both["contract_value_verification"]["cohort_bias"] = zero_bias();
        let vh_both = check(&hollow_both);
        assert!(
            !vh_both.ok
                && vh_both
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("population_verification.portfolio.policy_month_count is 0"),
            "{:?}",
            vh_both.reason
        );

        // Stage 5 Blocker: non-zero POP with hollow AV (policy_month_count=0, empty block_scopes).
        let mut hollow_av = valid_json();
        hollow_av["contract_value_verification"]["applicable_policies_checked"] =
            serde_json::json!(0);
        hollow_av["contract_value_verification"]["policy_month_count"] = serde_json::json!(0);
        hollow_av["contract_value_verification"]["block_scopes"] = serde_json::json!([]);
        hollow_av["contract_value_verification"]["cohort_bias"] = zero_bias();
        let vh_av = check(&hollow_av);
        assert!(
            !vh_av.ok
                && vh_av
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("contract_value_verification.policy_month_count is 0"),
            "{:?}",
            vh_av.reason
        );

        // Stage 5 Blocker: non-zero POP (6) with strictly smaller non-zero AV (2).
        let mut av_lt_pop = valid_json();
        av_lt_pop["population_verification"]["portfolio"]["policy_month_count"] =
            serde_json::json!(6);
        av_lt_pop["population_verification"]["scenarios"][0]["policy_month_count"] =
            serde_json::json!(6);
        av_lt_pop["population_verification"]["blocks"][0]["policy_month_count"] =
            serde_json::json!(6);
        av_lt_pop["population_verification"]["block_months"] =
            serde_json::json!(pop_block_months(0, "blk_a", 6, 2));
        av_lt_pop["population_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(6);
        av_lt_pop["population_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(6);
        let v_lt = check(&av_lt_pop);
        assert!(
            !v_lt.ok
                && v_lt
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("!= population_verification.portfolio.policy_month_count (6)"),
            "{:?}",
            v_lt.reason
        );

        // Stage 4 Round 15: duplicate AV (scenario_id, block_id) concealing missing block.
        let mut av_dup_blk = av_r12.clone();
        av_dup_blk["contract_value_verification"]["block_scopes"][0]["block_id"] =
            serde_json::json!("blk_par");
        let v_dup_blk = check(&av_dup_blk);
        assert!(
            !v_dup_blk.ok
                && v_dup_blk
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("duplicate scope"),
            "{:?}",
            v_dup_blk.reason
        );

        // Stage 4 Round 15: per-block AV policy_month_count mismatch vs POP (same total 6).
        let mut av_blk_shift = av_r12.clone();
        av_blk_shift["contract_value_verification"]["block_scopes"][0]["policy_month_count"] =
            serde_json::json!(2);
        av_blk_shift["contract_value_verification"]["block_scopes"][1]["policy_month_count"] =
            serde_json::json!(4);
        av_blk_shift["contract_value_verification"]["block_scopes"][1]["account_observations_checked"] =
            serde_json::json!(4);
        av_blk_shift["contract_value_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(4);
        av_blk_shift["contract_value_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(4);
        let v_blk_shift = check(&av_blk_shift);
        assert!(
            !v_blk_shift.ok
                && v_blk_shift
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("does not match population_verification.blocks"),
            "{:?}",
            v_blk_shift.reason
        );

        // Sibling: duplicate scope_id in population_verification.blocks.
        let mut pop_dup_blk = av_r12.clone();
        pop_dup_blk["population_verification"]["blocks"][0]["scope_id"] =
            serde_json::json!("0:blk_par");
        let v_pop_dup = check(&pop_dup_blk);
        assert!(
            !v_pop_dup.ok
                && v_pop_dup
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("duplicate scope_id"),
            "{:?}",
            v_pop_dup.reason
        );

        // Stage 4 Round 16: contradictory scenario identities across POP/AV hierarchy.
        // (a) blocks[0] + AV.block_scopes[0] scenario 0 -> 9 while scenarios & block_months stay 0.
        let mut scen_blk_av = av_r12.clone();
        scen_blk_av["population_verification"]["blocks"][0]["scope_id"] =
            serde_json::json!("9:blk_wl");
        scen_blk_av["contract_value_verification"]["block_scopes"][0]["scenario_id"] =
            serde_json::json!(9);
        let vs_ba = check(&scen_blk_av);
        assert!(
            !vs_ba.ok
                && vs_ba
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("does not match population_verification.scenarios"),
            "{:?}",
            vs_ba.reason
        );

        // (b) scenarios[0] changed 0 -> 9 while blocks stay 0 (caught by single-run guard, and by
        // blocks-vs-scenarios reconciliation when outer_source_kind != "single").
        let mut scen_only = av_r12.clone();
        scen_only["population_verification"]["scenarios"][0]["scope_id"] = serde_json::json!("9");
        let vs_o = check(&scen_only);
        assert!(
            !vs_o.ok
                && vs_o
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("non-zero scenario_id 9 for single deterministic run"),
            "{:?}",
            vs_o.reason
        );
        scen_only["replay_provenance"]["nested_dependencies"]["outer_source_kind"] =
            serde_json::json!("airg");
        let vs_om = check(&scen_only);
        assert!(
            !vs_om.ok
                && vs_om
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("does not match population_verification.scenarios"),
            "{:?}",
            vs_om.reason
        );

        // (c) block_months[0] scenario changed 0 -> 9 while scenarios & blocks stay 0.
        let mut bm_only = av_r12.clone();
        bm_only["population_verification"]["block_months"][0]["scope_id"] =
            serde_json::json!("9:blk_wl:1");
        let vs_bm = check(&bm_only);
        assert!(
            !vs_bm.ok
                && vs_bm
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("does not match population_verification.blocks"),
            "{:?}",
            vs_bm.reason
        );

        // Stage 4 Round 17: inception month 0, over-capacity monthly counts, monotonicity, and gaps.
        // (a) Inception month 0 rejected.
        let mut bm_m0 = av_r12.clone();
        bm_m0["population_verification"]["block_months"][0]["scope_id"] =
            serde_json::json!("0:blk_wl:0");
        let v_m0 = check(&bm_m0);
        assert!(
            !v_m0.ok
                && v_m0
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("inception month 0"),
            "{:?}",
            v_m0.reason
        );

        // (b) Monthly count 3,1 exceeding completed_unique_count=2 on a 2-policy block rejected.
        let mut bm_over = valid_json();
        set_av_scope(&mut bm_over, 4, 100.0, 0.0);
        bm_over["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(4);
        bm_over["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(4);
        bm_over["population_verification"]["block_months"][0]["policy_month_count"] =
            serde_json::json!(3);
        bm_over["population_verification"]["block_months"][1]["policy_month_count"] =
            serde_json::json!(1);
        let v_over = check(&bm_over);
        assert!(
            !v_over.ok
                && v_over
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("exceeds policy_coverage.by_block"),
            "{:?}",
            v_over.reason
        );

        // (c) Non-monotonic monthly count increase (1, 2, 2) without entries/reinstatements rejected.
        let mut bm_inc = valid_json();
        set_av_scope(&mut bm_inc, 5, 100.0, 0.0);
        bm_inc["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(5);
        bm_inc["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(5);
        bm_inc["population_verification"]["block_months"][0]["policy_month_count"] =
            serde_json::json!(1);
        bm_inc["population_verification"]["block_months"][1]["policy_month_count"] =
            serde_json::json!(2);
        bm_inc["population_verification"]["block_months"][2]["policy_month_count"] =
            serde_json::json!(2);
        let v_inc = check(&bm_inc);
        assert!(
            !v_inc.ok
                && v_inc
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("increases from month"),
            "{:?}",
            v_inc.reason
        );

        // (d) Month gap (1, 3 missing month 2) rejected when MissingInteriorMonth=0.
        let mut bm_gap = valid_json();
        set_av_scope(&mut bm_gap, 4, 100.0, 0.0);
        bm_gap["contract_value_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(4);
        bm_gap["contract_value_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(4);
        bm_gap["population_verification"]["block_months"][1]["scope_id"] =
            serde_json::json!("0:blk_a:3");
        let v_gap = check(&bm_gap);
        assert!(
            !v_gap.ok
                && v_gap
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("contiguous marched months"),
            "{:?}",
            v_gap.reason
        );

        let mut acc_empty_cb = valid_json();
        acc_empty_cb["accounting_verification"]["expected_postable_events"] = serde_json::json!(4);
        let va7 = check(&acc_empty_cb);
        assert!(
            !va7.ok
                && va7
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("total expected events"),
            "{:?}",
            va7.reason
        );

        let mut ast_empty_cb = valid_json();
        ast_empty_cb["asset_verification"]["block_months_checked"] = serde_json::json!(2);
        let vas7 = check(&ast_empty_cb);
        assert!(
            !vas7.ok
                && vas7
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("expected_bias"),
            "{:?}",
            vas7.reason
        );

        let mut rsv_empty_cb = valid_json();
        rsv_empty_cb["reserve_coverage_verification"]["block_bridges_checked"] =
            serde_json::json!(2);
        let vrsv7 = check(&rsv_empty_cb);
        assert!(
            !vrsv7.ok
                && vrsv7
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("block_bridges_checked"),
            "{:?}",
            vrsv7.reason
        );

        // Stage 4 Round 18: missing asset block_scopes, out-of-horizon month, and missing RSV basis_scopes.
        let ast_scope = |month: u32| {
            serde_json::json!({
                "scenario_id": 0, "block_id": "blk_a", "month": month,
                "holdings_count": 0, "forced_sales_count": 0, "reinvestment_purchases_count": 0,
                "opening_cash": 0.0, "closing_cash": 0.0,
                "cash_bridge_diff": 0.0, "book_tie_out_diff": 0.0,
                "market_tie_out_diff": 0.0, "realized_gains_diff": 0.0, "exception_count": 0
            })
        };
        let mut ast_missing = valid_json();
        ast_missing["asset_verification"]["block_months_checked"] = serde_json::json!(2);
        ast_missing["asset_verification"]["portfolio_months_checked"] = serde_json::json!(2);
        ast_missing["asset_verification"]["block_scopes"] = serde_json::json!([ast_scope(1)]);
        ast_missing["asset_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(4);
        ast_missing["asset_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(4);
        let v_ast_m = check(&ast_missing);
        assert!(
            !v_ast_m.ok
                && v_ast_m
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("inconsistent with block_months_checked"),
            "{:?}",
            v_ast_m.reason
        );

        let mut ast_ooh = valid_json();
        ast_ooh["asset_verification"]["block_months_checked"] = serde_json::json!(2);
        ast_ooh["asset_verification"]["portfolio_months_checked"] = serde_json::json!(2);
        ast_ooh["asset_verification"]["block_scopes"] =
            serde_json::json!([ast_scope(2), ast_scope(3)]);
        ast_ooh["asset_verification"]["cohort_bias"]["sample_size"] = serde_json::json!(4);
        ast_ooh["asset_verification"]["cohort_bias"]["zero_count"] = serde_json::json!(4);
        let v_ast_ooh = check(&ast_ooh);
        assert!(
            !v_ast_ooh.ok
                && v_ast_ooh
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("contiguous marched months"),
            "{:?}",
            v_ast_ooh.reason
        );

        let mut rsv_missing = valid_json();
        rsv_missing["reserve_coverage_verification"]["block_bridges_checked"] =
            serde_json::json!(1);
        rsv_missing["reserve_coverage_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(1);
        rsv_missing["reserve_coverage_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(1);
        let v_rsv_m = check(&rsv_missing);
        assert!(
            !v_rsv_m.ok
                && v_rsv_m
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("basis_scopes length (0) != block_bridges_checked (1)"),
            "{:?}",
            v_rsv_m.reason
        );

        // Stage 4 Round 19: out-of-horizon reserve month, contradictory basis, and empty basis.
        let rsv_scope = |month: u32, basis: &str| {
            serde_json::json!({
                "scenario_id": 0, "block_id": "blk_a", "month": month, "basis": basis,
                "expected_count": 0, "produced_count": 0, "policy_sum": 0.0,
                "aggregate_adjustments": 0.0, "aggregate_floors": 0.0,
                "diversification_credit": 0.0, "expected_block_total": 0.0,
                "reported_block_total": 0.0, "abs_bridge_diff": 0.0, "exception_count": 0
            })
        };
        let mut rsv_no_m0 = valid_json();
        rsv_no_m0["reserve_coverage_verification"]["block_bridges_checked"] = serde_json::json!(1);
        rsv_no_m0["reserve_coverage_verification"]["basis_scopes"] =
            serde_json::json!([rsv_scope(25, "statutory")]);
        rsv_no_m0["reserve_coverage_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(1);
        rsv_no_m0["reserve_coverage_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(1);
        let v_rm0 = check(&rsv_no_m0);
        assert!(
            !v_rm0.ok
                && v_rm0
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("missing inception month 0"),
            "{:?}",
            v_rm0.reason
        );

        let mut rsv_ooh = valid_json();
        rsv_ooh["reserve_coverage_verification"]["block_bridges_checked"] = serde_json::json!(2);
        rsv_ooh["reserve_coverage_verification"]["basis_scopes"] =
            serde_json::json!([rsv_scope(0, "statutory"), rsv_scope(25, "statutory")]);
        rsv_ooh["reserve_coverage_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(2);
        rsv_ooh["reserve_coverage_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(2);
        let v_rooh = check(&rsv_ooh);
        assert!(
            !v_rooh.ok
                && v_rooh
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("out-of-horizon month 25 > 1"),
            "{:?}",
            v_rooh.reason
        );

        let mut rsv_gaap = valid_json();
        rsv_gaap["reserve_coverage_verification"]["block_bridges_checked"] = serde_json::json!(1);
        rsv_gaap["reserve_coverage_verification"]["basis_scopes"] =
            serde_json::json!([rsv_scope(0, "gaap")]);
        rsv_gaap["reserve_coverage_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(1);
        rsv_gaap["reserve_coverage_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(1);
        let v_rgaap = check(&rsv_gaap);
        assert!(
            !v_rgaap.ok
                && v_rgaap
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("not in resolved_valuation_rules"),
            "{:?}",
            v_rgaap.reason
        );

        let mut rsv_empty_b = valid_json();
        rsv_empty_b["reserve_coverage_verification"]["block_bridges_checked"] =
            serde_json::json!(1);
        rsv_empty_b["reserve_coverage_verification"]["basis_scopes"] =
            serde_json::json!([rsv_scope(0, "")]);
        rsv_empty_b["reserve_coverage_verification"]["cohort_bias"]["sample_size"] =
            serde_json::json!(1);
        rsv_empty_b["reserve_coverage_verification"]["cohort_bias"]["zero_count"] =
            serde_json::json!(1);
        let v_reb = check(&rsv_empty_b);
        assert!(
            !v_reb.ok
                && v_reb
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("contains empty basis"),
            "{:?}",
            v_reb.reason
        );

        // Sibling: accounting unbalanced_journals=1 while acc02_passed=true.
        let mut acc_unbal = valid_json();
        acc_unbal["accounting_verification"]["unbalanced_journals"] = serde_json::json!(1);
        assert!(!check(&acc_unbal).ok);

        // Sibling: population POP-01 exception while pop01_passed=true.
        let pop_exc = serde_json::json!({
            "control_id": "POP-01", "kind": "non_finite_value", "scenario_id": 0,
            "block_id": "blk_a", "month": 1, "abs_residual": 1.0, "detail": "nan"
        });
        let mut pop_contra = valid_json();
        pop_contra["population_verification"]["total_exception_count"] = serde_json::json!(1);
        pop_contra["population_verification"]["exception_counts_by_kind"] =
            serde_json::json!({ "non_finite_value": 1 });
        pop_contra["population_verification"]["exceptions"] = serde_json::json!([pop_exc.clone()]);
        pop_contra["population_verification"]["first_differing_event"] = pop_exc;
        assert!(!check(&pop_contra).ok);
    }

    #[test]
    fn qlt03_reconciles_error_tainted_multi_scenario_runs_862() {
        let multi_scen = |failed_policies: usize,
                          error_count: usize,
                          qlt02: ControlOutcome,
                          qlt03: ControlOutcome,
                          ctl03: ControlOutcome,
                          rq: &str,
                          ps: &str| {
            let mut v = valid_json();
            v["total_policies"] = serde_json::json!(4);
            v["successful_policies"] = serde_json::json!(4 - failed_policies);
            v["failed_policies"] = serde_json::json!(failed_policies);
            v["blocks_processed"] = serde_json::json!(2);
            v["result_quality"] = serde_json::json!(rq);
            v["publication_status"] = serde_json::json!(ps);
            v["scenario_coverage"] = serde_json::to_value(CoverageSummary::<u32> {
                expected_count: 2,
                completed_unique_count: 2,
                total_attempts_received: 2,
                retry_count: 0,
                retried_ids: vec![],
                missing_ids: vec![],
                duplicate_ids: vec![],
                unexpected_ids: vec![],
            })
            .unwrap();
            v["diagnostic_rollup"] = serde_json::json!({
                "info_count": 0,
                "warning_count": 0,
                "error_count": error_count,
                "critical_count": 0
            });
            v["replay_provenance"]["nested_dependencies"]["outer_scenario_count"] =
                serde_json::json!(2);
            v["replay_provenance"]["nested_dependencies"]["outer_source_kind"] =
                serde_json::json!("scenario_set");
            v["replay_provenance"]["output_summary"]["total_policies"] = serde_json::json!(4);
            v["replay_provenance"]["output_summary"]["successful_policies"] =
                serde_json::json!(4 - failed_policies);
            v["replay_provenance"]["output_summary"]["failed_policies"] =
                serde_json::json!(failed_policies);
            v["replay_provenance"]["output_summary"]["blocks_processed"] = serde_json::json!(2);
            v["control_report"] = serde_json::to_value(base_report(&[
                (
                    "EQV-02",
                    ControlCheckInput::Evaluate(ControlOutcome::Passed),
                ),
                ("QLT-02", ControlCheckInput::Evaluate(qlt02)),
                ("QLT-03", ControlCheckInput::Evaluate(qlt03)),
                ("CTL-03", ControlCheckInput::Evaluate(ctl03)),
            ]))
            .unwrap();
            // Align population_verification scopes to 2 scenarios (1 policy-month each, total 2)
            // so portfolio.policy_month_count stays consistent with contract_value_verification.
            let mut pop = v["population_verification"].clone();
            let mut s0 = pop["scenarios"][0].clone();
            s0["policy_month_count"] = serde_json::json!(1);
            let mut s1 = s0.clone();
            s1["scope_id"] = serde_json::json!("1");
            pop["scenarios"] = serde_json::json!([s0, s1]);
            let mut b0 = pop["blocks"][0].clone();
            b0["policy_month_count"] = serde_json::json!(1);
            let mut b1 = b0.clone();
            b1["scope_id"] = serde_json::json!("1:blk_a");
            pop["blocks"] = serde_json::json!([b0, b1]);
            let mut bm0 = pop["block_months"][0].clone();
            bm0["policy_month_count"] = serde_json::json!(1);
            let mut bm1 = bm0.clone();
            bm1["scope_id"] = serde_json::json!("1:blk_a:1");
            pop["block_months"] = serde_json::json!([bm0, bm1]);
            v["population_verification"] = pop;
            let mut cv = v["contract_value_verification"].clone();
            let mut bs0 = cv["block_scopes"][0].clone();
            bs0["policy_month_count"] = serde_json::json!(1);
            bs0["account_observations_checked"] = serde_json::json!(1);
            bs0["closing_account_value_sum"] = serde_json::json!(50.0);
            let mut bs1 = bs0.clone();
            bs1["scenario_id"] = serde_json::json!(1);
            cv["block_scopes"] = serde_json::json!([bs0, bs1]);
            v["contract_value_verification"] = cv;
            v
        };

        // 1. Coherent error-tainted multi-scenario blocked manifest with exact bijection and no completeness_disclosure.
        let valid_err = multi_scen(
            1,
            1,
            ControlOutcome::Failed {
                reason: "1 error".into(),
            },
            ControlOutcome::Failed {
                reason: "scenario_index [0] incomplete".into(),
            },
            ControlOutcome::Failed {
                reason: "QLT-02, QLT-03 failed".into(),
            },
            "incomplete",
            "blocked",
        );
        let ok = check(&valid_err);
        assert!(ok.ok, "{:?}", ok.reason);
        assert_eq!(ok.publication_status, Some(PublicationStatus::Blocked));

        // 2. Forged QLT-03=Passed on the same errored multi-scenario manifest must fail.
        let forged_pass = multi_scen(
            1,
            1,
            ControlOutcome::Failed {
                reason: "1 error".into(),
            },
            ControlOutcome::Passed,
            ControlOutcome::Failed {
                reason: "QLT-02 failed".into(),
            },
            "incomplete",
            "blocked",
        );
        let bad_pass = check(&forged_pass);
        assert!(!bad_pass.ok);
        assert!(
            bad_pass.reason.as_deref().unwrap_or("").contains("QLT-03"),
            "{:?}",
            bad_pass.reason
        );

        // 3. Forged QLT-03=Failed on a clean multi-scenario manifest must still fail.
        let forged_fail = multi_scen(
            0,
            0,
            ControlOutcome::Passed,
            ControlOutcome::Failed {
                reason: "forged".into(),
            },
            ControlOutcome::Failed {
                reason: "QLT-03 failed".into(),
            },
            "completed",
            "blocked",
        );
        let bad_fail = check(&forged_fail);
        assert!(!bad_fail.ok);
        assert!(
            bad_fail.reason.as_deref().unwrap_or("").contains("QLT-03"),
            "{:?}",
            bad_fail.reason
        );
    }

    #[test]
    fn validate_cohort_bias_rejects_inconsistent_852_fields() {
        use crate::common::{evaluate_cohort_bias, merge_cohort_bias_summaries};
        let opts = BiasCheckOpts {
            exact_abs_agg: true,
            check_mean_bias: true,
            is_single_scenario_bias: false,
        };
        let pos = evaluate_cohort_bias("s0", &[("a".into(), 100.0, 105.0, true)], None);
        let neg = evaluate_cohort_bias("s1", &[("b".into(), 100.0, 95.0, true)], None);
        let base = merge_cohort_bias_summaries("c", &[&pos, &neg], None, None);
        validate_cohort_bias(&base, "ok", Some(0), opts, None).expect("valid base");

        let rel_omitted = CohortBiasSummary {
            signed_aggregate_rel_omitted: true,
            signed_aggregate_rel: 0.01,
            ..base.clone()
        };
        assert!(
            validate_cohort_bias(&rel_omitted, "rel_om", Some(0), opts, None)
                .unwrap_err()
                .contains("signed_aggregate_rel_omitted")
        );

        let pos_cb = CohortBiasSummary {
            positive_count: 2,
            negative_count: 0,
            signed_aggregate_diff: 10.0,
            abs_aggregate_diff: 10.0,
            mean_signed_bias: 5.0,
            signed_aggregate_rel: 0.2,
            reference_abs_sum: Some(200.0),
            ..base.clone()
        };
        assert!(
            validate_cohort_bias(&pos_cb, "ref_mm", Some(0), opts, None)
                .unwrap_err()
                .contains("reference_abs_sum")
        );

        let rel_rule = MaterialityRule {
            max_signed_aggregate_diff: None,
            max_signed_aggregate_rel: Some(0.01),
            max_mean_signed_bias: None,
            max_directional_fraction: None,
        };
        let rel_om_mat = CohortBiasSummary {
            signed_aggregate_rel_omitted: true,
            signed_aggregate_rel: 0.0,
            reference_abs_sum: None,
            ..pos_cb
        };
        assert!(
            validate_cohort_bias(&rel_om_mat, "rel_mat", Some(0), opts, Some(&rel_rule))
                .unwrap_err()
                .contains("omits signed_aggregate_rel")
        );

        let mut ws_bad = base.clone();
        ws_bad.worst_scenario.as_mut().unwrap().max_abs_error = 4.0;
        assert!(
            validate_cohort_bias(&ws_bad, "ws_max", Some(0), opts, None)
                .unwrap_err()
                .contains("worst_scenario.max_abs_error")
        );

        let mut ws_bounds = base;
        ws_bounds
            .worst_scenario
            .as_mut()
            .unwrap()
            .sum_scenario_abs_aggregate_diff = 4.0;
        assert!(
            validate_cohort_bias(&ws_bounds, "ws_bnd", Some(0), opts, None)
                .unwrap_err()
                .contains("worst_scenario aggregate bounds")
        );
    }
}
