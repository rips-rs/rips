//! `#766` (part of `#762`): pin the six CLI `RunManifest` reconciliation reports
//! and the deterministic normalized `AssuranceEvidenceSummary` at baseline
//! `6865f43ba3934cac80ff23b07f9c0c8037748655`.
//!
//! # Canonical-JSON Digest Convention (shared across `#762-A` / `#762-B`)
//! Each digest is `actuarial_math::common::sha256_hex(&serde_json::to_vec(&value).unwrap())`
//! using locked `serde_json 1.0.154` (compact JSON, `BTreeMap`-sorted object keys,
//! `float_roundtrip`, locked `zmij 1.0.23` float formatting, no numeric rounding,
//! no report-field exclusions).
//!
//! # Pre-existing Baseline Order-Dependence Note (captured at `6865f43b`)
//! Every one of the 12 matrix cells is repeat-run deterministic, invariant to
//! `RAYON_NUM_THREADS` (`1`, `4`, default), and byte-identical between
//! `6865f43b` and `HEAD` (`ca379fa3`). However, at baseline `6865f43b` itself:
//! - `population` and normalized `assurance` are bit-identical across seq/par
//!   and all policy/scenario permutations.
//! - `contract_value` is bit-identical across seq/par and policy permutations;
//!   it rotates indices under `airg_permuted` because
//!   `actuarial-math/src/scenario/airg.rs:273` assigns zero-based
//!   `scenario_index` from CSV row position.
//! - `asset` is bit-identical across seq/par; in scenario mode it shifts by
//!   ~1 ULP (`3e-11`..`5e-11` on `closing_cash`) under policy permutation and
//!   rotates indices under `airg_permuted`.
//! - `reinsurance`, `reserve_coverage`, and `accounting` are bit-identical
//!   between `seq` and `par` (since `#808` unified Phase-5 sequential reduction
//!   onto the `6865f43b` `POLICY_CHUNK = 64` parallel fold order and trailing
//!   `pre_reserves` merge); they still differ by 1–4 ULPs between `canon` and
//!   `perm` policy row order (out of scope for `#808`).
//!
//! Accordingly, `PIN_MATRIX` records each baseline `6865f43b` cell's exact
//! digest independently so any 1-bit drift in any mode or permutation fails
//! loudly, with every `*_seq` row matching its unchanged `*_par` baseline pin
//! under owner-approved `#774` triage (`#808`).
//!
//! # `AssuranceEvidenceSummary` Normalization Table
//! | Field | Treatment | Rationale |
//! |---|---|---|
//! | `format_version` | included verbatim | schema contract |
//! | `assurance_id` | included verbatim | fixed test ID (`aud-766-single` / `aud-766-scen`) |
//! | `job_status` | included verbatim (asserted `"completed"`) | closed status contract |
//! | `result_quality` | included verbatim | assurance outcome (`completed_with_warnings`) |
//! | `publication_status` | included verbatim | assurance gating outcome (`eligible_with_disclosures`) |
//! | `catalog_version` | included verbatim | control catalog identity |
//! | `catalog_hash` | included verbatim | control catalog content hash |
//! | `portfolio_totals` | included verbatim | aggregate control check counts |
//! | `checks_count` | included verbatim | total checks executed |
//! | `observations_count` | included verbatim | total observations recorded |
//! | `affected_policy_count` | included verbatim | impacted contract count |
//! | `family_summaries` | included verbatim | per-family rollup counts & ratios |
//! | `total_exception_count` | included verbatim | exception count |
//! | `truncated_exception_count` | included verbatim | truncation indicator |
//! | `exceptions[]` | included with volatile ID scrub | exact `run_id` -> `<RUN_ID>`, `bundle=<12-hex prefix>` -> `bundle=<BUNDLE_DIGEST>` in `replay_reference`, `message`, `source_evidence`; preserves `:policy=<pid>` and all other fields |
//! | `evidence_stores[]` | projected to `{store, store_name, required, status}` | `detail` embeds `run_id` and `replay_bundle_digest` prefix (`insurance-core/src/assurance_report.rs:458,466`) |
//! | `has_unavailable_required_store` | included verbatim | store availability gate |
//! | `corrective_links[]` | asserted empty; projected to `{linked_control_ids, rationale}` | excludes `original_run_id`, `corrective_run_id`, wall-clock `linked_at_utc` |
//! | `aud01_passed`, `aud02_passed`, `aud03_passed` | included verbatim | AUD-01..03 verdicts |
//! | `run_id` | excluded | random UUID generated per run |
//! | `manifest_sha256` | excluded | hashes raw manifest including `run_id` and timestamps |
//! | `replay_bundle_digest` | excluded | hashes run-specific replay bundle including `run_id` |
//! | `summary_digest` | excluded | verified separately via `load_assurance_artifact` and `verify_digest()` |
//! | `detail` | excluded | free-text narrative that may embed run/manifest IDs |
//!
//! # AIRG Scenario Identity Note
//! At baseline `6865f43b`, `actuarial-math/src/scenario/airg.rs:273` assigns
//! zero-based `scenario_index` from CSV row position (`0, 1, 2`) and discards the
//! CSV `Scenario` label after duplicate/empty validation. The harness maps each
//! loaded index back to its verified CSV source ID (`{1, 2, 3}` for canonical,
//! `{3, 1, 2}` for permuted) and verifies that distinct financial results follow
//! the corresponding source identities across permutations.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use actuarial_math::common::{
    AssuranceEvidenceSummary, AssuranceExceptionRecord, AssuranceExceptionSeverity, ControlFamily,
    EvidenceStoreKind, PublicationStatus, StoreAvailability, sha256_hex,
};
use insurance_core::load_assurance_artifact;
use serde_json::{Value, json};

const REPORT_FIELDS: [(&str, &str); 6] = [
    ("population", "population_verification"),
    ("contract_value", "contract_value_verification"),
    ("reinsurance", "reinsurance_verification"),
    ("reserve_coverage", "reserve_coverage_verification"),
    ("asset", "asset_verification"),
    ("accounting", "accounting_verification"),
];

const ASSURANCE_ID_SINGLE: &str = "aud-766-single";
const ASSURANCE_ID_SCEN: &str = "aud-766-scen";
const PROJECTION_MONTHS: u32 = 12;
const PARALLEL_TRACE_TARGET: &str = "rips::alm::parallel";

