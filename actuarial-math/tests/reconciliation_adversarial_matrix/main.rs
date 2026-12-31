//! Pure-reconciler adversarial matrix pinned at `6865f43ba3934cac80ff23b07f9c0c8037748655`
//! and updated for canonical cohort-bias ordering in `#809`, exception accounting/parity in `#810`,
//! and policy-month duplicate/interior-gap detection in `#812` (37 -> 39 cases),
//! block-cash sequencing in `#817` (39 -> 41 cases), omitted individual
//! balance/line detection in `#819` (41 -> 43 cases), never-observed balance
//! detection via `expected_presence` in `#827` (43 -> 44 cases), and missing
//! policy-treaty observation roster detection in `#828` (44 -> 45 cases).
//!
//! Compact JSON SHA-256 (`sha256_hex(&serde_json::to_vec(v)?)`), locked `serde_json 1.0.154` /
//! `zmij 1.0.23` (`float_roundtrip`), no numeric rounding. Covers all 6 pure reconcilers.

use std::collections::{BTreeMap, BTreeSet};

use actuarial_math::common::manifest::sha256_hex;
use actuarial_math::common::numerical::NumericalPolicy;
use serde::Serialize;

mod accounting;
mod asset;
mod contract_value;
mod population;
mod reinsurance;
mod reserve_coverage;

#[derive(Clone)]
pub struct CaseSpec {
    pub id: &'static str,
    pub run: fn() -> String,
}

#[macro_export]
macro_rules! cases { ($prefix:literal: $($name:ident),+ $(,)?) => { vec![$(CaseSpec { id: concat!($prefix, "/", stringify!($name)), run: $name }),+] }; }
#[macro_export]
macro_rules! cnt { ($($k:expr => $n:expr);* $(;)?) => { [$(($k, $n)),*] }; }
#[macro_export]
macro_rules! pins { ($($id:expr => $hex:expr);* $(;)?) => { &[$(($id, $hex)),*] }; }

pub fn policy() -> NumericalPolicy {
    NumericalPolicy::default_policy()
}

pub fn pin_digest<T: Serialize>(v: &T) -> String {
    sha256_hex(&serde_json::to_vec(v).expect("serialize report"))
}

/// Deterministic permutation: reverse slice, then interleave even/odd indices.
pub fn shuffle_det<T: Clone>(items: &[T]) -> Vec<T> {
    let rev: Vec<T> = items.iter().rev().cloned().collect();
    rev.iter()
        .step_by(2)
        .chain(rev.iter().skip(1).step_by(2))
        .cloned()
        .collect()
}

pub fn all_cases() -> Vec<CaseSpec> {
    [
        population::cases(),
        contract_value::cases(),
        reinsurance::cases(),
        reserve_coverage::cases(),
        asset::cases(),
        accounting::cases(),
    ]
    .concat()
}

