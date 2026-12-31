# Crate-split baselines

Task 0 fixtures for `spec/separate-flexible-crate`, captured on `master` at
`1f3a4a1` before any code moves.

## Inventory, re-verified

The spec's counts still hold exactly, which is the point of re-running them —
the plan this spec replaced went stale precisely here:

| Check | Spec | Actual |
|---|---|---|
| reverse imports into `flexible` | 42 | **42** |
| downstream files using `actuarial_math::flexible` | 48 | **48** |
| per-file breakdown | 13 files | identical |
| `assumptions/` is a leaf | yes | yes — nothing outside it uses `crate::assumptions` |

One delta, recorded as `design.md` hard case 5: the product-kind registry landed
after this spec was written, so `actuarial-math::product::register_kinds` now
calls `universal_life::register_kind`. That line cannot survive the move. It is
the case the registry was designed for — registration lives beside each
definition — but Task 7 has to act on it, and two tests assert all three kinds
are registered in `actuarial-math`.

## G7 — manifest identity

```bash
./target/release/rips-engine run --config <cfg> --data-dir data --output-dir output
python3 tests/golden/crate_split_manifest_normalize.py output/runs/<run_id>.json \
  | diff - tests/golden/crate_split_manifest_baseline.json
```

The normalizer strips run_id, timestamps, timings **and build provenance**
(`build_timestamp`, `git_sha`, `git_short`, `git_dirty`) — everything that varies
by construction and says nothing about whether the numbers moved.

Provenance was missed on the first pass and Task 1 failed the gate on it: a pure
type relocation that changed no output still produced a different manifest,
because the commit SHA had moved. Stripped by field rather than by dropping the
whole `engine_build` block, so `rustc_version`, `features` and `version` remain
compared — a toolchain or feature change under a refactor *is* worth noticing.

What remains is the per-block projection record.

Verified stable across **three real runs**. Three, not two: an earlier fixture in
this line of work was validated with two runs that happened to agree and turned
out to be order-dependent.

**`--dry-run` cannot be used for this.** It reports a `manifest_path` in
`run_completed` but never writes the file — checked all three of three dry runs.
An earlier attempt to use dry runs here produced a vacuous pass, comparing three
missing files to each other. If you extend these fixtures, confirm the files are
non-empty before trusting a diff.

## What it pins

135 policies, 135 succeeded, 0 failed, 122 blocks, status completed, plus the
per-block detail. `total_transactions` reads 0 in the manifest even when the run
inserts 19,620 journal entries — the ALM path counts transactions separately, so
do not read that field as a transaction gate. Use
`tests/golden/alm_ledger_baseline.tsv` for ledger figures.