struct CellPins {
    label: &'static str,
    /// Order matches `REPORT_FIELDS`: population, contract_value, reinsurance,
    /// reserve_coverage, asset, accounting.
    reports: [&'static str; 6],
    assurance: &'static str,
}

const SINGLE_CASES: [(&str, &str, bool); 4] = [
    ("single_canon_seq", "contracts.csv", false),
    ("single_canon_par", "contracts.csv", true),
    ("single_perm_seq", "contracts_permuted.csv", false),
    ("single_perm_par", "contracts_permuted.csv", true),
];
const SCEN_CASES: [(&str, &str, &str, bool); 8] = [
    ("scen_cc_seq", "contracts.csv", "airg", false),
    ("scen_cc_par", "contracts.csv", "airg", true),
    ("scen_cp_seq", "contracts.csv", "airg_permuted", false),
    ("scen_cp_par", "contracts.csv", "airg_permuted", true),
    ("scen_pc_seq", "contracts_permuted.csv", "airg", false),
    ("scen_pc_par", "contracts_permuted.csv", "airg", true),
    (
        "scen_pp_seq",
        "contracts_permuted.csv",
        "airg_permuted",
        false,
    ),
    (
        "scen_pp_par",
        "contracts_permuted.csv",
        "airg_permuted",
        true,
    ),
];

// Captured strictly from baseline 6865f43ba3934cac80ff23b07f9c0c8037748655 in
// an isolated detached worktree; under owner-approved `#774` triage (`#808`),
// every `*_seq` row is collapsed onto its unchanged `6865f43b` `*_par` digest,
// under `#809` canonical `expected_events` sorting updated the permuted-contract
// `accounting` digests (`single_perm_*`, `scen_pc_*`, `scen_pp_*`) due to 1–2 ULP
// float-summation order in `cohort_bias.signed_aggregate_rel` (0 other field diffs),
// and under `#811` pinning `V_0 = 0.0` in `net_level_premium_reserves` updated all
// 12 `reserve_coverage` digests (TERM_20 months 0..=6 only, max |delta| = 2.08e-12,
// month 0 2.0816681711721685e-12 -> 0.0; 0 diffs in all other 5 reports and assurance;
// see decision `net-level-v0-exact-zero-811`).
// Under `#861` (`arch-023.json`), adding `account_observations_checked: usize` to
// `ContractValueScopeSummary` updates only the `contract_value` digests (`PIN_CV_SINGLE`,
// `PIN_CV_SCEN_C`, `PIN_CV_SCEN_P`, index 1 across all 12 cells); all other 5 reports and
// assurance digests remain unchanged.
// Under `#864` (`arch-024.json`), fixing the inverted `!sok`/`!net_ok` flags passed to
// `CohortBiasAccumulator::push` in `reinsurance_reconciliation.rs:767,773` updates only
// the `reinsurance` digests (index 2 across all 12 cells, each `*_seq` matching `*_par`);
// all other 5 reports and assurance digests remain unchanged.
// Under `#852` (`arch-025.json`), adding `reference_abs_sum`, `signed_aggregate_rel_omitted`,
// and `worst_scenario` to `CohortBiasSummary` plus exact pooled multi-scenario merging
// updates all 6 report digests across all 12 cells (each `*_seq` matches `*_par`);
// both assurance digests (`PIN_AUD_SINGLE`, `PIN_AUD_SCEN`) remain unchanged.
// Under Plan 1 PR 13 (`plan1-alm-reconciliation-766-synthetic-pins.json`), the
// engine data root moved from internal `data/` onto the clean-room synthetic
// fixture root `tests/common/mod.rs` (Makeham mortality, derived COI/MMP/NPU,
// closed-form CVAT NSP and lapse_base, engine-keep library/corridor/lapse_simple).
// Every structural invariant remains exact: all 6 `*_seq == *_par` pairs are
// bit-identical, population & assurance are permutation-invariant, contract_value
// tracks AIRG row order only, and accounting tracks policy row order only.
// Order of `reports` matches `REPORT_FIELDS`:
// population, contract_value, reinsurance, reserve_coverage, asset, accounting.
const PIN_POP_SINGLE: &str = "560c8b9b0e3db629951627fd6ada97c55c1166410144d337b1a871fbd7465b5b";
const PIN_CV_SINGLE: &str = "a4eb14a97006bf94eb933ed486c6a57fb80b1acb1f3568f21e78b616c94d0328";
const PIN_AST_SINGLE: &str = "6b4261abc3dca13b8f73055d5b2e1e39e1405b784dc9fe46b8d4e3356954f617";
const PIN_AUD_SINGLE: &str = "c75b77f6c6362024adf5fec06fb6bf531384761029c881df324e0b211f1bf382";
const PIN_POP_SCEN: &str = "51b366acafb849dbc8d8821b1df12bc920611a0b1176706fb6013e91d8d6a568";
const PIN_AUD_SCEN: &str = "ae6d56b9388ca5e7ea6674004d519225a13a9dbef689277258021a8b03578a82";
const PIN_CV_SCEN_C: &str = "d5e52c6fb0f3e39b53325bf6867a96fec4be762f84cee5a81f15f9317e7db2ff";
const PIN_CV_SCEN_P: &str = "65d361277394251e3fd4e9fde4fed93161dadd98018f4803037a9050cca430c7";
const PIN_AST_SCEN_CC: &str = "f723c0d2ed42104dd5ee5cb4349ccd10ad8fa8b4796524ef214cf9ef9ebc7941";
const PIN_AST_SCEN_CP: &str = "2e6ee40b7c04bcaeb85bfa1f1b07fbd400b5f51d4d7540439451e29dc12d55c8";
const PIN_AST_SCEN_PC: &str = "3d50cbf5b6c9e64af0dccbb7d2c57bb135f27ecd2b72b60e272b449b6606deeb";
const PIN_AST_SCEN_PP: &str = "6ad876b1c31e1ac7665ad1b96d49a8a222e8a10c57b6f4141817aea4b199b7b3";

#[rustfmt::skip]
const PIN_MATRIX: [CellPins; 12] = [
    CellPins { label: "single_canon_seq", assurance: PIN_AUD_SINGLE, reports: [PIN_POP_SINGLE, PIN_CV_SINGLE, "862bbe4ddc27b6d7090a1c4c60344d0956d1b4c07f1718e449e46ac8b06fb33a", "3bd2111f3b7cad76303ea6de8a3c10065b3bcb06ff3d244869193feac212643e", PIN_AST_SINGLE, "3dfaa6e4d6cfa1f73e9b5e232e5ff6ef3a55d1f35cf13bd5b95692689aaa0a25"] },
    CellPins { label: "single_canon_par", assurance: PIN_AUD_SINGLE, reports: [PIN_POP_SINGLE, PIN_CV_SINGLE, "862bbe4ddc27b6d7090a1c4c60344d0956d1b4c07f1718e449e46ac8b06fb33a", "3bd2111f3b7cad76303ea6de8a3c10065b3bcb06ff3d244869193feac212643e", PIN_AST_SINGLE, "3dfaa6e4d6cfa1f73e9b5e232e5ff6ef3a55d1f35cf13bd5b95692689aaa0a25"] },
    CellPins { label: "single_perm_seq",  assurance: PIN_AUD_SINGLE, reports: [PIN_POP_SINGLE, PIN_CV_SINGLE, "e1ca3d7deee9e9f10d9adceae7a75093d4c0399e833b0edd4acba26547092b99", "6c205f608fa09860c577a07c2871936ad938fc3500ed46fa091c103288254fa4", "f114365f51c63cf4518f0b1a11719292b7a96a456fe623348c504668863490ec", "fdd7f392148988d637ccfcd58e6da616f1b51c2725d36fdb0435dcca3f56cb12"] },
    CellPins { label: "single_perm_par",  assurance: PIN_AUD_SINGLE, reports: [PIN_POP_SINGLE, PIN_CV_SINGLE, "e1ca3d7deee9e9f10d9adceae7a75093d4c0399e833b0edd4acba26547092b99", "6c205f608fa09860c577a07c2871936ad938fc3500ed46fa091c103288254fa4", "f114365f51c63cf4518f0b1a11719292b7a96a456fe623348c504668863490ec", "fdd7f392148988d637ccfcd58e6da616f1b51c2725d36fdb0435dcca3f56cb12"] },
    CellPins { label: "scen_cc_seq",      assurance: PIN_AUD_SCEN,   reports: [PIN_POP_SCEN, PIN_CV_SCEN_C, "595abaa413a804fa2abbbc112e0d9f67a9fc632b67196d6efc67f53fdaf4d908", "7c1defa102866e3b914d1630f1805fff903b06a2533313d964b8c5316d5f9315", PIN_AST_SCEN_CC, "345a0b1c718e1609435c017cca1ceddc89ff6024473c886f32513617fa6627a1"] },
    CellPins { label: "scen_cc_par",      assurance: PIN_AUD_SCEN,   reports: [PIN_POP_SCEN, PIN_CV_SCEN_C, "595abaa413a804fa2abbbc112e0d9f67a9fc632b67196d6efc67f53fdaf4d908", "7c1defa102866e3b914d1630f1805fff903b06a2533313d964b8c5316d5f9315", PIN_AST_SCEN_CC, "345a0b1c718e1609435c017cca1ceddc89ff6024473c886f32513617fa6627a1"] },
    CellPins { label: "scen_cp_seq",      assurance: PIN_AUD_SCEN,   reports: [PIN_POP_SCEN, PIN_CV_SCEN_P, "6921d736f45d9343e00f38ec446cd54eddc0f8558637a4781c4f788d550b5449", "ba8fadf966bd093ce83d645287d5cdd566177f530d9847fcece2a770fb7a3185", PIN_AST_SCEN_CP, "345a0b1c718e1609435c017cca1ceddc89ff6024473c886f32513617fa6627a1"] },
    CellPins { label: "scen_cp_par",      assurance: PIN_AUD_SCEN,   reports: [PIN_POP_SCEN, PIN_CV_SCEN_P, "6921d736f45d9343e00f38ec446cd54eddc0f8558637a4781c4f788d550b5449", "ba8fadf966bd093ce83d645287d5cdd566177f530d9847fcece2a770fb7a3185", PIN_AST_SCEN_CP, "345a0b1c718e1609435c017cca1ceddc89ff6024473c886f32513617fa6627a1"] },
    CellPins { label: "scen_pc_seq",      assurance: PIN_AUD_SCEN,   reports: [PIN_POP_SCEN, PIN_CV_SCEN_C, "68180af9bbc5d160e6098aeb04a86da4000ef7bbedfa9a787240d5b8fdd58f42", "d4cc29310f3eba8c6a9571cd2b38e0318c2669ab8df07118ed579cf1419188d0", PIN_AST_SCEN_PC, "57dd15ece179b3fe42c32aeffa224383bd2c9759ed3027ae48f882304fc3fc60"] },
    CellPins { label: "scen_pc_par",      assurance: PIN_AUD_SCEN,   reports: [PIN_POP_SCEN, PIN_CV_SCEN_C, "68180af9bbc5d160e6098aeb04a86da4000ef7bbedfa9a787240d5b8fdd58f42", "d4cc29310f3eba8c6a9571cd2b38e0318c2669ab8df07118ed579cf1419188d0", PIN_AST_SCEN_PC, "57dd15ece179b3fe42c32aeffa224383bd2c9759ed3027ae48f882304fc3fc60"] },
    CellPins { label: "scen_pp_seq",      assurance: PIN_AUD_SCEN,   reports: [PIN_POP_SCEN, PIN_CV_SCEN_P, "6fce4eda1cb59d7de968ef421c428e57c0d5f30560afdbe5092bd35803ddd224", "67d350854d3e32cc97072008073f1c374338127a73ad7722245c2796c8e3c849", PIN_AST_SCEN_PP, "57dd15ece179b3fe42c32aeffa224383bd2c9759ed3027ae48f882304fc3fc60"] },
    CellPins { label: "scen_pp_par",      assurance: PIN_AUD_SCEN,   reports: [PIN_POP_SCEN, PIN_CV_SCEN_P, "6fce4eda1cb59d7de968ef421c428e57c0d5f30560afdbe5092bd35803ddd224", "67d350854d3e32cc97072008073f1c374338127a73ad7722245c2796c8e3c849", PIN_AST_SCEN_PP, "57dd15ece179b3fe42c32aeffa224383bd2c9759ed3027ae48f882304fc3fc60"] },
];

fn pins_for(label: &str) -> &'static CellPins {
    PIN_MATRIX
        .iter()
        .find(|p| p.label == label)
        .unwrap_or_else(|| panic!("missing pin row for '{label}'"))
}

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn engine_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rips-engine"))
}