/// Baseline digests generated at `6865f43ba3934cac80ff23b07f9c0c8037748655` (`cargo test --locked`),
/// with canonical cohort-bias ordering re-pins under `#809` (`reserve_coverage/{clean,shuffled_ids}`,
/// `asset/{shuffled_ids,overflow_256}`, `accounting/{shuffled_ids,multi_failure_ordering,overflow_256}`),
/// exception accounting/post-sort truncation/`first_differing_event` re-pins under `#810`
/// (`population/{duplicate_evidence,missing_evidence,multi_failure_ordering,overflow_256}`,
/// `asset/{missing_evidence,multi_failure_ordering}`), and `#812` policy-month sequencing
/// re-pins (`{population,contract_value}/duplicate_evidence`) plus new cases
/// (`{population,contract_value}/interior_month_gap`; leading-gap `missing_evidence` pins unchanged),
/// and `#817` new block-cash sequencing cases (`asset/{duplicate_block_cash,interior_block_month_gap}`),
/// and `#819` new omitted-balance/line cases (`contract_value/omitted_balance`, `reinsurance/omitted_line`),
/// and `#827` new never-observed-balance case (`contract_value/never_observed_balance`),
/// and `#828` new missing-observation roster case (`reinsurance/missing_observation`),
/// and `#861` (`arch-023.json`) `ContractValueScopeSummary.account_observations_checked`
/// re-pin of the 9 `contract_value/*` cases (all 36 non-`contract_value` pins unchanged),
/// and `#864` (`arch-024.json`) `!sok`/`!net_ok` fix in `reinsurance_reconciliation.rs:767,773`
/// re-pinning the 8 `reinsurance/*` cases (all 37 non-`reinsurance` pins unchanged),
/// and `#852` (`arch-025.json`) Option 1 adding `CohortBiasSummary.reference_abs_sum`
/// (re-pinning all 45 cases; every `shuffled_ids` pin remains identical to `clean`).
const PINS: &[(&str, &str)] = pins![
    "population/clean" => "c5d6940230bf21e7cd2194c367c2e62eb2a0925e769fbd843683148aef3fe72d";
    "population/shuffled_ids" => "c5d6940230bf21e7cd2194c367c2e62eb2a0925e769fbd843683148aef3fe72d";
    "population/duplicate_evidence" => "846a196f919650a750e91a810481d16b85538b999af9f7c1af978c755ed030eb";
    "population/missing_evidence" => "a7b57c28adeb9fe9278a9c53aa7ebc649525d36514625fba6f5c461dca6abd84";
    "population/interior_month_gap" => "aa2c169f363cf9d4c9fe73c87a3f62cf6473b8a47af54357b57330d7296cea9e";
    "population/multi_failure_ordering" => "8546430a87afb1cf8f49b88719afb0eb9f8ee9c07877f158f198507ef4e4ed55";
    "population/overflow_256" => "efe80c283a0c90310f99873124c5bc85b67e42d4d50bd9bcedaf06b9e930b830";
    "contract_value/clean" => "44413f3d47d4e15ac26e9fdff7ccb6143970ab83d8384a36061db1f410b0a81f";
    "contract_value/shuffled_ids" => "44413f3d47d4e15ac26e9fdff7ccb6143970ab83d8384a36061db1f410b0a81f";
    "contract_value/duplicate_evidence" => "6349f7234b8d01840e3452c9f74a8522057a271bcfc2dcea90238034b9004605";
    "contract_value/missing_evidence" => "0f76c04bd5b6a86b5a6630440262341c6b11fb9ec34133f97941d8887bed6290";
    "contract_value/interior_month_gap" => "3a431cb35c8eea23abfe87a257994b0dad70788b10efbbaecbdaa326aa03c68a";
    "contract_value/omitted_balance" => "f36410d5c968577928ba0db8e18bfb54b601efda111dc35ab62197288fa3ac04";
    "contract_value/never_observed_balance" => "b601cfdb9afd83a9f7d0cd6608430a4d27316ed36281e6b73ba22375143f2214";
    "contract_value/multi_failure_ordering" => "44090148489e0584af881736b70194c87b5251cfd9dc67822e0d0ca92db6ca04";
    "contract_value/overflow_256" => "26e7c38647e0a3d0bac25918f1369ae87df9be2f733c87d956a6af3960a6671b";
    "reinsurance/clean" => "fde4efcacc5b00fba8e6f4b1dd030ff37459d1d92ffc11c5352f9caef051f9b6";
    "reinsurance/shuffled_ids" => "fde4efcacc5b00fba8e6f4b1dd030ff37459d1d92ffc11c5352f9caef051f9b6";
    "reinsurance/duplicate_evidence" => "00fc61eb60b855111ac2396fb0d9b07dced8a084d9a72f7497b08154e79ebc79";
    "reinsurance/missing_evidence" => "4c77d8133b61386797d5581303968900d4489f4b7212b1453358c7b5a4c515e3";
    "reinsurance/omitted_line" => "4efdfd326f8e407c7041a55a3cb8cd0660d056d65352319a56d25b4a2a4ec745";
    "reinsurance/missing_observation" => "cc46be49d4c790d9f3a7f494aaf100dfde25318aa837107cecd31ba8911f1ab3";
    "reinsurance/multi_failure_ordering" => "e5efe40e969579a17bcf939743faae3bc6317b1a9829027a6135c971dc41bd6a";
    "reinsurance/overflow_256" => "dea37f3c76f9932e6ae7c2147ab729a6975f4b0633f9b3bd6f77d9ac48e018ff";
    "reserve_coverage/clean" => "4e8048f8d3de21d0e3cb592515261578260f1e7db6f8e8ba8d3fbaf056842169";
    "reserve_coverage/shuffled_ids" => "4e8048f8d3de21d0e3cb592515261578260f1e7db6f8e8ba8d3fbaf056842169";
    "reserve_coverage/duplicate_evidence" => "71bdd06f81fe42a50dd69b0e65e4c2718745085226e9cfc3ab2561b3b7dafbac";
    "reserve_coverage/missing_evidence" => "53bb8891a28124afbbb66a746a6ca6657369353249cf1cb99175dfd0100b02f7";
    "reserve_coverage/multi_failure_ordering" => "46a95a8ed034df51eb652562d1c539d300f894765ad856b6481a9338c097502c";
    "reserve_coverage/carry_failures" => "8a013bd29cd8bf7c1f205c54045decd0332602e51c0c21691b37399e8c122847";
    "reserve_coverage/overflow_256" => "feb39c43cdf1454dd35bef6f35f3c339800411f635a0b0bb8230ca6ae8867f8e";
    "asset/clean" => "2987fd272bfc745c9dd156645dd9e2b7308a93704c2fee1cd8fe7afdad11d4c3";
    "asset/shuffled_ids" => "2987fd272bfc745c9dd156645dd9e2b7308a93704c2fee1cd8fe7afdad11d4c3";
    "asset/duplicate_evidence" => "4d9dddb5d616d15ee0b113ee22a47d56d86f3ac7e8db29c25fce490971482fec";
    "asset/duplicate_block_cash" => "996745febafd563b0c49e2956171fede8d0dd10b9092079f861095794fee86c4";
    "asset/missing_evidence" => "7bb1ea12a792c54b749fc1c3940ae71dc58b0af4a543e752233143f843a32d0f";
    "asset/interior_block_month_gap" => "ff01f89d04e0738f5846970ba395740c830d1e01dd946870be75c3fd84d90501";
    "asset/multi_failure_ordering" => "9c22bd4343678be0a30409ec815c5a24eb329007dda56e1f39ded923f6a500d2";
    "asset/overflow_256" => "489df70c1f955ef86e509f91dc74b2a7bcd10d240d5e2202455333418e62d98a";
    "accounting/clean" => "5fe5f4b615cb559baa92e3d5aa12273fb0a72ba5b1e7a06cd3c5c4234e20fd98";
    "accounting/shuffled_ids" => "5fe5f4b615cb559baa92e3d5aa12273fb0a72ba5b1e7a06cd3c5c4234e20fd98";
    "accounting/duplicate_evidence" => "e6e25a404b3c16fe9e294602e17eda0a5782a491bd6f23ef12668e2f957bfeb8";
    "accounting/missing_evidence" => "2435a2bd84c042f47d21e954e36f31721437a092ca785a38b751fa20b740c257";
    "accounting/multi_failure_ordering" => "e8722408e9a76aaf95cd4f3ec65a3c5af4da3b871905db9e0360a57a0a3083d8";
    "accounting/overflow_256" => "ceeac9f75fca99920273c2bbb66308042c021f14f72a10009527ef66f98d64d9";
];

