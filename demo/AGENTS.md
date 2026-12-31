# demo — Runnable Demos, Benchmarks, and Experiments

Workspace member crate (`rips-demo`) for demo binaries.

## Running
```bash
cargo run -p rips-demo --bin <name>          # debug mode
cargo run -p rips-demo --bin <name> --release # release mode (use for benchmarks)
```

## Key Demos & Regression Benchmarks
Run `ls demo/src/bin/` for the full set of binaries in `rips-demo`; below are the primary walkthroughs and load-bearing regression benchmarks:
- `attribution_demo` — Assumption attribution waterfall on a 20-year term product
- `ul_projection_demo` — Single UL policy projection walkthrough
- `alm_demo` — ALM orchestrator with SimpleAsset + BondPortfolio side-by-side
- `ul_benchmark` — Raw UL engine performance (10K contracts, affinity grouping)
- `ul_banded_benchmark` — A/B comparison of flat vs banded-COI hot-path overhead (10K contracts, best-of-5)
- `policy_id_clone_bench` — Micro-benchmark for `assumptions.policy_id` cloning in `build_cycle_context_impl` (10K contracts × 600 months, empty vs populated)
- `inner_loop_pv_bench` — Reserve inner-loop PV benchmark (500 policies × 600 months, best-of-5 + numerical reserve sum)
- `scenario_gen_benchmark` — `ScenarioGenerator::generate()` throughput with the verified NAIC GOES Treasury params (scen/sec, ns/scenario·month, held memory) at GOES scales; see [docs/performance/scenario_generation_decoupling.md](../docs/performance/scenario_generation_decoupling.md)
- `goes_full_comparison` — RIPS GOES-faithful Treasury-yield percentile grid (p5/p50/p95 over 10K scenarios, horizon × tenor) for the distributional half of the verification; `--tsv` emits a machine-readable grid to merge against the full GOES population in ClickHouse, `--anchored` uses the GOES-faithful mean-anchored state fit (closes the long-horizon median drift). Reads the initial curve from the local SERT file (skip-if-absent). See [docs/verification/goes_verification_report.md](../docs/verification/goes_verification_report.md)
- `alm_benchmark` — ALM outer loop + reserve benchmarks (synthetic data)
- `alm_real_benchmark` — Full ALM pipeline with real data files (TOML/CSV loading)
- `reinsurance_demo` — Coinsurance and YRT treaty application with balanced ceded transactions

## Hygiene & Conventions
- **No hand-maintained full binary roster**: Document only load-bearing regression benchmark entry points here (discover ad-hoc demos via `ls demo/src/bin/`), and remove stale references in the same PR that deletes a binary.
- **Shared demo helpers & minimal deps**: Factor repeated synthetic mortality/scenario builders into `demo/src/lib.rs` instead of copy-pasting across `demo/src/bin/*.rs`, keep `demo/Cargo.toml` free of unused dependencies, and ensure remote-worker test demos populate all required request fields (e.g., `mortality_table`).

## Scratch Demos
Scratch/throwaway demos use `scratch_` prefix (gitignored).