fn fixture(rel: &str) -> PathBuf {
    project_root().join("tests/fixtures/alm_766").join(rel)
}

fn canonical_sha256(v: &Value) -> String {
    let bytes = serde_json::to_vec(v).expect("canonical JSON serialization");
    sha256_hex(&bytes)
}

fn verify_fixture_hashes_and_identities() {
    let sums_path = fixture("SHA256SUMS");
    let raw = std::fs::read_to_string(&sums_path).expect("read SHA256SUMS");
    let mut count = 0usize;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.splitn(2, "  ");
        let expected = parts.next().expect("sha256 field").trim();
        let rel = parts.next().expect("relative path field").trim();
        let bytes =
            std::fs::read(fixture(rel)).unwrap_or_else(|e| panic!("read fixture '{rel}': {e}"));
        let actual = sha256_hex(&bytes);
        assert_eq!(actual, expected, "fixture SHA-256 mismatch for {rel}");
        count += 1;
    }
    assert_eq!(count, 6, "expected 6 fixture files in SHA256SUMS");

    let canon_c = std::fs::read_to_string(fixture("contracts.csv")).unwrap();
    let perm_c = std::fs::read_to_string(fixture("contracts_permuted.csv")).unwrap();
    let mut canon_lines: Vec<&str> = canon_c.lines().collect();
    let mut perm_lines: Vec<&str> = perm_c.lines().collect();
    assert_eq!(canon_lines[0], perm_lines[0], "contract headers must match");
    assert_ne!(
        canon_lines, perm_lines,
        "contracts_permuted must be reordered"
    );
    let canon_rows = canon_lines.split_off(1);
    let perm_rows = perm_lines.split_off(1);
    assert!(
        canon_rows.len() >= 60,
        "fixture must trip policy_parallel_threshold"
    );
    let mut ul_count = 0usize;
    let mut term_count = 0usize;
    for r in &canon_rows {
        let cols: Vec<&str> = r.split(',').collect();
        match cols[1] {
            "ul_standard" => ul_count += 1,
            "TERM_20" => term_count += 1,
            other => panic!("unexpected product_id '{other}'"),
        }
    }
    assert!(
        ul_count > 64,
        "ul_standard block must exceed par_chunks_mut(64)"
    );
    assert!(
        term_count >= 2,
        "must have a second block for block parallelism"
    );
    let mut a = canon_rows;
    let mut b = perm_rows;
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(
        a, b,
        "contracts_permuted must preserve exact policy identities and values"
    );

    let (c3m, c10y) = (
        read_airg_rows(&fixture("airg/UST_3m.csv")),
        read_airg_rows(&fixture("airg/UST_10y.csv")),
    );
    let (p3m, p10y) = (
        read_airg_rows(&fixture("airg_permuted/UST_3m.csv")),
        read_airg_rows(&fixture("airg_permuted/UST_10y.csv")),
    );
    let c3m_ids: Vec<&str> = c3m.iter().map(|(id, _)| id.as_str()).collect();
    let c10y_ids: Vec<&str> = c10y.iter().map(|(id, _)| id.as_str()).collect();
    let p3m_ids: Vec<&str> = p3m.iter().map(|(id, _)| id.as_str()).collect();
    let p10y_ids: Vec<&str> = p10y.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(c3m_ids, vec!["1", "2", "3"]);
    assert_eq!(c10y_ids, c3m_ids);
    assert_eq!(p3m_ids, vec!["3", "1", "2"]);
    assert_eq!(p10y_ids, p3m_ids);
    let c3m_map: BTreeMap<_, _> = c3m.into_iter().collect();
    let p3m_map: BTreeMap<_, _> = p3m.into_iter().collect();
    let c10y_map: BTreeMap<_, _> = c10y.into_iter().collect();
    let p10y_map: BTreeMap<_, _> = p10y.into_iter().collect();
    assert_eq!(
        c3m_map, p3m_map,
        "permuted UST_3m must preserve exact rate paths"
    );
    assert_eq!(
        c10y_map, p10y_map,
        "permuted UST_10y must preserve exact rate paths"
    );
}

fn read_airg_rows(path: &Path) -> Vec<(String, Vec<String>)> {
    let raw = std::fs::read_to_string(path).expect("read AIRG csv");
    let mut lines = raw.lines().filter(|l| !l.trim().is_empty());
    let header = lines.next().expect("AIRG header");
    let expected_cols = (PROJECTION_MONTHS + 2) as usize;
    assert_eq!(
        header.split(',').count(),
        expected_cols,
        "AIRG header width mismatch in {}",
        path.display()
    );
    lines
        .map(|l| {
            let cols: Vec<String> = l.split(',').map(str::to_string).collect();
            assert_eq!(cols.len(), expected_cols, "AIRG row width mismatch");
            (cols[0].clone(), cols[1..].to_vec())
        })
        .collect()
}