fn is_lower_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_pin_table(
    ids: &[&str],
    pins: &[(&str, &str)],
    exec: &BTreeSet<&str>,
) -> Result<(), String> {
    let mut sc = BTreeSet::new();
    for &id in ids {
        if !sc.insert(id) {
            return Err(format!("duplicate case `{id}`"));
        }
    }
    let mut sp = BTreeSet::new();
    for &(id, hex) in pins {
        if !sp.insert(id) || !is_lower_hex64(hex) || !sc.contains(id) {
            return Err(format!("bad/duplicate/extra pin `{id}`: `{hex}`"));
        }
    }
    for &id in &sc {
        if !sp.contains(id) || !exec.contains(id) {
            return Err(format!("missing pin or unexecuted case `{id}`"));
        }
    }
    Ok(())
}

#[test]
fn pin_validator_rejects_bad_tables() {
    let ids = ["a/clean", "b/clean"];
    let h = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let ok: BTreeSet<&str> = ids.into_iter().collect();
    let part: BTreeSet<&str> = ["a/clean"].into_iter().collect();
    let chk =
        |i: &[&str], p: &[(&str, &str)], e: &BTreeSet<&str>| validate_pin_table(i, p, e).is_ok();
    assert!(chk(&ids, &[("a/clean", h), ("b/clean", h)], &ok));
    assert!(!chk(&ids, &[("a/clean", h)], &ok));
    assert!(!chk(
        &ids,
        &[("a/clean", h), ("b/clean", h), ("c/x", h)],
        &ok
    ));
    assert!(!chk(&ids, &[("a/clean", h), ("a/clean", h)], &ok));
    assert!(!chk(&ids, &[("a/clean", "XYZ"), ("b/clean", h)], &ok));
    assert!(!chk(&ids, &[("a/clean", h), ("b/clean", h)], &part));
    assert!(!chk(&["a/clean", "a/clean"], &[("a/clean", h)], &part));
}

