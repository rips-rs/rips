#!/usr/bin/env python3
"""Strip run-specific fields from a run manifest so two runs can be compared.

G7 for spec/separate-flexible-crate. The crate split must not change any
projection output; the manifest is the run-level record of that. Everything
removed below varies per run by construction (identifiers, wall-clock, timings)
and says nothing about whether the numbers moved.

Usage: crate_split_manifest_normalize.py <manifest.json>
"""
import json, sys

VOLATILE = {"run_id", "created_at", "started_at", "completed_at",
            "elapsed_ms", "timing", "run_name", "data_dir"}

# Build provenance changes on every commit — that is its job. It records which
# build produced a run for the audit trust chain, and says nothing about whether
# the projection numbers moved. Stripped by field rather than by dropping the
# whole engine_build block, so rustc_version, features and version stay in the
# comparison: those are worth noticing if they change under a refactor.
VOLATILE_BUILD = {"build_timestamp", "git_sha", "git_short", "git_dirty"}

d = json.load(open(sys.argv[1]))
out = {k: v for k, v in d.items() if k not in VOLATILE}
if isinstance(out.get("engine_build"), dict):
    out["engine_build"] = {k: v for k, v in out["engine_build"].items()
                           if k not in VOLATILE_BUILD}
json.dump(out, sys.stdout, indent=2, sort_keys=True)
print()