fn write_cfg(
    tmp: &Path,
    name: &str,
    contracts: &Path,
    parallel: bool,
    scenario_mode: bool,
    reconciliation_mode: &str,
) -> PathBuf {
    let mut cfg = json!({
        "projection_date": "2026-01-01",
        "contract_file": contracts.to_str().unwrap(),
        "projection_months": PROJECTION_MONTHS,
        "parallel": parallel,
        "reconciliation_mode": reconciliation_mode,
        "products": ["ul_standard", "TERM_20"],
        "reinsurance_config": "reinsurance/example.toml",
        "inner_loop": { "frequency": "Annual", "bases": ["statutory"] }
    });
    if scenario_mode {
        cfg["credited_rate_strategies"] = json!({
            "ul_standard": { "kind": "index_linked", "index_spread": 0.0 }
        });
    }
    let path = tmp.join(name);
    std::fs::write(&path, serde_json::to_string(&cfg).unwrap()).unwrap();
    path
}

/// Spawn `rips-engine` with identical `RUST_LOG` for sequential and parallel controls.
/// Sets `NO_COLOR=1` so tracing key-value tokens are plain text. Intentionally does
/// NOT overwrite `RAYON_NUM_THREADS` so caller thread settings reach the CLI.
fn run_cli(args: &[&str]) -> (Value, String, String) {
    let bin = engine_binary();
    let out = Command::new(&bin)
        .args(args)
        .env("RUST_LOG", format!("{PARALLEL_TRACE_TARGET}=debug"))
        .env("NO_COLOR", "1")
        .output()
        .expect("spawn rips-engine");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "rips-engine failed {:?} (status={:?})\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}",
        args,
        out.status.code()
    );
    let line = stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_else(|| panic!("empty stdout for {:?}; stderr={stderr}", args));
    let json = serde_json::from_str(line)
        .unwrap_or_else(|e| panic!("invalid JSON line '{line}' for {:?}: {e}", args));
    (json, stdout, stderr)
}

fn load_manifest(out_dir: &Path, run_id: &str) -> Value {
    let path = out_dir.join("runs").join(format!("{run_id}.json"));
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read manifest '{}': {e}", path.display()));
    serde_json::from_str(&raw).expect("parse manifest JSON")
}

fn load_scenarios_json(out_dir: &Path) -> Value {
    let runs_dir = out_dir.join("runs");
    let mut matches = Vec::new();
    for entry in std::fs::read_dir(&runs_dir).expect("read runs dir") {
        let path = entry.expect("dir entry").path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("_scenarios.json"))
        {
            matches.push(path);
        }
    }
    assert_eq!(
        matches.len(),
        1,
        "expected exactly 1 *_scenarios.json in {}",
        runs_dir.display()
    );
    serde_json::from_str(&std::fs::read_to_string(&matches[0]).unwrap()).unwrap()
}

fn scrub_volatile_text(text: &str, run_id: &str, bundle_digest_prefix: Option<&str>) -> String {
    let mut s = text.replace(run_id, "<RUN_ID>");
    if let Some(prefix) = bundle_digest_prefix
        && !prefix.is_empty()
    {
        let needle = format!("bundle={prefix}");
        s = s.replace(&needle, "bundle=<BUNDLE_DIGEST>");
    }
    s
}

fn normalized_assurance(s: &AssuranceEvidenceSummary) -> Value {
    let bundle_prefix = s
        .replay_bundle_digest
        .as_deref()
        .map(|d| &d[..d.len().min(12)]);
    let exceptions: Vec<Value> = s
        .exceptions
        .iter()
        .map(|e| {
            let mut v = serde_json::to_value(e).expect("serialize exception");
            let obj = v.as_object_mut().expect("exception object");
            if let Some(msg) = obj.get("message").and_then(Value::as_str) {
                let cleaned = scrub_volatile_text(msg, &s.run_id, bundle_prefix);
                obj.insert("message".to_string(), Value::String(cleaned));
            }
            if let Some(src) = obj.get("source_evidence").and_then(Value::as_str) {
                let cleaned = scrub_volatile_text(src, &s.run_id, bundle_prefix);
                obj.insert("source_evidence".to_string(), Value::String(cleaned));
            }
            if let Some(rr) = obj.get("replay_reference").and_then(Value::as_str) {
                let cleaned = scrub_volatile_text(rr, &s.run_id, bundle_prefix);
                obj.insert("replay_reference".to_string(), Value::String(cleaned));
            }
            v
        })
        .collect();
    let evidence_stores: Vec<Value> = s
        .evidence_stores
        .iter()
        .map(|st| {
            json!({
                "store": st.store,
                "store_name": st.store_name,
                "required": st.required,
                "status": st.status,
            })
        })
        .collect();
    let corrective_links: Vec<Value> = s
        .corrective_links
        .iter()
        .map(|lk| {
            json!({
                "linked_control_ids": lk.linked_control_ids,
                "rationale": lk.rationale,
            })
        })
        .collect();

    json!({
        "format_version": s.format_version,
        "assurance_id": s.assurance_id,
        "job_status": s.job_status,
        "result_quality": s.result_quality,
        "publication_status": s.publication_status,
        "catalog_version": s.catalog_version,
        "catalog_hash": s.catalog_hash,
        "portfolio_totals": s.portfolio_totals,
        "checks_count": s.checks_count,
        "observations_count": s.observations_count,
        "affected_policy_count": s.affected_policy_count,
        "family_summaries": s.family_summaries,
        "total_exception_count": s.total_exception_count,
        "truncated_exception_count": s.truncated_exception_count,
        "exceptions": exceptions,
        "evidence_stores": evidence_stores,
        "has_unavailable_required_store": s.has_unavailable_required_store,
        "corrective_links": corrective_links,
        "aud01_passed": s.aud01_passed,
        "aud02_passed": s.aud02_passed,
        "aud03_passed": s.aud03_passed,
    })
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Debug, Clone)]
struct ParallelTraceCounts {
    block_events: usize,
    block_worker_true: usize,
    policy_events: usize,
    policy_worker_true: usize,
}

fn count_parallel_trace_events(stderr: &str) -> ParallelTraceCounts {
    let mut c = ParallelTraceCounts {
        block_events: 0,
        block_worker_true: 0,
        policy_events: 0,
        policy_worker_true: 0,
    };
    for raw_line in stderr.lines() {
        let line = strip_ansi(raw_line);
        if !line.contains(PARALLEL_TRACE_TARGET) {
            continue;
        }
        let on_worker = line.contains("on_rayon_worker=true");
        if line.contains("ALM parallel block dispatch") {
            c.block_events += 1;
            if on_worker {
                c.block_worker_true += 1;
            }
        } else if line.contains("ALM parallel policy dispatch") {
            c.policy_events += 1;
            if on_worker {
                c.policy_worker_true += 1;
            }
        }
    }
    c
}

#[derive(Debug, Clone)]
struct RunCapture {
    label: String,
    report_digests: BTreeMap<String, String>,
    assurance_digest: String,
    accounting_expected_postable: u64,
    accounting_matched_groups: u64,
    accounting_unbalanced: u64,
    parallel_trace: ParallelTraceCounts,
    result_quality: String,
    publication_status: String,
    scenario_metrics_by_source_id: BTreeMap<String, Value>,
    assurance_summary: AssuranceEvidenceSummary,
}

fn assert_accounting_evidence(cap: &RunCapture) {
    assert!(
        cap.accounting_expected_postable > 0,
        "{}: expected_postable_events must be > 0 (got {})",
        cap.label,
        cap.accounting_expected_postable
    );
    assert!(
        cap.accounting_matched_groups > 0,
        "{}: matched_journal_groups must be > 0 (got {})",
        cap.label,
        cap.accounting_matched_groups
    );
    assert_eq!(
        cap.accounting_unbalanced, 0,
        "{}: unbalanced_journals must be 0",
        cap.label
    );
}