#[test]
fn matrix_enforces_all_45_pinned_cases() {
    let cases = all_cases();
    assert_eq!(cases.len(), 45);
    let ids: Vec<&str> = cases.iter().map(|c| c.id).collect();
    let mut exec = BTreeSet::new();
    let mut got = Vec::with_capacity(cases.len());
    for c in &cases {
        assert!(exec.insert(c.id), "duplicate case `{}`", c.id);
        let d = (c.run)();
        assert!(is_lower_hex64(&d), "malformed digest for `{}`: `{d}`", c.id);
        got.push((c.id, d));
    }
    validate_pin_table(&ids, PINS, &exec).expect("pin table completeness failed");
    let map: BTreeMap<&str, &str> = PINS.iter().copied().collect();
    for (id, actual) in got {
        assert_eq!(actual, map[id], "digest mismatch for `{id}`");
    }
}

#[test]
fn shuffled_pins_match_clean_pins() {
    let map: BTreeMap<&str, &str> = PINS.iter().copied().collect();
    for family in [
        "population",
        "contract_value",
        "reinsurance",
        "reserve_coverage",
        "asset",
        "accounting",
    ] {
        let clean = format!("{family}/clean");
        let shuffled = format!("{family}/shuffled_ids");
        assert_eq!(
            map[shuffled.as_str()],
            map[clean.as_str()],
            "shuffled_ids pin must match clean pin for `{family}`"
        );
    }
}

#[test]
#[ignore = "baseline digest generator; run with RIPS_PRINT_RECON_PINS=1"]
fn print_reconciliation_matrix_digests() {
    assert_eq!(std::env::var("RIPS_PRINT_RECON_PINS").as_deref(), Ok("1"));
    let cases = all_cases();
    assert_eq!(cases.len(), 45);
    let mut seen = BTreeSet::new();
    for c in &cases {
        assert!(seen.insert(c.id), "duplicate case `{}`", c.id);
        println!("    (\"{}\", \"{}\"),", c.id, (c.run)());
    }
}
