#!/bin/sh
# Historical helper for the retired `projection_demo` binary (retained alongside
# `projection_demo_baseline.txt` and `projection_demo_digest.txt` as Task 0
# evidence for `spec/config-driven-product-registry`). `projection_demo` has
# been removed from `rips-demo`; live per-account parity is now enforced by
# `make ledger-gate` (`scripts/alm_ledger_gate.sh`) and `cargo test`.
#
# Reduce projection_demo output to its deterministic aggregates.
#
# The raw transcript is NOT stable across runs: the per-block summary follows
# HashMap iteration order, and the "Sample Transactions (first N)" section picks
# a different N each time, so successive runs show different amounts entirely.
# An earlier two-run check happened to agree and hid this; a three-run check did
# not.
#
# What IS stable is the arithmetic: policy counts, block count, transaction and
# journal-entry totals, and the per-block split. Those are what a parity gate
# should assert anyway — the sample section is illustrative output, not a result.
#
# Historical usage (when `projection_demo` existed in `rips-demo`):
#   cargo run -q -p rips-demo --bin projection_demo 2>&1 \
#     | sh tests/golden/projection_demo_digest.sh \
#     | diff - tests/golden/projection_demo_digest.txt
grep -E "^Policies:|^Status:|^Blocks:|^Transactions:|^Journal entries:|^  Block '" \
  | sed -E 's/[[:space:]]+/ /g' \
  | LC_ALL=C sort