fn assert_parallel_trace(cap: &RunCapture, parallel: bool) {
    let t = &cap.parallel_trace;
    let single_thread = std::env::var("RAYON_NUM_THREADS").as_deref() == Ok("1");
    if parallel {
        assert!(
            t.block_events > 0,
            "{}: expected block parallel closure events, got {t:?}",
            cap.label
        );
        assert!(
            t.policy_events > 0,
            "{}: expected policy parallel closure events, got {t:?}",
            cap.label
        );
        if !single_thread {
            assert!(
                t.block_worker_true > 0,
                "{}: expected block parallel event with on_rayon_worker=true, got {t:?}",
                cap.label
            );
            assert!(
                t.policy_worker_true > 0,
                "{}: expected policy parallel event with on_rayon_worker=true, got {t:?}",
                cap.label
            );
        }
    } else {
        assert_eq!(
            t.block_events, 0,
            "{}: sequential run must emit 0 block parallel events, got {t:?}",
            cap.label
        );
        assert_eq!(
            t.policy_events, 0,
            "{}: sequential run must emit 0 policy parallel events, got {t:?}",
            cap.label
        );
    }
}

fn assert_cell_pins(cap: &RunCapture) {
    let pins = pins_for(&cap.label);
    for ((short, _), pin) in REPORT_FIELDS.iter().zip(pins.reports) {
        assert_eq!(
            cap.report_digests[*short], pin,
            "{}: report '{short}' diverged from 6865f43b pin",
            cap.label
        );
    }
    assert_eq!(
        cap.assurance_digest, pins.assurance,
        "{}: normalized assurance digest diverged from 6865f43b pin",
        cap.label
    );
}

fn assert_json_close_by_source_id(label: &str, path: &str, actual: &Value, expected: &Value) {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => {
            if let (Some(ai), Some(bi)) = (a.as_i64(), b.as_i64()) {
                assert_eq!(ai, bi, "{label}: {path} integer mismatch");
                return;
            }
            let af = a.as_f64().unwrap();
            let bf = b.as_f64().unwrap();
            let diff = (af - bf).abs();
            let tol = 1e-8_f64.max(bf.abs() * 1e-11);
            assert!(
                diff <= tol,
                "{label}: {path} drifted beyond reduction-order tolerance ({af} vs {bf}, diff={diff}, tol={tol})"
            );
        }
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(a.len(), b.len(), "{label}: {path} array length mismatch");
            for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
                assert_json_close_by_source_id(label, &format!("{path}[{i}]"), x, y);
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            assert_eq!(
                a.keys().collect::<BTreeSet<_>>(),
                b.keys().collect::<BTreeSet<_>>(),
                "{label}: {path} object key mismatch"
            );
            for (k, v) in a {
                assert_json_close_by_source_id(label, &format!("{path}.{k}"), v, &b[k]);
            }
        }
        _ => assert_eq!(actual, expected, "{label}: {path} mismatch"),
    }
}

fn execute_cell(
    label: &str,
    contracts_rel: &str,
    airg_rel: Option<&str>,
    parallel: bool,
    mode: &str,
    tmp: &Path,
) -> (RunCapture, PathBuf) {
    let data_dir = common::synthetic_data_dir();
    let data_s = data_dir.to_str().unwrap();
    let out_dir = tmp.join(format!("out_{label}_{mode}"));
    let out_s = out_dir.to_str().unwrap();
    let contracts = fixture(contracts_rel);
    let scenario_mode = airg_rel.is_some();
    let cfg_path = write_cfg(
        tmp,
        &format!("cfg_{label}_{mode}.json"),
        &contracts,
        parallel,
        scenario_mode,
        mode,
    );
    let cfg_s = cfg_path.to_str().unwrap();

    let (done_evt, _stdout, stderr) = if let Some(airg) = airg_rel {
        let scen_dir = fixture(airg);
        let scen_s = scen_dir.to_str().unwrap();
        run_cli(&[
            "run-scenarios",
            "--config",
            cfg_s,
            "--scenario-dir",
            scen_s,
            "--data-dir",
            data_s,
            "--output-dir",
            out_s,
        ])
    } else {
        run_cli(&[
            "run",
            "--config",
            cfg_s,
            "--data-dir",
            data_s,
            "--output-dir",
            out_s,
            "--dry-run",
            "--write-monthly-json",
        ])
    };

    let run_id = done_evt["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{label}: missing run_id in {done_evt}"))
        .to_string();
    let manifest = load_manifest(&out_dir, &run_id);

    let mut report_digests = BTreeMap::new();
    for (short, key) in REPORT_FIELDS {
        let val = manifest
            .get(key)
            .unwrap_or_else(|| panic!("{label}: manifest missing '{key}'"));
        assert!(
            val.is_object(),
            "{label}: manifest['{key}'] must be a non-null JSON object"
        );
        let digest = canonical_sha256(val);
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        report_digests.insert(short.to_string(), digest);
    }

    let acc = &manifest["accounting_verification"];
    let accounting_expected_postable =
        acc["expected_postable_events"].as_u64().unwrap_or_else(|| {
            panic!("{label}: missing accounting_verification.expected_postable_events")
        });
    let accounting_matched_groups = acc["matched_journal_groups"].as_u64().unwrap_or_else(|| {
        panic!("{label}: missing accounting_verification.matched_journal_groups")
    });
    let accounting_unbalanced = acc["unbalanced_journals"]
        .as_u64()
        .unwrap_or_else(|| panic!("{label}: missing accounting_verification.unbalanced_journals"));

    // Verify AIRG scenario coverage and map zero-based loaded indices back to CSV source IDs.
    let mut scenario_metrics_by_source_id = BTreeMap::new();
    if let Some(airg) = airg_rel {
        let source_ids: Vec<String> = read_airg_rows(&fixture(&format!("{airg}/UST_3m.csv")))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let expected_set: BTreeSet<&str> = ["1", "2", "3"].into_iter().collect();
        let actual_set: BTreeSet<&str> = source_ids.iter().map(String::as_str).collect();
        assert_eq!(
            actual_set, expected_set,
            "{label}: AIRG source IDs must be {{1, 2, 3}}"
        );

        let cov = &manifest["scenario_coverage"];
        assert_eq!(
            cov["expected_count"].as_u64(),
            Some(3),
            "{label}: scenario_coverage.expected_count"
        );
        assert_eq!(
            cov["completed_unique_count"].as_u64(),
            Some(3),
            "{label}: scenario_coverage.completed_unique_count"
        );
        assert_eq!(
            cov["total_attempts_received"].as_u64(),
            Some(3),
            "{label}: scenario_coverage.total_attempts_received"
        );
        assert_eq!(
            cov["retry_count"].as_u64(),
            Some(0),
            "{label}: scenario_coverage.retry_count"
        );
        for list_key in [
            "missing_ids",
            "duplicate_ids",
            "unexpected_ids",
            "retried_ids",
        ] {
            assert!(
                cov.get(list_key)
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty),
                "{label}: scenario_coverage.{list_key} must be empty, got {cov}"
            );
        }

        let sc_json = load_scenarios_json(&out_dir);
        assert!(
            sc_json
                .get("omitted_scenario_ids")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty),
            "{label}: omitted_scenario_ids must be empty"
        );
        let scenarios = sc_json["scenarios"]
            .as_array()
            .expect("scenarios array in *_scenarios.json");
        assert_eq!(scenarios.len(), 3, "{label}: expected 3 scenario summaries");

        let mut seen_indices = BTreeSet::new();
        let mut distinct_metrics = BTreeSet::new();
        for s in scenarios {
            let idx = s["scenario_index"].as_u64().expect("scenario_index") as usize;
            assert!(
                seen_indices.insert(idx),
                "{label}: duplicate scenario_index {idx}"
            );
            assert!(
                idx < source_ids.len(),
                "{label}: out-of-range scenario_index {idx}"
            );
            let src_id = source_ids[idx].clone();
            // Exclude elapsed_ms (timing measurement) from financial identity comparison.
            let financial = json!({
                "final_total_account_value": s["final_total_account_value"],
                "final_policy_count": s["final_policy_count"],
                "total_net_cash_flow": s["total_net_cash_flow"],
                "final_reserves": s["final_reserves"],
                "reserve_profile": s["reserve_profile"],
            });
            let metric_sig = canonical_sha256(&financial);
            assert!(
                distinct_metrics.insert(metric_sig),
                "{label}: scenarios must produce pairwise distinct financial metrics (collision on source ID {src_id})"
            );
            scenario_metrics_by_source_id.insert(src_id, financial);
        }
        assert_eq!(
            seen_indices,
            [0usize, 1, 2].into_iter().collect(),
            "{label}: loaded AIRG indices must be exactly {{0, 1, 2}}"
        );
    }

    let assurance_id = if scenario_mode {
        ASSURANCE_ID_SCEN
    } else {
        ASSURANCE_ID_SINGLE
    };
    let (aud_evt, _, _) = run_cli(&[
        "export-assurance",
        "--run-id",
        &run_id,
        "--output-dir",
        out_s,
        "--assurance-id",
        assurance_id,
    ]);
    assert_eq!(aud_evt["assurance_id"].as_str(), Some(assurance_id));

    let summary = load_assurance_artifact(&out_dir, assurance_id)
        .unwrap_or_else(|e| panic!("{label}: load_assurance_artifact failed: {e}"));
    assert_eq!(
        summary.run_id, run_id,
        "{label}: assurance artifact run_id mismatch"
    );
    assert_eq!(
        summary.assurance_id, assurance_id,
        "{label}: assurance_id mismatch"
    );
    assert!(
        summary.verify_digest(),
        "{label}: assurance verify_digest() failed"
    );
    assert_eq!(
        summary.job_status, "completed",
        "{label}: job_status must be completed"
    );
    assert!(
        summary.corrective_links.is_empty(),
        "{label}: clean run must have empty corrective_links"
    );

    let assurance_digest = canonical_sha256(&normalized_assurance(&summary));
    let cap = RunCapture {
        label: label.to_string(),
        report_digests,
        assurance_digest,
        accounting_expected_postable,
        accounting_matched_groups,
        accounting_unbalanced,
        parallel_trace: count_parallel_trace_events(&stderr),
        result_quality: format!("{:?}", summary.result_quality),
        publication_status: format!("{:?}", summary.publication_status),
        scenario_metrics_by_source_id,
        assurance_summary: summary,
    };
    (cap, out_dir)
}

