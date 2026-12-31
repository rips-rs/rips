# 07: Run Manifest & Results Viewer

**Date**: 2026-03-21
**Status**: Completed
**Note**: The rips-web Axum portal referenced in this document was retired and consolidated into the Go rips-server. The actuarial-math functions described here (hash_directory, build_lineage_for_basis, etc.) are now consumed via the `rips-engine inspect` subcommand.

## Overview

Closes the audit trust chain by recording what inputs the engine consumed at runtime and providing a portal page to verify those inputs against current data files.

Previously, the audit portal showed current file hashes (products, assumptions, rate tables, lineage fingerprints), but there was no record linking a specific projection run to the exact inputs it consumed. An auditor couldn't confirm "run #X used these exact inputs."

This implementation:
1. Extracts shared hashing/lineage code into `actuarial-math` (single source of truth)
2. Defines a `RunManifest` struct that records input hashes + lineage fingerprints as JSON
3. Wires manifest writing into `alm_real_benchmark`
4. Adds a portal run viewer with hash verification

## Implementation Details

### Phase 1: Shared Code in actuarial-math

**New module**: `actuarial-math/src/common/manifest.rs`

Key functions extracted/created:
- `hash_directory(base: &Path) -> ActuarialResult<BTreeMap<String, String>>` — recursive SHA-256 using `git::compute_file_hash()`. Returns `BTreeMap` for deterministic JSON output.
- `build_lineage_for_basis()` — moved from `rips-web/src/lineage_builder.rs`. Builds `TableLineage` from a `BasisAssumptions` config.
- `build_adjustment_reference()` — moved from `rips-web/src/lineage_builder.rs`. Converts `MortalityAdjustmentConfig` to `ComponentReference`.
- `build_manifest_inputs(data_dir: &Path)` — scans products, assumptions, rate tables; computes lineage fingerprints.
- `write_manifest()` / `write_monthly_results()` — write JSON to `output/runs/`.

The `RunManifest` struct records:
- Run metadata (id, name, created_at, projection_start_date, data_dir)
- Input hashes (product_hashes, assumption_hashes, rate_table_hashes, lineage_fingerprints)
- Run results (status, policy counts, transaction count, blocks, elapsed_ms)

`rips-web/src/hashing.rs` and `lineage_builder.rs` were refactored to delegate to `actuarial-math` functions, eliminating duplicate code.

### Phase 2: Serializable ALM Types

Added `#[derive(Serialize, Deserialize)]` to:
- `MonthlyBlockResult` (`insurance-core/src/alm/types.rs`)
- `BlockCashFlows` (`insurance-core/src/alm/types.rs`)
- `AssetPortfolio` (`insurance-core/src/alm/types.rs`)
- `BondHolding` (`insurance-core/src/alm/bond_portfolio.rs`)

### Phase 3: Benchmark Integration

`alm_real_benchmark` now writes a manifest and monthly results after the ALM run:
1. Calls `build_manifest_inputs("data/")` to compute all input hashes
2. Merges with run results into a `RunManifest`
3. Writes `output/runs/{uuid}.json` and `output/runs/{uuid}_monthly.json`

### Phase 4: Portal Run Viewer

**State changes** (`rips-web/src/state.rs`):
- `RunEntry` struct with `manifest: RunManifest` and `has_monthly_data: bool`
- `AppState` gains `runs: Vec<RunEntry>` and `output_dir: PathBuf`
- `--output-dir` CLI arg (default: `output`)
- Runs loaded from `{output_dir}/runs/*.json` at startup (skipping `*_monthly.json`)

**Routes** (`rips-web/src/routes/runs.rs`):

| Route | Template | Purpose |
|---|---|---|
| `GET /runs` | `runs.html` | List runs: name, date, status, policy count |
| `GET /runs/{id}` | `run_detail.html` | Manifest: all recorded input hashes, summary stats |
| `GET /runs/{id}/verify` | `run_verify.html` | Recorded hash vs current hash, green/red |
| `GET /runs/{id}/results` | `run_results.html` | Monthly results per block (from monthly JSON) |

The verify page recomputes current hashes via `build_manifest_inputs()` and compares each entry against the manifest's recorded values.

## Key Decisions

- **BTreeMap over HashMap** for manifest fields: ensures deterministic JSON output, important for reproducibility and diffing.
- **Single source of truth in actuarial-math**: hashing and lineage building live in one place; both the engine and portal call the same code.
- **Minimal deserialization for monthly results**: the portal uses lightweight `MonthlyResult`/`CashFlowsResult` structs rather than importing insurance-core types, avoiding a dependency.
- **Verify recomputes on each request**: avoids caching stale hashes — the whole point is to detect changes since the run.

## Testing

7 unit tests in `actuarial-math/src/common/manifest.rs`:
- `test_hash_directory_deterministic` — same directory produces same hashes
- `test_hash_directory_uses_btreemap` — keys are sorted
- `test_hash_matches_git_compute_file_hash` — consistency with existing hash function
- `test_write_manifest_creates_file` — write + read round-trip
- `test_manifest_json_deterministic` — BTreeMap ordering in JSON
- `test_build_adjustment_reference` — ComponentReference metadata
- `test_build_lineage_for_basis_basic` — lineage construction with file hash

## Code Locations

| What | Path |
|---|---|
| Manifest module | `actuarial-math/src/common/manifest.rs` |
| Module registration | `actuarial-math/src/common/mod.rs` |
| ALM type serialization | `insurance-core/src/alm/types.rs`, `bond_portfolio.rs` |
| Benchmark integration | `demo/src/bin/alm_real_benchmark.rs` |
| Portal state (runs) | `rips-web/src/state.rs` |
| Portal routes | `rips-web/src/routes/runs.rs` |
| Templates | `rips-web/templates/runs.html`, `run_detail.html`, `run_verify.html`, `run_results.html` |
| Refactored wrappers | `rips-web/src/hashing.rs`, `rips-web/src/lineage_builder.rs` |

## Verification Steps

1. `cargo run -p rips-demo --release --bin alm_real_benchmark` — produces `output/runs/{uuid}.json`
2. `cat output/runs/*.json | python3 -m json.tool` — hashes present
3. `sha256sum data/tables/mortality/2024_cso.csv` matches the hash in the manifest
4. `cargo run -p rips-web -- --data-dir data/ --output-dir output/ --bind 127.0.0.1:3030`
5. Browse `/runs` — run appears in list
6. Click run — detail shows all recorded hashes
7. Click "Verify" — all green (data hasn't changed since run)
8. Edit a data file, restart portal — verify shows red for that file