#[test]
fn inline_reserve_coverage_matches_full_audit_baseline() {
    let tmp = tempfile::TempDir::new().unwrap();
    for (label, c, airg, par) in [
        ("single_canon_seq", "contracts.csv", None, false),
        ("single_canon_par", "contracts.csv", None, true),
        ("scen_cc_seq", "contracts.csv", Some("airg"), false),
        ("scen_cc_par", "contracts.csv", Some("airg"), true),
    ] {
        let (fc, fd) = execute_cell(label, c, airg, par, "full_audit", tmp.path());
        let (ic, id) = execute_cell(label, c, airg, par, "inline_invariants", tmp.path());
        let fa = load_manifest(&fd, &fc.assurance_summary.run_id);
        let im = load_manifest(&id, &ic.assurance_summary.run_id);
        let rel = |a: f64, b: f64| {
            if b == 0.0 {
                a == 0.0
            } else {
                (a - b).abs() <= 1e-9_f64.max(b.abs() * 1e-9)
            }
        };
        let rsv_m = &im["family_reconciliation_modes"]["reserve_coverage"];
        let rei_m = &im["family_reconciliation_modes"]["reinsurance"];
        let pop_m = &im["family_reconciliation_modes"]["population"];
        let cv_m = &im["family_reconciliation_modes"]["contract_value"];
        for (fam, m) in [
            ("reserve_coverage", rsv_m),
            ("reinsurance", rei_m),
            ("population", pop_m),
            ("contract_value", cv_m),
        ] {
            assert_eq!(m["effective"], "inline_invariants", "{label}: {fam}");
            assert_ne!(
                m.get("inline_unavailable").and_then(Value::as_bool),
                Some(true),
                "{label}: {fam}"
            );
        }
        {
            let (fc, ic) = (
                &fa["contract_value_verification"],
                &im["contract_value_verification"],
            );
            assert_eq!(
                ic["cohort_bias"]["percentiles_omitted"], true,
                "{label}: cv"
            );
            for k in "av01_passed av02_passed av03_passed applicable_policies_checked policy_month_count total_exception_count exceptions_truncated exception_counts_by_kind exceptions first_differing_event".split_whitespace() {
                assert_eq!(ic[k], fc[k], "{label}: cv.{k}");
            }
            let (fs, is) = (
                fc["block_scopes"].as_array().unwrap(),
                ic["block_scopes"].as_array().unwrap(),
            );
            assert_eq!(is.len(), fs.len(), "{label}: cv.block_scopes.len");
            for (i, (a, b)) in is.iter().zip(fs).enumerate() {
                for ik in "scenario_id block_id policy_month_count account_observations_checked exception_count"
                    .split_whitespace()
                {
                    assert_eq!(a[ik], b[ik], "{label}: cv.block_scopes[{i}].{ik}");
                }
                for fk in "closing_account_value_sum closing_policy_loans_sum closing_side_fund_sum abs_residual_sum"
                    .split_whitespace()
                {
                    assert!(
                        rel(a[fk].as_f64().unwrap(), b[fk].as_f64().unwrap()),
                        "{label}: cv.block_scopes[{i}].{fk}: {} vs {}",
                        a[fk],
                        b[fk]
                    );
                }
            }
            let (fb, ib) = (&fc["cohort_bias"], &ic["cohort_bias"]);
            assert_eq!(
                (
                    &ib["materiality_breached"],
                    &ib["sample_size"],
                    &ib["worst_record_id"]
                ),
                (
                    &fb["materiality_breached"],
                    &fb["sample_size"],
                    &fb["worst_record_id"]
                ),
                "{label}: cv.cohort_bias"
            );
            for fk in "max_abs_error signed_aggregate_diff abs_aggregate_diff mean_signed_bias"
                .split_whitespace()
            {
                assert!(
                    rel(ib[fk].as_f64().unwrap(), fb[fk].as_f64().unwrap()),
                    "{label}: cv.cohort_bias.{fk}"
                );
            }
        }
        {
            let (fp, ip) = (
                &fa["population_verification"],
                &im["population_verification"],
            );
            assert_eq!(
                ip["cohort_bias"]["percentiles_omitted"], true,
                "{label}: pop"
            );
            for k in "pop01_passed pop02_passed pop03_passed contractual_settlement_count total_exception_count exceptions_truncated exception_counts_by_kind exceptions first_differing_event".split_whitespace() {
                assert_eq!(ip[k], fp[k], "{label}: pop.{k}");
            }
            let (fb, ib) = (&fp["cohort_bias"], &ip["cohort_bias"]);
            assert_eq!(
                (
                    &ib["materiality_breached"],
                    &ib["sample_size"],
                    &ib["worst_record_id"]
                ),
                (
                    &fb["materiality_breached"],
                    &fb["sample_size"],
                    &fb["worst_record_id"]
                ),
                "{label}: pop.cohort_bias"
            );
            for fk in "max_abs_error signed_aggregate_diff abs_aggregate_diff mean_signed_bias"
                .split_whitespace()
            {
                assert!(
                    rel(ib[fk].as_f64().unwrap(), fb[fk].as_f64().unwrap()),
                    "{label}: pop.cohort_bias.{fk}"
                );
            }
            assert_eq!(
                ip["portfolio"]["policy_month_count"], fp["portfolio"]["policy_month_count"],
                "{label}: pop.portfolio.count"
            );
            assert!(
                rel(
                    ip["portfolio"]["observed_eom_sum"].as_f64().unwrap(),
                    fp["portfolio"]["observed_eom_sum"].as_f64().unwrap()
                ),
                "{label}: pop.portfolio.observed_eom_sum"
            );
        }
        for (field, keys) in [
            (
                "reserve_coverage_verification",
                "rsv01_passed rsv02_passed rsv03_passed total_exception_count exceptions_truncated exception_counts_by_kind exceptions first_differing_event expected_units_checked produced_observations_checked block_bridges_checked basis_scopes",
            ),
            (
                "reinsurance_verification",
                "rei01_passed rei02_passed rei03_passed total_exception_count exceptions_truncated exception_counts_by_kind exceptions first_differing_event observations_checked block_months_checked multi_scenario_blocks_checked",
            ),
        ] {
            let (fr, ir) = (&fa[field], &im[field]);
            assert_eq!(
                ir["cohort_bias"]["percentiles_omitted"], true,
                "{label}: {field}"
            );
            for k in keys.split_whitespace() {
                assert_eq!(ir[k], fr[k], "{label}: {field}.{k}");
            }
            if field == "reinsurance_verification" {
                let (fs, is) = (
                    fr["block_scopes"].as_array().unwrap(),
                    ir["block_scopes"].as_array().unwrap(),
                );
                assert_eq!(is.len(), fs.len(), "{label}: {field}.block_scopes.len");
                for (i, (a, b)) in is.iter().zip(fs).enumerate() {
                    for ik in
                        "scenario_id block_id observation_count exception_count".split_whitespace()
                    {
                        assert_eq!(a[ik], b[ik], "{label}: {field}.block_scopes[{i}].{ik}");
                    }
                    for fk in "ceded_cash_flow_abs_sum net_ceded_cash_flow_sum abs_residual_sum"
                        .split_whitespace()
                    {
                        assert!(
                            rel(a[fk].as_f64().unwrap(), b[fk].as_f64().unwrap()),
                            "{label}: {field}.block_scopes[{i}].{fk}: {} vs {}",
                            a[fk],
                            b[fk]
                        );
                    }
                }
            }
            let (fb, ib) = (&fr["cohort_bias"], &ir["cohort_bias"]);
            assert_eq!(
                (
                    &ib["materiality_breached"],
                    &ib["sample_size"],
                    &ib["worst_record_id"]
                ),
                (
                    &fb["materiality_breached"],
                    &fb["sample_size"],
                    &fb["worst_record_id"]
                ),
                "{label}: {field}"
            );
            for fk in "max_abs_error signed_aggregate_diff abs_aggregate_diff mean_signed_bias"
                .split_whitespace()
            {
                assert!(
                    rel(ib[fk].as_f64().unwrap(), fb[fk].as_f64().unwrap()),
                    "{label}: {field}.{fk}"
                );
            }
        }
    }
}

#[test]
fn fixtures_match_recorded_sha256() {
    verify_fixture_hashes_and_identities();
}

#[test]
fn single_run_reports_match_6865f43b_pins() {
    verify_fixture_hashes_and_identities();
    assert_eq!(
        pins_for("single_canon_seq").reports,
        pins_for("single_canon_par").reports
    );
    assert_eq!(
        pins_for("single_perm_seq").reports,
        pins_for("single_perm_par").reports
    );
    let tmp = tempfile::TempDir::new().unwrap();
    for (label, contracts, parallel) in SINGLE_CASES {
        let (cap, _out_dir) =
            execute_cell(label, contracts, None, parallel, "full_audit", tmp.path());
        assert_accounting_evidence(&cap);
        assert_parallel_trace(&cap, parallel);
        assert_cell_pins(&cap);
    }
}

#[test]
fn multi_scenario_reports_match_6865f43b_pins() {
    verify_fixture_hashes_and_identities();
    for (seq, par) in [
        ("scen_cc_seq", "scen_cc_par"),
        ("scen_cp_seq", "scen_cp_par"),
        ("scen_pc_seq", "scen_pc_par"),
        ("scen_pp_seq", "scen_pp_par"),
    ] {
        assert_eq!(pins_for(seq).reports, pins_for(par).reports);
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let mut ref_by_source_id: Option<BTreeMap<String, Value>> = None;
    for (label, contracts, airg, parallel) in SCEN_CASES {
        let (cap, _out_dir) = execute_cell(
            label,
            contracts,
            Some(airg),
            parallel,
            "full_audit",
            tmp.path(),
        );
        assert_accounting_evidence(&cap);
        assert_parallel_trace(&cap, parallel);
        assert_cell_pins(&cap);
        match &ref_by_source_id {
            None => ref_by_source_id = Some(cap.scenario_metrics_by_source_id.clone()),
            Some(expected) => {
                assert_eq!(
                    cap.scenario_metrics_by_source_id
                        .keys()
                        .collect::<BTreeSet<_>>(),
                    expected.keys().collect::<BTreeSet<_>>(),
                    "{label}: source Scenario ID keys shifted"
                );
                for (src_id, exp_val) in expected {
                    assert_json_close_by_source_id(
                        label,
                        &format!("scenario[{src_id}]"),
                        &cap.scenario_metrics_by_source_id[src_id],
                        exp_val,
                    );
                }
            }
        }
    }
}

#[test]
fn assurance_pins_detect_tampering_and_evidence_changes() {
    verify_fixture_hashes_and_identities();
    let tmp = tempfile::TempDir::new().unwrap();
    let (cap, clean_out) = execute_cell(
        "single_canon_seq",
        "contracts.csv",
        None,
        false,
        "full_audit",
        tmp.path(),
    );
    let base_digest = canonical_sha256(&normalized_assurance(&cap.assurance_summary));
    assert_eq!(base_digest, pins_for("single_canon_seq").assurance);

    let src_path = clean_out
        .join("runs")
        .join(format!("{ASSURANCE_ID_SINGLE}_assurance.json"));
    let src_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&src_path).unwrap()).unwrap();

    // 1. Artifact tampering on digest-covered fields fails both load_assurance_artifact and verify_digest().
    let tamper_dir = tmp.path().join("tamper_out");
    std::fs::create_dir_all(tamper_dir.join("runs")).unwrap();
    let tamper_file = tamper_dir
        .join("runs")
        .join(format!("{ASSURANCE_ID_SINGLE}_assurance.json"));

    let mut t1 = src_json.clone();
    t1["checks_count"] = json!(t1["checks_count"].as_u64().unwrap() + 1);
    std::fs::write(&tamper_file, serde_json::to_vec_pretty(&t1).unwrap()).unwrap();
    assert!(
        load_assurance_artifact(&tamper_dir, ASSURANCE_ID_SINGLE).is_err(),
        "tampered checks_count must fail load_assurance_artifact"
    );
    let parsed_t1: AssuranceEvidenceSummary = serde_json::from_value(t1).unwrap();
    assert!(
        !parsed_t1.verify_digest(),
        "tampered checks_count must fail verify_digest()"
    );

    let mut t2 = src_json.clone();
    assert!(!t2["family_summaries"].as_array().unwrap().is_empty());
    let prev_passed = t2["family_summaries"][0]["passed_count"].as_u64().unwrap();
    t2["family_summaries"][0]["passed_count"] = json!(prev_passed + 1);
    std::fs::write(&tamper_file, serde_json::to_vec_pretty(&t2).unwrap()).unwrap();
    assert!(
        load_assurance_artifact(&tamper_dir, ASSURANCE_ID_SINGLE).is_err(),
        "tampered family_summaries[0].passed_count must fail load_assurance_artifact"
    );
    let parsed_t2: AssuranceEvidenceSummary = serde_json::from_value(t2).unwrap();
    assert!(
        !parsed_t2.verify_digest(),
        "tampered family_summaries[0].passed_count must fail verify_digest()"
    );

    // 2. Normalized digest sensitivity to substantive changes.
    let mut s_fam = cap.assurance_summary.clone();
    s_fam.family_summaries[0].passed_count += 1;
    assert_ne!(canonical_sha256(&normalized_assurance(&s_fam)), base_digest);

    let mut s_cnt = cap.assurance_summary.clone();
    s_cnt.checks_count += 1;
    assert_ne!(canonical_sha256(&normalized_assurance(&s_cnt)), base_digest);

    let mut s_exc = cap.assurance_summary.clone();
    s_exc.total_exception_count += 1;
    s_exc.exceptions.push(AssuranceExceptionRecord {
        exception_id: "syn-0001".to_string(),
        family: ControlFamily::Rsv,
        control_id: "RSV-02".to_string(),
        severity: AssuranceExceptionSeverity::RequiredFailure,
        comparison_rule: "synthetic".to_string(),
        message: "synthetic exception".to_string(),
        basis: Some("statutory".to_string()),
        block_id: Some("b0".to_string()),
        scenario_index: Some(0),
        policy_id: Some("1001".to_string()),
        period_month: Some(1),
        expected: Some(100.0),
        actual: Some(99.0),
        signed_difference: Some(-1.0),
        abs_difference: Some(1.0),
        tolerance: Some(0.01),
        source_evidence: "reserve_coverage_verification".to_string(),
        replay_reference: Some(format!("{}:policy=1001", s_exc.run_id)),
    });
    assert_ne!(canonical_sha256(&normalized_assurance(&s_exc)), base_digest);

    // Substantive replay_reference suffix (:policy=...) must affect normalized digest even when run_id changes.
    let mut s_exc_alt = s_exc.clone();
    let orig_run_id = s_exc.run_id.clone();
    s_exc_alt.run_id = "different-run-uuid".to_string();
    for ex in &mut s_exc_alt.exceptions {
        if let Some(rr) = &mut ex.replay_reference {
            *rr = rr.replace(&orig_run_id, "different-run-uuid");
        }
    }
    assert_eq!(
        canonical_sha256(&normalized_assurance(&s_exc_alt)),
        canonical_sha256(&normalized_assurance(&s_exc)),
        "run_id scrub inside replay_reference must be invariant"
    );
    let mut s_exc_diff_pol = s_exc.clone();
    s_exc_diff_pol.exceptions[1].replay_reference =
        Some(format!("{}:policy=2001", s_exc_diff_pol.run_id));
    assert_ne!(
        canonical_sha256(&normalized_assurance(&s_exc_diff_pol)),
        canonical_sha256(&normalized_assurance(&s_exc)),
        "substantive :policy= suffix in replay_reference must be preserved"
    );

    let mut s_pub = cap.assurance_summary.clone();
    s_pub.publication_status = match s_pub.publication_status {
        PublicationStatus::Blocked => PublicationStatus::Eligible,
        _ => PublicationStatus::Blocked,
    };
    assert_ne!(canonical_sha256(&normalized_assurance(&s_pub)), base_digest);

    let mut s_store = cap.assurance_summary.clone();
    if let Some(st) = s_store.evidence_stores.first_mut() {
        st.status = StoreAvailability::Unavailable;
    } else {
        s_store
            .evidence_stores
            .push(actuarial_math::common::EvidenceStoreStatus {
                store: EvidenceStoreKind::ManifestStore,
                store_name: "runs_dir".to_string(),
                required: true,
                status: StoreAvailability::Unavailable,
                detail: "synthetic".to_string(),
            });
    }
    assert_ne!(
        canonical_sha256(&normalized_assurance(&s_store)),
        base_digest
    );

    // 3. Normalized digest invariance to documented excluded volatile fields.
    // (a) Changing manifest_sha256, summary_digest, detail, and evidence_stores[].detail alone.
    let mut s_vol = cap.assurance_summary.clone();
    s_vol.manifest_sha256 = "f".repeat(64);
    s_vol.summary_digest = "d".repeat(64);
    s_vol.detail = "volatile free text detail".to_string();
    for st in &mut s_vol.evidence_stores {
        st.detail = "volatile store detail".to_string();
    }
    assert_eq!(canonical_sha256(&normalized_assurance(&s_vol)), base_digest);

    // (b) Changing run_id and replay_bundle_digest coherently with exception replay_reference.
    let orig_run_id = s_vol.run_id.clone();
    let orig_bundle_prefix = s_vol
        .replay_bundle_digest
        .as_deref()
        .map(|d| d[..d.len().min(12)].to_string());
    let new_run_id = "00000000-0000-0000-0000-000000000000".to_string();
    let new_bundle_digest = "e".repeat(64);
    s_vol.run_id = new_run_id.clone();
    s_vol.replay_bundle_digest = Some(new_bundle_digest.clone());
    for ex in &mut s_vol.exceptions {
        if let Some(rr) = &mut ex.replay_reference {
            *rr = rr.replace(&orig_run_id, &new_run_id);
            if let Some(ref p) = orig_bundle_prefix {
                *rr = rr.replace(
                    &format!("bundle={p}"),
                    &format!("bundle={}", &new_bundle_digest[..12]),
                );
            }
        }
    }
    assert_eq!(canonical_sha256(&normalized_assurance(&s_vol)), base_digest);
}

/// Collects every matrix cell independently without asserting HEAD-only
/// `rips::alm::parallel` events (baseline `6865f43b` predates that
/// instrumentation). Verifies every cell against `PIN_MATRIX` and reports any
/// seq-vs-par or permutation differences.
#[test]
#[ignore = "baseline capture/verify helper; run against 6865f43ba3934cac80ff23b07f9c0c8037748655"]
fn capture_766_baseline_digests() {
    verify_fixture_hashes_and_identities();
    let tmp = tempfile::TempDir::new().unwrap();
    let mut all = Vec::new();
    for (label, contracts, parallel) in SINGLE_CASES {
        all.push(execute_cell(label, contracts, None, parallel, "full_audit", tmp.path()).0);
    }
    for (label, contracts, airg, parallel) in SCEN_CASES {
        all.push(
            execute_cell(
                label,
                contracts,
                Some(airg),
                parallel,
                "full_audit",
                tmp.path(),
            )
            .0,
        );
    }
    for cap in &all {
        assert_accounting_evidence(cap);
        assert_cell_pins(cap);
        println!(
            "{}: quality={} pub={} acc=({}/{}/{}) trace(blk={}/{}, pol={}/{}) OK",
            cap.label,
            cap.result_quality,
            cap.publication_status,
            cap.accounting_expected_postable,
            cap.accounting_matched_groups,
            cap.accounting_unbalanced,
            cap.parallel_trace.block_events,
            cap.parallel_trace.block_worker_true,
            cap.parallel_trace.policy_events,
            cap.parallel_trace.policy_worker_true,
        );
    }
}

#[test]
fn term_20_age_34_new_business_passes_reserve_coverage_and_export_assurance() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut csv = std::fs::read_to_string(fixture("contracts.csv")).expect("read contracts.csv");
    if !csv.ends_with('\n') {
        csv.push('\n');
    }
    csv.push_str("2013,TERM_20,34,M,NS,200000,1000,Annual,2026-01-01\n");
    csv.push_str("2014,TERM_20,34,F,NS,200000,1000,Annual,2026-01-01\n");
    let temp_contracts = tmp.path().join("contracts_age34.csv");
    std::fs::write(&temp_contracts, csv).expect("write temp contracts.csv");

    for mode in ["full_audit", "inline_invariants"] {
        let (cap, out_dir) = execute_cell(
            "age34_newbiz",
            temp_contracts.to_str().unwrap(),
            None,
            false,
            mode,
            tmp.path(),
        );
        let manifest = load_manifest(&out_dir, &cap.assurance_summary.run_id);
        let rsv = &manifest["reserve_coverage_verification"];
        assert_eq!(
            rsv["rsv01_passed"].as_bool(),
            Some(true),
            "{mode}: rsv01_passed"
        );
        assert_eq!(
            rsv["rsv02_passed"].as_bool(),
            Some(true),
            "{mode}: rsv02_passed"
        );
        assert_eq!(
            rsv["rsv03_passed"].as_bool(),
            Some(true),
            "{mode}: rsv03_passed"
        );
        assert!(
            rsv["expected_units_checked"].as_u64().unwrap_or(0) > 0,
            "{mode}: expected_units_checked"
        );
        assert!(
            rsv["produced_observations_checked"].as_u64().unwrap_or(0) > 0,
            "{mode}: produced_observations_checked"
        );
        assert_eq!(
            rsv["total_exception_count"].as_u64(),
            Some(0),
            "{mode}: total_exception_count"
        );
        assert!(
            rsv.get("exception_counts_by_kind")
                .and_then(Value::as_object)
                .is_none_or(|m| m.is_empty()),
            "{mode}: exception_counts_by_kind must be absent or empty"
        );
    }
}
